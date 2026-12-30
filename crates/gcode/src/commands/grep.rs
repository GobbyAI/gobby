use std::collections::{BTreeMap, BTreeSet, HashSet};

use anyhow::Context as _;
use postgres::Client;
use postgres::types::ToSql;
use serde::Serialize;

mod content_prefilter;
mod grep_matcher;

#[cfg(test)]
#[path = "grep/db_tests.rs"]
pub(crate) mod db_tests;

use crate::commands::indexed_paths;
use crate::commands::token_budget;
use crate::config::{Context, ProjectIndexScope};
use crate::db;
use crate::freshness;
use crate::output::{self, Format};
use crate::search::fts;
use crate::utils::i64_to_usize;
use crate::visibility;

use grep_matcher::GrepMatcher;

const GREP_SQL_SAFETY_LIMIT: i64 = 100_000;

#[derive(Clone, Copy)]
pub struct GrepOptions<'a> {
    pub pattern: &'a str,
    pub paths: &'a [String],
    pub globs: &'a [String],
    pub fixed_strings: bool,
    pub ignore_case: bool,
    pub word: bool,
    pub context: Option<usize>,
    pub before_context: Option<usize>,
    pub after_context: Option<usize>,
    pub max_count: Option<usize>,
    pub offset: usize,
    pub token_budget: Option<usize>,
    pub files_with_matches: bool,
    pub format: Format,
}

#[derive(Debug, Clone)]
struct IndexedContentChunk {
    file_path: String,
    line_start: usize,
    content: String,
}

#[derive(Debug)]
struct LoadedIndexedChunks {
    chunks: Vec<IndexedContentChunk>,
    truncated: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct GrepSpan {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct GrepContextLine {
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct GrepMatch {
    pub path: String,
    pub line: usize,
    pub text: String,
    pub spans: Vec<GrepSpan>,
    pub before: Vec<GrepContextLine>,
    pub after: Vec<GrepContextLine>,
}

#[derive(Debug, Serialize)]
struct GrepResponse<'a> {
    project_id: &'a str,
    pattern: &'a str,
    fixed_strings: bool,
    ignore_case: bool,
    word: bool,
    paths: &'a [String],
    globs: &'a [String],
    max_count: Option<usize>,
    offset: usize,
    matched_lines: usize,
    truncated: bool,
    scanned_chunks: usize,
    matches: &'a [GrepMatch],
    #[serde(skip_serializing_if = "Option::is_none")]
    next_offset: Option<usize>,
    #[serde(skip_serializing_if = "is_false")]
    budget_exceeded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage_gap: Option<&'a str>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug)]
pub(crate) struct GrepResult {
    pub(crate) scanned_chunks: usize,
    pub(crate) matched_lines: usize,
    pub(crate) truncated: bool,
    pub(crate) matches: Vec<GrepMatch>,
    pub(crate) coverage_gap: Option<String>,
}

/// Runs a grep for the CLI. `known_stale` is the stale set in scope that the
/// freshness pass already computed; `None` computes it here. An empty set serves
/// the indexed rows as they stand, which the freshness pass returns when another run
/// holds the project's refresh lock, so no stale worktree file is read under it.
pub fn run(
    ctx: &Context,
    options: GrepOptions<'_>,
    known_stale: Option<Vec<String>>,
) -> anyhow::Result<()> {
    let mut conn = db::connect_readonly(&ctx.database_url)?;
    let timeout = format!("{}ms", ctx.indexing.grep_statement_timeout_ms);
    conn.query_one(
        "SELECT set_config('statement_timeout', $1, false)",
        &[&timeout],
    )
    .context("set the grep statement timeout")?;
    let filters = GrepFilters::new(options.paths, options.globs)?;
    let loaded = load_chunks_for_read(&mut conn, ctx, &filters, &options, known_stale)?;
    let scan_options = GrepOptions {
        max_count: None,
        offset: 0,
        token_budget: None,
        ..options
    };
    let mut result = grep_chunks_with_filters(&loaded.chunks, &scan_options, &filters)?;
    result.truncated |= loaded.truncated;
    attach_coverage_gap(&mut conn, ctx, &filters, &options, &loaded, &mut result)?;
    crate::config::anchored::print_notes(ctx.quiet);

    if options.files_with_matches {
        return print_file_page(ctx, &options, &result);
    }
    print_match_page(ctx, &options, &result)
}

fn print_file_page(
    ctx: &Context,
    options: &GrepOptions<'_>,
    result: &GrepResult,
) -> anyhow::Result<()> {
    let (files, _) = matching_files(&result.matches, None);
    let (total, _, files) = token_budget::window(files, options.offset, options.max_count);
    let has_more = total > options.offset.saturating_add(files.len());
    let page = token_budget::paginate_results(
        files,
        options.offset,
        has_more,
        options.token_budget,
        |files, next_offset, budget_exceeded| match options.format {
            Format::Json => render_grep_response(&grep_response(
                &ctx.project_id,
                options,
                result,
                &[],
                Some(files),
                next_offset,
                budget_exceeded,
            )),
            Format::Text => {
                token_budget::render_text_page(&format_matching_files(files), next_offset)
            }
        },
    );
    match options.format {
        Format::Json => output::print_json(&grep_response(
            &ctx.project_id,
            options,
            result,
            &[],
            Some(&page.results),
            page.next_offset,
            page.budget_exceeded,
        )),
        Format::Text => print_text_page(
            &format_matching_files(&page.results),
            page.next_offset,
            result.coverage_gap.as_deref(),
        ),
    }
}

fn print_match_page(
    ctx: &Context,
    options: &GrepOptions<'_>,
    result: &GrepResult,
) -> anyhow::Result<()> {
    let (total, _, matches) =
        token_budget::window(result.matches.clone(), options.offset, options.max_count);
    let has_more = total > options.offset.saturating_add(matches.len());
    let page = token_budget::paginate_results(
        matches,
        options.offset,
        has_more,
        options.token_budget,
        |matches, next_offset, budget_exceeded| match options.format {
            Format::Json => render_grep_response(&grep_response(
                &ctx.project_id,
                options,
                result,
                matches,
                None,
                next_offset,
                budget_exceeded,
            )),
            Format::Text => {
                token_budget::render_text_page(&format_text_matches(matches), next_offset)
            }
        },
    );
    match options.format {
        Format::Json => output::print_json(&grep_response(
            &ctx.project_id,
            options,
            result,
            &page.results,
            None,
            page.next_offset,
            page.budget_exceeded,
        )),
        Format::Text => print_text_page(
            &format_text_matches(&page.results),
            page.next_offset,
            result.coverage_gap.as_deref(),
        ),
    }
}

fn print_text_page(
    body: &str,
    next_offset: Option<usize>,
    coverage_gap: Option<&str>,
) -> anyhow::Result<()> {
    let rendered = token_budget::render_text_page(body, next_offset);
    if rendered.is_empty() {
        if let Some(gap) = coverage_gap {
            eprintln!("{gap}");
        }
        Ok(())
    } else {
        output::print_text(&rendered)
    }
}

fn render_grep_response(response: &GrepResponse<'_>) -> String {
    // Grep response fields use only derived serializers with string map keys.
    serde_json::to_string(response).expect("derived grep response serialization cannot fail")
}

/// Result-returning grep beneath the CLI print layer, for the CodeWiki tool loop
/// tool executor (#978): loads the indexed content chunks in scope and runs the
/// same matcher [`run`] uses, returning the structured matches instead of
/// printing them. Reuses the existing read-only connection rather than opening
/// its own.
pub(crate) fn grep_repo(
    ctx: &Context,
    conn: &mut Client,
    options: &GrepOptions<'_>,
) -> anyhow::Result<GrepResult> {
    let filters = GrepFilters::new(options.paths, options.globs)?;
    let loaded = load_chunks_for_read(conn, ctx, &filters, options, None)?;
    let mut result = grep_chunks_with_filters(&loaded.chunks, options, &filters)?;
    result.truncated |= loaded.truncated;
    attach_coverage_gap(conn, ctx, &filters, options, &loaded, &mut result)?;
    Ok(result)
}

/// Indexed chunks in scope for a read, with the stale paths of a read-only
/// checkout swapped for their live content. The index rows for those paths
/// describe bytes the worktree no longer has, and a new file has no rows at all.
fn load_chunks_for_read(
    conn: &mut Client,
    ctx: &Context,
    filters: &GrepFilters,
    options: &GrepOptions<'_>,
    known_stale: Option<Vec<String>>,
) -> anyhow::Result<LoadedIndexedChunks> {
    let mut loaded = load_indexed_chunks(
        conn,
        ctx,
        filters,
        content_prefilter::content_literal(options),
    )?;
    let stale = match known_stale {
        Some(stale) => stale,
        None => freshness::stale_served_paths(conn, ctx, None)?,
    };
    if stale.is_empty() {
        return Ok(loaded);
    }
    let stale_set: HashSet<&str> = stale.iter().map(String::as_str).collect();
    loaded
        .chunks
        .retain(|chunk| !stale_set.contains(chunk.file_path.as_str()));
    // Past the foreground budget the in-scope stale paths get no live read, so the
    // read does not stall on the reads a large checkout change queued. Their rows
    // are left out, and the warning names the omission.
    let live_reads = stale
        .iter()
        .filter(|path| filters.matches(path.as_str()))
        .count();
    if live_reads <= freshness::FOREGROUND_STALE_BUDGET {
        loaded.chunks.extend(live_chunks(ctx, filters, &stale));
    } else {
        log::warn!("warning: {live_reads} stale path(s) left out of grep; run gcode index");
    }
    loaded.chunks.sort_by(|a, b| {
        a.file_path
            .cmp(&b.file_path)
            .then_with(|| a.line_start.cmp(&b.line_start))
    });
    Ok(loaded)
}

/// One whole-file chunk per stale path, read from the live worktree. The matcher
/// numbers lines from `line_start`, so a single chunk starting at line 1 is exact.
/// A path that no longer exists contributes nothing.
fn live_chunks(ctx: &Context, filters: &GrepFilters, stale: &[String]) -> Vec<IndexedContentChunk> {
    let excludes = crate::index::indexer::effective_excludes(&ctx.indexing.extra_excludes);
    let options = crate::index::walker::DiscoveryOptions {
        respect_gitignore: ctx.indexing.respect_gitignore,
    };
    stale
        .iter()
        .filter(|path| filters.matches(path.as_str()))
        .filter_map(|path| {
            let absolute = ctx.project_root.join(path);
            // A stale served path may now be excluded, binary, too large, or an
            // escaping symlink. Its old chunks are removed, but it grants no live read.
            crate::index::walker::classify_explicit_file_with_options(
                &ctx.project_root,
                &absolute,
                &excludes,
                options,
            )?;
            let bytes = std::fs::read(absolute).ok()?;
            Some(IndexedContentChunk {
                file_path: path.clone(),
                line_start: 1,
                content: String::from_utf8_lossy(&bytes).into_owned(),
            })
        })
        .collect()
}

fn load_indexed_chunks(
    conn: &mut Client,
    ctx: &Context,
    filters: &GrepFilters,
    literal: Option<&str>,
) -> anyhow::Result<LoadedIndexedChunks> {
    let mut chunks = Vec::new();
    let machine_id = db::id_param(&ctx.machine_id)?;
    let project_id = db::id_param(visibility::scope_project_id(ctx))?;
    let candidates = match literal {
        Some(literal) => Some(content_prefilter::literal_files(
            conn, ctx, filters, literal,
        )?),
        None => None,
    };
    if candidates.as_ref().is_some_and(|files| files.is_empty()) {
        return Ok(LoadedIndexedChunks {
            chunks,
            truncated: false,
        });
    }
    let selectors = visibility::visible_selectors_sql(ctx, "$1", "$2");
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&machine_id, &project_id];
    let mut conditions = Vec::new();
    push_grep_sql_prefilters(&mut conditions, &mut params, "c", filters);
    if let Some(files) = candidates.as_ref() {
        params.push(files);
        conditions.push(format!("c.file_path = ANY(${})", params.len()));
    }
    let limit = GREP_SQL_SAFETY_LIMIT + 1;
    params.push(&limit);
    let limit_placeholder = format!("${}", params.len());
    let predicate = if conditions.is_empty() {
        "TRUE".to_string()
    } else {
        conditions.join(" AND ")
    };
    let sql = format!(
        "SELECT c.file_path, c.line_start::BIGINT AS line_start, c.content
         FROM code_content_chunks c JOIN ({selectors}) visible
           ON visible.project_id = c.project_id AND visible.file_path = c.file_path
          AND visible.content_hash = c.content_hash
         WHERE {predicate}
         ORDER BY c.file_path, c.line_start, c.chunk_index LIMIT {limit_placeholder}"
    );
    let _chunk_timings = crate::index::indexer::IndexTimings::new("grep.chunks");
    let rows = conn.query(&sql, &params)?;
    let file_paths = rows
        .iter()
        .map(|row| row.try_get::<_, String>("file_path"))
        .collect::<Result<BTreeSet<String>, _>>()?;
    let valid_paths = indexed_paths::valid_indexed_paths(conn, ctx, &file_paths);
    let mut truncated = false;
    for row in rows {
        if chunks.len() >= GREP_SQL_SAFETY_LIMIT as usize {
            truncated = true;
            break;
        }
        let file_path: String = row.try_get("file_path")?;
        if !valid_paths.contains(&file_path) {
            continue;
        }
        let line_start = i64_to_usize(row.try_get("line_start")?, "line_start")?;
        chunks.push(IndexedContentChunk {
            file_path,
            line_start,
            content: row.try_get("content")?,
        });
    }
    if matches!(&ctx.index_scope, ProjectIndexScope::Overlay { .. }) {
        chunks.sort_by(|a, b| {
            a.file_path
                .cmp(&b.file_path)
                .then_with(|| a.line_start.cmp(&b.line_start))
        });
    }
    Ok(LoadedIndexedChunks { chunks, truncated })
}

fn attach_coverage_gap(
    conn: &mut Client,
    ctx: &Context,
    filters: &GrepFilters,
    options: &GrepOptions<'_>,
    loaded: &LoadedIndexedChunks,
    result: &mut GrepResult,
) -> anyhow::Result<()> {
    if !filters.is_scoped() || !result.matches.is_empty() || !loaded.chunks.is_empty() {
        return Ok(());
    }
    if indexed_files_cover_filters(conn, ctx, filters)? {
        return Ok(());
    }
    result.coverage_gap = Some(coverage_gap_message(options.paths, options.globs));
    Ok(())
}

fn coverage_gap_message(paths: &[String], globs: &[String]) -> String {
    let mut scopes = Vec::new();
    if !paths.is_empty() {
        scopes.push(format!("paths {}", paths.join(", ")));
    }
    if !globs.is_empty() {
        scopes.push(format!("globs {}", globs.join(", ")));
    }
    format!(
        "incomplete index coverage: no indexed files match {}; run gcode index",
        scopes.join(" and ")
    )
}

fn indexed_files_cover_filters(
    conn: &mut Client,
    ctx: &Context,
    filters: &GrepFilters,
) -> anyhow::Result<bool> {
    let machine_id = db::id_param(&ctx.machine_id)?;
    let project_id = db::id_param(visibility::scope_project_id(ctx))?;
    let selectors = visibility::visible_selectors_sql(ctx, "$1", "$2");
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&machine_id, &project_id];
    let mut conditions = Vec::new();
    push_grep_sql_prefilters(&mut conditions, &mut params, "fs", filters);
    let predicate = if conditions.is_empty() {
        "TRUE".to_string()
    } else {
        conditions.join(" AND ")
    };
    let rows = conn.query(
        &format!("SELECT fs.file_path FROM ({selectors}) fs WHERE {predicate} LIMIT 500"),
        &params,
    )?;
    for row in rows {
        let file_path: String = row.try_get("file_path")?;
        if filters.matches(&file_path) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn push_grep_sql_prefilters<'a>(
    conditions: &mut Vec<String>,
    params: &mut Vec<&'a (dyn ToSql + Sync)>,
    alias: &str,
    filters: &'a GrepFilters,
) {
    push_grep_sql_prefix_filter(
        conditions,
        params,
        alias,
        filters.path_sql_prefixes.as_ref(),
    );
    push_grep_sql_prefix_filter(
        conditions,
        params,
        alias,
        filters.glob_sql_prefixes.as_ref(),
    );
}

fn push_grep_sql_prefix_filter<'a>(
    conditions: &mut Vec<String>,
    params: &mut Vec<&'a (dyn ToSql + Sync)>,
    alias: &str,
    prefixes: Option<&'a Vec<String>>,
) {
    let Some(prefixes) = prefixes else {
        return;
    };
    if prefixes.is_empty() {
        return;
    }
    let placeholder = format!("${}", params.len() + 1);
    params.push(prefixes);
    conditions.push(format!(
        "EXISTS (
            SELECT 1 FROM unnest({placeholder}::TEXT[]) AS grep_prefix(value)
            WHERE {alias}.file_path LIKE grep_prefix.value ESCAPE '\\'
        )"
    ));
}

#[cfg(test)]
fn grep_chunks(
    chunks: &[IndexedContentChunk],
    options: &GrepOptions<'_>,
) -> anyhow::Result<GrepResult> {
    let filters = GrepFilters::new(options.paths, options.globs)?;
    grep_chunks_with_filters(chunks, options, &filters)
}

fn grep_chunks_with_filters(
    chunks: &[IndexedContentChunk],
    options: &GrepOptions<'_>,
    filters: &GrepFilters,
) -> anyhow::Result<GrepResult> {
    let matcher = GrepMatcher::new(
        options.pattern,
        options.fixed_strings,
        options.ignore_case,
        options.word,
    )?;
    let (before_context, after_context) = if options.files_with_matches {
        (0, 0)
    } else {
        (
            options.before_context.or(options.context).unwrap_or(0),
            options.after_context.or(options.context).unwrap_or(0),
        )
    };

    let mut scanned_chunks = 0usize;
    let mut matches: BTreeMap<(String, usize), GrepMatch> = BTreeMap::new();

    for chunk in chunks {
        if !filters.matches(&chunk.file_path) {
            continue;
        }
        scanned_chunks += 1;

        for (offset, line_text) in chunk.content.lines().enumerate() {
            let line = chunk.line_start + offset;
            let key = (chunk.file_path.clone(), line);
            if matches.contains_key(&key) {
                continue;
            }

            let spans = matcher.find_spans(line_text);
            if !spans.is_empty() {
                matches.insert(
                    key,
                    GrepMatch {
                        path: chunk.file_path.clone(),
                        line,
                        text: line_text.to_string(),
                        spans,
                        before: Vec::new(),
                        after: Vec::new(),
                    },
                );
            }
        }
    }

    let total_matching_lines = matches.len();
    let max = if options.files_with_matches {
        usize::MAX
    } else {
        options.max_count.unwrap_or(usize::MAX)
    };
    let mut retained = matches.into_values().take(max).collect::<Vec<_>>();
    let needed_context = context_line_numbers(&retained, before_context, after_context);
    let context_lines = collect_context_lines(chunks, filters, &needed_context);
    for item in &mut retained {
        if let Some(lines) = context_lines.get(&item.path) {
            item.before = context_before(lines, item.line, before_context);
            item.after = context_after(lines, item.line, after_context);
        }
    }

    Ok(GrepResult {
        scanned_chunks,
        matched_lines: total_matching_lines,
        truncated: total_matching_lines > retained.len(),
        matches: retained,
        coverage_gap: None,
    })
}

fn context_line_numbers(
    matches: &[GrepMatch],
    before_context: usize,
    after_context: usize,
) -> BTreeMap<String, BTreeSet<usize>> {
    let mut needed = BTreeMap::<String, BTreeSet<usize>>::new();
    for item in matches {
        let lines = needed.entry(item.path.clone()).or_default();
        if before_context > 0 {
            for line in item.line.saturating_sub(before_context)..item.line {
                lines.insert(line);
            }
        }
        if after_context > 0 {
            let end = item.line.saturating_add(after_context);
            for line in item.line.saturating_add(1)..=end {
                lines.insert(line);
            }
        }
    }
    needed
}

fn collect_context_lines(
    chunks: &[IndexedContentChunk],
    filters: &GrepFilters,
    needed: &BTreeMap<String, BTreeSet<usize>>,
) -> BTreeMap<String, BTreeMap<usize, String>> {
    let mut context_lines = BTreeMap::<String, BTreeMap<usize, String>>::new();
    if needed.is_empty() {
        return context_lines;
    }

    for chunk in chunks {
        if !filters.matches(&chunk.file_path) {
            continue;
        }
        let Some(needed_lines) = needed.get(&chunk.file_path) else {
            continue;
        };
        for (offset, line_text) in chunk.content.lines().enumerate() {
            let line = chunk.line_start + offset;
            if needed_lines.contains(&line) {
                context_lines
                    .entry(chunk.file_path.clone())
                    .or_default()
                    .entry(line)
                    .or_insert_with(|| line_text.to_string());
            }
        }
    }

    context_lines
}

struct GrepFilters {
    paths: Vec<glob::Pattern>,
    globs: Vec<CompiledGlob>,
    path_sql_prefixes: Option<Vec<String>>,
    glob_sql_prefixes: Option<Vec<String>>,
}

impl GrepFilters {
    fn new(paths: &[String], globs: &[String]) -> anyhow::Result<Self> {
        let expanded_paths = fts::expand_paths(paths);
        let path_sql_prefixes = sql_like_prefixes(&expanded_paths);
        // Slashless globs also match basenames at any depth.
        let glob_sql_prefixes = if globs.iter().all(|glob| glob.contains('/')) {
            sql_like_prefixes(globs)
        } else {
            None
        };
        Ok(Self {
            paths: fts::compile_patterns(&expanded_paths)?,
            globs: globs
                .iter()
                .map(|glob| CompiledGlob::new(glob))
                .collect::<anyhow::Result<Vec<_>>>()?,
            path_sql_prefixes,
            glob_sql_prefixes,
        })
    }

    fn matches(&self, file_path: &str) -> bool {
        let path_matches =
            self.paths.is_empty() || self.paths.iter().any(|pattern| pattern.matches(file_path));
        let glob_matches =
            self.globs.is_empty() || self.globs.iter().any(|glob| glob.matches(file_path));
        path_matches && glob_matches
    }

    fn is_scoped(&self) -> bool {
        !self.paths.is_empty() || !self.globs.is_empty()
    }
}

fn sql_like_prefixes(patterns: &[String]) -> Option<Vec<String>> {
    if patterns.is_empty() {
        return None;
    }
    let mut prefixes = Vec::new();
    for pattern in patterns {
        let prefix = pattern
            .chars()
            .take_while(|ch| !matches!(ch, '*' | '?' | '['))
            .collect::<String>();
        if prefix.is_empty() {
            return None;
        }
        let mut sql_pattern = escape_like_prefix(&prefix);
        if prefix.len() != pattern.len() {
            sql_pattern.push('%');
        }
        prefixes.push(sql_pattern);
    }
    Some(prefixes)
}

fn escape_like_prefix(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

struct CompiledGlob {
    raw: String,
    pattern: glob::Pattern,
}

impl CompiledGlob {
    fn new(raw: &str) -> anyhow::Result<Self> {
        Ok(Self {
            raw: raw.to_string(),
            pattern: glob::Pattern::new(raw)
                .map_err(|err| anyhow::anyhow!("invalid grep glob `{raw}`: {err}"))?,
        })
    }

    fn matches(&self, file_path: &str) -> bool {
        // Match ripgrep-style basename globs (`*.rs`) while keeping slash
        // globs (`src/*.rs`) scoped to the full indexed path.
        if self.pattern.matches(file_path) {
            return true;
        }
        if self.raw.contains('/') {
            return false;
        }
        file_path
            .rsplit('/')
            .next()
            .is_some_and(|name| self.pattern.matches(name))
    }
}

fn context_before(
    lines: &BTreeMap<usize, String>,
    line: usize,
    context: usize,
) -> Vec<GrepContextLine> {
    if context == 0 {
        return Vec::new();
    }
    let start = line.saturating_sub(context);
    lines
        .range(start..line)
        .map(|(line, text)| GrepContextLine {
            line: *line,
            text: text.clone(),
        })
        .collect()
}

fn context_after(
    lines: &BTreeMap<usize, String>,
    line: usize,
    context: usize,
) -> Vec<GrepContextLine> {
    if context == 0 {
        return Vec::new();
    }
    let end = line.saturating_add(context);
    lines
        .range((line.saturating_add(1))..=end)
        .map(|(line, text)| GrepContextLine {
            line: *line,
            text: text.clone(),
        })
        .collect()
}

fn matching_files(matches: &[GrepMatch], max_count: Option<usize>) -> (Vec<String>, bool) {
    let mut files: Vec<String> = matches
        .iter()
        .map(|item| item.path.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(str::to_string)
        .collect();
    let total = files.len();
    let limit = max_count.unwrap_or(usize::MAX);
    let truncated = total > limit;
    files.truncate(limit);
    (files, truncated)
}

fn format_matching_files(files: &[String]) -> String {
    files.join("\n")
}

fn grep_response<'a>(
    project_id: &'a str,
    options: &'a GrepOptions<'_>,
    result: &'a GrepResult,
    matches: &'a [GrepMatch],
    files: Option<&'a [String]>,
    next_offset: Option<usize>,
    budget_exceeded: bool,
) -> GrepResponse<'a> {
    GrepResponse {
        project_id,
        pattern: options.pattern,
        fixed_strings: options.fixed_strings,
        ignore_case: options.ignore_case,
        word: options.word,
        paths: options.paths,
        globs: options.globs,
        max_count: options.max_count,
        offset: options.offset,
        matched_lines: result.matched_lines,
        truncated: result.truncated || next_offset.is_some(),
        scanned_chunks: result.scanned_chunks,
        matches,
        next_offset,
        budget_exceeded,
        files,
        coverage_gap: result.coverage_gap.as_deref(),
    }
}

fn format_text_matches(matches: &[GrepMatch]) -> String {
    let matching_lines: BTreeSet<(String, usize)> =
        matches.iter().map(|m| (m.path.clone(), m.line)).collect();
    let mut emitted_context = BTreeSet::new();
    let mut current_path: Option<&str> = None;
    let mut lines = Vec::new();

    for item in matches {
        for context in &item.before {
            let key = (item.path.clone(), context.line);
            if !matching_lines.contains(&key) && emitted_context.insert(key) {
                push_grouped_grep_line(
                    &mut lines,
                    &mut current_path,
                    &item.path,
                    context.line,
                    '-',
                    &context.text,
                );
            }
        }

        push_grouped_grep_line(
            &mut lines,
            &mut current_path,
            &item.path,
            item.line,
            ':',
            &item.text,
        );

        for context in &item.after {
            let key = (item.path.clone(), context.line);
            if !matching_lines.contains(&key) && emitted_context.insert(key) {
                push_grouped_grep_line(
                    &mut lines,
                    &mut current_path,
                    &item.path,
                    context.line,
                    '-',
                    &context.text,
                );
            }
        }
    }

    lines.join("\n")
}

fn push_grouped_grep_line<'a>(
    lines: &mut Vec<String>,
    current_path: &mut Option<&'a str>,
    path: &'a str,
    line: usize,
    marker: char,
    text: &str,
) {
    if *current_path != Some(path) {
        lines.push(path.to_string());
        *current_path = Some(path);
    }
    lines.push(format!("{line}{marker}{}", text.trim_start()));
}

#[cfg(test)]
#[path = "grep/tests.rs"]
mod tests;

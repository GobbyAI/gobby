//! Dispatch for read-only code navigation commands.

use std::path::{Path, PathBuf};

use crate::cli::Command;
use crate::{commands, config, freshness, output};

pub(super) fn dispatch(
    ctx: &config::Context,
    cwd: &Path,
    command: &Command,
    format: output::Format,
    token_budget: Option<usize>,
    allow_stale: bool,
    verbose: bool,
) -> anyhow::Result<bool> {
    match command {
        Command::Search {
            query,
            paths,
            limit,
            offset,
            kind,
            language,
            token_budget: _,
        } => {
            let paths = resolve_filters(ctx, cwd, paths)?;
            super::ensure_project_read_fresh(ctx, allow_stale)?;
            commands::search::search(
                ctx,
                query,
                commands::search::SearchOptions {
                    limit: *limit,
                    offset: *offset,
                    kind: kind.as_deref(),
                    language: language.as_deref(),
                    paths: &paths,
                    format,
                    with_graph: true,
                    token_budget,
                    verbose,
                },
            )?;
            config::anchored::print_notes(ctx.quiet);
        }
        Command::SearchSymbol {
            query,
            paths,
            limit,
            offset,
            kind,
            language,
            with_graph,
            token_budget: _,
        } => {
            let paths = resolve_filters(ctx, cwd, paths)?;
            super::ensure_project_read_fresh(ctx, allow_stale)?;
            commands::search::search_symbol(
                ctx,
                query,
                commands::search::SearchOptions {
                    limit: *limit,
                    offset: *offset,
                    kind: kind.as_deref(),
                    language: language.as_deref(),
                    paths: &paths,
                    format,
                    with_graph: *with_graph,
                    token_budget,
                    verbose,
                },
            )?;
            config::anchored::print_notes(ctx.quiet);
        }
        Command::SearchText {
            query,
            paths,
            limit,
            offset,
            language,
            token_budget: _,
        } => {
            let paths = resolve_filters(ctx, cwd, paths)?;
            super::ensure_project_read_fresh(ctx, allow_stale)?;
            commands::search::search_text(
                ctx,
                query,
                commands::search::TextSearchOptions {
                    limit: *limit,
                    offset: *offset,
                    language: language.as_deref(),
                    paths: &paths,
                    format,
                    token_budget,
                    verbose,
                },
            )?;
            config::anchored::print_notes(ctx.quiet);
        }
        Command::SearchContent {
            query,
            paths,
            limit,
            offset,
            language,
            token_budget: _,
        } => {
            let paths = resolve_filters(ctx, cwd, paths)?;
            super::ensure_project_read_fresh(ctx, allow_stale)?;
            commands::search::search_content(
                ctx,
                query,
                commands::search::TextSearchOptions {
                    limit: *limit,
                    offset: *offset,
                    language: language.as_deref(),
                    paths: &paths,
                    format,
                    token_budget,
                    verbose,
                },
            )?;
            config::anchored::print_notes(ctx.quiet);
        }
        Command::Grep {
            pattern,
            paths,
            fixed_strings,
            ignore_case,
            word,
            files_with_matches,
            extended_regexp: _,
            line_number: _,
            recursive: _,
            recursive_dereference: _,
            before_context,
            after_context,
            context,
            glob,
            max_count,
            offset,
            token_budget: _,
        } => {
            let paths = resolve_filters(ctx, cwd, paths)?;
            let globs = resolve_globs(ctx, cwd, glob)?;
            let freshness_timings = crate::index::indexer::IndexTimings::new("grep.freshness");
            let known_stale = super::ensure_scope_fresh(
                ctx,
                allow_stale,
                grep_freshness_scope(&ctx.project_root, &paths),
            )?;
            drop(freshness_timings);
            commands::grep::run(
                ctx,
                commands::grep::GrepOptions {
                    pattern,
                    paths: &paths,
                    globs: &globs,
                    fixed_strings: *fixed_strings,
                    ignore_case: *ignore_case,
                    word: *word,
                    context: *context,
                    before_context: *before_context,
                    after_context: *after_context,
                    max_count: *max_count,
                    offset: *offset,
                    token_budget,
                    files_with_matches: *files_with_matches,
                    format,
                },
                known_stale,
            )?;
        }
        Command::Outline {
            file,
            limit,
            offset,
            token_budget: _,
        } => {
            // A held checkout names its file by spelling, and refuses one it cannot reach.
            let file = match config::anchored::current() {
                Some(anchor) => {
                    let file = config::anchored::spelled(file)?;
                    config::anchored::require(anchor, &file)?;
                    file
                }
                None => {
                    let file = super::resolve_exact_file(ctx, cwd, file)?;
                    super::ensure_file_fresh(ctx, allow_stale, &file)?;
                    file
                }
            };
            commands::symbols::outline(ctx, &file, *limit, *offset, token_budget, format, verbose)?;
            config::anchored::print_notes(ctx.quiet);
        }
        Command::Symbol { id } => {
            if config::anchored::current().is_none() {
                super::ensure_symbol_fresh(ctx, allow_stale, id)?;
            }
            commands::symbols::symbol(ctx, id, format)?;
        }
        Command::SymbolAt { location, line } => {
            if config::anchored::current().is_none() {
                let file =
                    commands::symbol_at::requested_file_for_freshness(ctx, cwd, location, *line)?;
                super::ensure_file_fresh(ctx, allow_stale, &file)?;
            }
            commands::symbol_at::run(ctx, cwd, location, *line, format)?;
        }
        Command::Symbols {
            ids,
            limit,
            offset,
            token_budget: _,
        } => {
            if config::anchored::current().is_none() {
                super::ensure_project_read_fresh(ctx, allow_stale)?;
            }
            commands::symbols::symbols(ctx, ids, *limit, *offset, token_budget, format)?;
        }
        Command::Kinds {
            limit,
            offset,
            token_budget: _,
        } => {
            super::ensure_project_read_fresh(ctx, allow_stale)?;
            commands::symbols::kinds(ctx, *limit, *offset, token_budget, format)?;
            config::anchored::print_notes(ctx.quiet);
        }
        Command::Tree {
            paths,
            limit,
            offset,
            token_budget: _,
        } => {
            let paths = resolve_filters(ctx, cwd, paths)?;
            super::ensure_project_read_fresh(ctx, allow_stale)?;
            commands::symbols::tree(ctx, &paths, *limit, *offset, token_budget, format)?;
            config::anchored::print_notes(ctx.quiet);
        }
        Command::Callers {
            symbol_name,
            limit,
            offset,
            token_budget: _,
        } => {
            super::ensure_project_read_fresh(ctx, allow_stale)?;
            commands::graph::callers(ctx, symbol_name, *limit, *offset, token_budget, format)?;
            config::anchored::print_notes(ctx.quiet);
        }
        Command::Callees {
            symbol_name,
            limit,
            offset,
            token_budget: _,
        } => {
            super::ensure_project_read_fresh(ctx, allow_stale)?;
            commands::graph::callees(ctx, symbol_name, *limit, *offset, token_budget, format)?;
            config::anchored::print_notes(ctx.quiet);
        }
        Command::Usages {
            symbol_name,
            limit,
            offset,
            token_budget: _,
        } => {
            super::ensure_project_read_fresh(ctx, allow_stale)?;
            commands::graph::usages(ctx, symbol_name, *limit, *offset, token_budget, format)?;
            config::anchored::print_notes(ctx.quiet);
        }
        Command::Imports {
            file,
            limit,
            offset,
            token_budget: _,
        } => {
            // A held checkout names the file by spelling alone; its rows are kept only while the
            // checkout still reaches it.
            let file = if config::anchored::current().is_some() {
                config::anchored::spelled(file)?
            } else {
                super::resolve_exact_file(ctx, cwd, file)?
            };
            super::ensure_project_read_fresh(ctx, allow_stale)?;
            commands::graph::imports(ctx, &file, *limit, *offset, token_budget, format)?;
            config::anchored::print_notes(ctx.quiet);
        }
        Command::Path {
            symbol_a,
            symbol_b,
            max_depth,
        } => {
            super::ensure_project_read_fresh(ctx, allow_stale)?;
            commands::graph::path(ctx, symbol_a, symbol_b, *max_depth, format)?;
            config::anchored::print_notes(ctx.quiet);
        }
        Command::BlastRadius {
            target,
            depth,
            limit,
            offset,
            token_budget: _,
        } => {
            super::ensure_project_read_fresh(ctx, allow_stale)?;
            commands::graph::blast_radius(
                ctx,
                target,
                *depth,
                *limit,
                *offset,
                token_budget,
                format,
            )?;
            config::anchored::print_notes(ctx.quiet);
        }
        Command::RepoOutline {
            limit,
            offset,
            token_budget: _,
        } => {
            super::ensure_project_read_fresh(ctx, allow_stale)?;
            commands::status::repo_outline(ctx, *limit, *offset, token_budget, format)?;
            config::anchored::print_notes(ctx.quiet);
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// Checkout-relative path filters. A held checkout's filters are checked by spelling alone, so no
/// name is resolved on disk.
fn resolve_filters(
    ctx: &config::Context,
    cwd: &Path,
    paths: &[String],
) -> anyhow::Result<Vec<String>> {
    if config::anchored::current().is_some() {
        return spelled(paths);
    }
    paths
        .iter()
        .map(|path| {
            commands::scope::resolve_path_input(
                ctx,
                cwd,
                commands::scope::ScopedPathInput::Filter(path),
            )
            .map_err(Into::into)
        })
        .collect()
}

/// Freshness scope for a grep. Explicit file paths refresh only those files, the
/// scope outline and symbol-at already use. A directory, a glob, or no path at all
/// searches many files, so it keeps the whole-project check. A held checkout's paths are never
/// looked up by name; its reads are not refreshed at all.
pub(super) fn grep_freshness_scope(
    project_root: &Path,
    paths: &[String],
) -> freshness::FreshnessScope {
    if config::anchored::current().is_some()
        || paths.is_empty()
        || paths.iter().any(|path| !project_root.join(path).is_file())
    {
        return freshness::FreshnessScope::ProjectRead;
    }
    freshness::FreshnessScope::Files(paths.iter().map(PathBuf::from).collect())
}

/// Checkout-relative spellings of path and glob filters, for a read through a held checkout.
fn spelled(inputs: &[String]) -> anyhow::Result<Vec<String>> {
    inputs
        .iter()
        .map(|input| config::anchored::spelled(input))
        .collect()
}

/// Checkout-relative glob filters, checked by spelling alone for a held checkout.
fn resolve_globs(
    ctx: &config::Context,
    cwd: &Path,
    globs: &[String],
) -> anyhow::Result<Vec<String>> {
    if config::anchored::current().is_some() {
        return spelled(globs);
    }
    globs
        .iter()
        .map(|glob| {
            commands::scope::resolve_path_input(
                ctx,
                cwd,
                commands::scope::ScopedPathInput::Glob(glob),
            )
            .map_err(Into::into)
        })
        .collect()
}

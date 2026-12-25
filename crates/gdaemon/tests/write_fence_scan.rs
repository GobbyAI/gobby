//! Review finding 4's structural guard: in the crates the daemon's native pools serve, a
//! pooled checkout writes only inside `Pool::transaction`, whose prelude takes the write
//! fence. A function that checks a connection out of a pool, or opens a dedicated session,
//! and also issues DML fails this scan unless it is named below with its reason.
//!
//! The scan is textual and per function: it splits each non-test source file at its `fn`
//! lines, and flags a function whose body has a raw checkout and a DML statement, either
//! inline or through a `const` whose text (or `include_str!` file) holds one.
//!
//! Known limit: a raw client checked out in one function and handed to another is not seen,
//! since neither body holds both the checkout and the DML. Known cases: the cron run writes and
//! job routes (#27301) and the metrics and observation writers (#27302).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use fancy_regex::Regex;

/// The crates whose code runs on the daemon's native pools.
const CRATES: [&str; 23] = [
    "gobby-voice",
    "gagents",
    "gai",
    "gchat",
    "gcodeindex",
    "gcomms",
    "gcore",
    "gcron",
    "gdaemon",
    "gingress",
    "gmemory",
    "gobs",
    "gpipelines",
    "gplans",
    "gprojects",
    "gruntime",
    "gsessions",
    "gskills",
    "gsource",
    "gtasks",
    "gterminals",
    "gtpl",
    "gworkflows",
];

/// The guarded transaction itself, which owns the prelude, and the recorded hook replays, which
/// compile only for tests and seed their own database.
const SKIPPED_PATHS: [&str; 3] = [
    "gcore/src/postgres_pool",
    "gdaemon/src/hook_dispatch_composition/recorded_corpus.rs",
    "gdaemon/src/hook_dispatch_composition/recorded_corpus",
];

/// Functions the scan reports and does not refuse, each with its reason: it only reads, or the
/// named task still has to fence it.
const ALLOWED: [(&str, &str); 24] = [
    (
        "gagents/src/checkout_cleanup.rs::stale",
        "open defect #27299",
    ),
    (
        "gagents/src/checkout_create.rs::insert",
        "open defect #27299",
    ),
    (
        "gagents/src/checkout_create.rs::discard",
        "open defect #27299",
    ),
    ("gagents/src/checkout_merge.rs::merge", "open defect #27299"),
    (
        "gagents/src/checkout_sync.rs::worktree_tool",
        "open defect #27299",
    ),
    (
        "gagents/src/checkout_sync.rs::clone_sync_owned",
        "open defect #27299",
    ),
    (
        "gagents/src/deletion.rs::restore_prior_status",
        "open defect #27299",
    ),
    ("gagents/src/deletion.rs::remove", "open defect #27299"),
    ("gagents/src/deletion.rs::adopt_path", "open defect #27299"),
    (
        "gmemory/src/dream/aggregate.rs::restore",
        "open defect #27300",
    ),
    (
        "gmemory/src/dream/report.rs::publish_to_root",
        "open defect #27300",
    ),
    (
        "gmemory/src/graph/rebuild.rs::pending_rebuild",
        "open defect #27300",
    ),
    (
        "gmemory/src/graph/rebuild.rs::process_memory",
        "open defect #27300",
    ),
    (
        "gmemory/src/maintenance.rs::invalidate",
        "open defect #27300",
    ),
    (
        "gmemory/src/maintenance/graph.rs::clear_graph",
        "open defect #27300",
    ),
    ("gmemory/src/mark_due.rs::mark", "open defect #27300"),
    ("gmemory/src/store.rs::surface", "open defect #27300"),
    (
        "gmemory/src/write/crossref.rs::replace",
        "open defect #27300",
    ),
    (
        "gmemory/src/write/projection.rs::purge_deleted",
        "open defect #27300",
    ),
    (
        "gmemory/src/write/projection.rs::record_outcome",
        "open defect #27300",
    ),
    (
        "gmemory/src/dream/related.rs::keyword",
        "read only: one SELECT under local settings",
    ),
    (
        "gmemory/src/store.rs::keyword",
        "read only: one SELECT under local settings",
    ),
    (
        "gmemory/src/projection_repair.rs::repair_graph",
        "open defect #27311: its SQL only selects FOR SHARE, but it writes the graph store after \
         `ensure_lease`, and a lease lost after that check can cost one page",
    ),
    (
        "gskills/src/search.rs::search_candidates",
        "read only: its transaction is set READ ONLY",
    ),
];

/// Schema functions that write, so a `SELECT` of one is DML.
const WRITING_FUNCTIONS: [&str; 12] = [
    "issue_principal",
    "issue_tool_principal",
    "issue_maintenance_principal",
    "issue_or_reuse_interactive_principal",
    "replace_interactive_credential_material",
    "revoke_principal",
    "force_revoke_principal",
    "release_forced_revocation",
    "heartbeat_daemon",
    "rotate_principal_if_generation",
    "cancel_principal_rotation",
    "drain_rotation_predecessors",
];

fn crates_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crate sits in crates/")
        .to_path_buf()
}

fn is_test_path(relative: &str) -> bool {
    let name = relative.rsplit('/').next().unwrap_or(relative);
    relative.contains("/tests/")
        || relative.contains("_tests/")
        || relative.contains("/fixtures/")
        || name == "tests.rs"
        || name.ends_with("_tests.rs")
        || name.starts_with("test_")
        || name.ends_with("_test.rs")
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// The file's text up to its inline test module, with comment lines dropped.
fn production_text(text: &str) -> Vec<&str> {
    let lines: Vec<&str> = text.lines().collect();
    let mut kept = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("#[cfg(test)]")
            && lines
                .get(index + 1)
                .is_some_and(|next| next.trim_start().starts_with("mod "))
            && !lines
                .get(index + 1)
                .is_some_and(|next| next.trim_end().ends_with(';'))
        {
            break;
        }
        if trimmed.starts_with("//") {
            continue;
        }
        kept.push(*line);
    }
    kept
}

/// What parts two SQL words: blanks, or a Rust string continuation's backslash and newline.
const GAP: &str = r"[\s\\]+";

/// One function of a source file, from its `fn` line to its own closing brace.
struct Function {
    name: String,
    line: usize,
    closing: String,
    body: String,
}

struct Patterns {
    function: Regex,
    checkout: Regex,
    dml: Regex,
    raw_transaction: Regex,
    constant: Regex,
    include: Regex,
}

impl Patterns {
    fn new() -> Self {
        Self {
            function: Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?fn\s+(\w+)")
                .expect("fn pattern"),
            // A checkout taken here, or a raw connection handed in.
            checkout: Regex::new(
                r"\.get\(\)\s*\.await|dedicated_session\(|&(?:mut\s+)?DedicatedSession\b|ClientWrapper\b|deadpool_postgres::Object\b",
            )
            .expect("checkout"),
            // A schema function is always called through its schema, as `{auth}.name(`.
            // Words may be parted by a string continuation, and an updated table may be
            // qualified, interpolated or aliased.
            dml: Regex::new(&format!(
                r#"\b(?:INSERT{GAP}INTO|UPDATE{GAP}[\w.{{}}"]+(?:{GAP}(?:AS{GAP})?\w+)?{GAP}SET\b|DELETE{GAP}FROM|DROP{GAP}(?:SCHEMA|TABLE)|TRUNCATE\s)|[\w}}]\.(?:{})\("#,
                WRITING_FUNCTIONS.join("|")
            ))
            .expect("dml"),
            raw_transaction: Regex::new(r"\.transaction\(\)").expect("raw transaction"),
            constant: Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const|static)\s+([A-Z][A-Z0-9_]*)\s*:")
                .expect("const"),
            include: Regex::new(r#"include_str!\(\s*"([^"]+)"\s*\)"#).expect("include"),
        }
    }
}

/// The names of the file's constants whose text holds DML.
fn dml_constants(patterns: &Patterns, path: &Path, lines: &[&str]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for (index, line) in lines.iter().enumerate() {
        let Ok(Some(found)) = patterns.constant.captures(line) else {
            continue;
        };
        let name = found[1].to_owned();
        // A constant's text runs to its closing semicolon.
        let mut body = String::new();
        for next in &lines[index..] {
            body.push_str(next);
            body.push('\n');
            if next.trim_end().ends_with(';') {
                break;
            }
        }
        let mut text = body.clone();
        if let Ok(Some(included)) = patterns.include.captures(&body) {
            let file = path
                .parent()
                .expect("a file has a parent")
                .join(&included[1]);
            text.push_str(&std::fs::read_to_string(file).unwrap_or_default());
        }
        if patterns.dml.is_match(&text).unwrap_or(false) {
            names.insert(name);
        }
    }
    names
}

/// `body` without the arguments of its guarded transactions (each of `CALLS` with arguments),
/// whose statements run under the fence. A raw client's argument-less `.transaction()` stays,
/// since it opens an unguarded transaction.
fn outside_guarded(body: &str) -> String {
    const CALLS: [&str; 5] = [
        ".transaction(",
        ".transaction_with_local(",
        ".fenced_transaction(",
        ".fenced_transaction_on(",
        ".fenced_transaction_until(",
    ];
    let mut kept = String::new();
    let mut rest = body;
    loop {
        let next = CALLS
            .iter()
            .filter_map(|call| rest.find(call).map(|start| (start, start + call.len())))
            .min();
        let Some((start, open)) = next else {
            kept.push_str(rest);
            return kept;
        };
        if rest[open..].starts_with(')') {
            kept.push_str(&rest[..open]);
            rest = &rest[open..];
            continue;
        }
        kept.push_str(&rest[..start]);
        let mut depth = 1_usize;
        let mut end = rest.len();
        for (offset, c) in rest[open..].char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = open + offset + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        rest = &rest[end..];
    }
}

/// Each function of one source file whose body checks out a raw connection and writes, with its
/// line.
fn file_violations(patterns: &Patterns, path: &Path, text: &str) -> Vec<(String, usize)> {
    let lines = production_text(text);
    let constants = dml_constants(patterns, path, &lines);
    let mut found = Vec::new();
    let mut flush = |function: Function| {
        let body = outside_guarded(&function.body);
        let body = body.as_str();
        let writes = patterns.dml.is_match(body).unwrap_or(false)
            || patterns.raw_transaction.is_match(body).unwrap_or(false)
            || constants.iter().any(|constant| {
                Regex::new(&format!(r"\b{constant}\b"))
                    .expect("constant pattern")
                    .is_match(body)
                    .unwrap_or(false)
            });
        if writes && patterns.checkout.is_match(body).unwrap_or(false) {
            found.push((function.name, function.line));
        }
    };
    // The functions the current line is inside, outermost first. A line belongs to the last.
    let mut open: Vec<Function> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let text = line.trim_end();
        let opened = patterns.function.captures(line).ok().flatten();
        if let Some(function) = &opened {
            let indent = &line[..line.len() - line.trim_start().len()];
            open.push(Function {
                name: function[1].to_owned(),
                line: index + 1,
                closing: format!("{indent}}}"),
                body: String::new(),
            });
        }
        let Some(function) = open.last_mut() else {
            continue;
        };
        function.body.push_str(line);
        function.body.push('\n');
        let declared_only = text.ends_with(';') && !function.body.contains('{');
        if text == function.closing || declared_only || (opened.is_some() && text.ends_with('}')) {
            open.pop().into_iter().for_each(&mut flush);
        }
    }
    open.into_iter().for_each(&mut flush);
    found
}

/// Every `path::function` whose body checks out a raw connection and writes, with the line of
/// each function of that name.
fn violations() -> BTreeMap<String, Vec<usize>> {
    let patterns = Patterns::new();
    let root = crates_root();
    let mut found: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for krate in CRATES {
        let mut files = Vec::new();
        sources(&root.join(krate).join("src"), &mut files);
        for path in files {
            let relative = path
                .strip_prefix(&root)
                .expect("under crates/")
                .to_string_lossy()
                .replace('\\', "/");
            // `Path::starts_with` compares whole components, so no sibling shares a skip.
            let skipped = |path| Path::new(&relative).starts_with(path);
            if is_test_path(&relative) || SKIPPED_PATHS.into_iter().any(skipped) {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("a source file reads");
            for (name, line) in file_violations(&patterns, &path, &text) {
                let site = format!("{relative}::{name}");
                found.entry(site).or_default().push(line);
            }
        }
    }
    found
}

/// The reported sites no exception covers, with their lines. An exception covers one function, so
/// a second one of the same name in the same file uncovers both.
fn uncovered(found: &BTreeMap<String, Vec<usize>>, allowed: &BTreeSet<&str>) -> Vec<String> {
    found
        .iter()
        .filter(|(site, lines)| lines.len() > 1 || !allowed.contains(site.as_str()))
        .map(|(site, lines)| format!("{site} (lines {lines:?})"))
        .collect()
}

#[test]
fn an_exception_covers_exactly_one_function() {
    let site = "gchat/src/store.rs::delete";
    let allowed = BTreeSet::from([site]);
    let one = BTreeMap::from([(site.to_owned(), vec![40])]);
    assert_eq!(uncovered(&one, &allowed), Vec::<String>::new());
    let two = BTreeMap::from([(site.to_owned(), vec![40, 90])]);
    assert_eq!(
        uncovered(&two, &allowed),
        ["gchat/src/store.rs::delete (lines [40, 90])"]
    );
}

#[test]
fn pooled_writes_run_inside_the_guarded_transaction() {
    let allowed: BTreeSet<&str> = ALLOWED.iter().map(|(site, _)| *site).collect();
    let found = violations();
    let unguarded = uncovered(&found, &allowed);
    assert!(
        unguarded.is_empty(),
        "a raw pooled checkout issues DML outside Pool::transaction:\n  {}",
        unguarded.join("\n  ")
    );
    let stale: Vec<&&str> = allowed
        .iter()
        .filter(|site| !found.contains_key(**site))
        .collect();
    assert!(
        stale.is_empty(),
        "allowed sites the scan no longer finds: {stale:?}"
    );
}

/// The scan skips the recorded hook replays only while no production build contains them.
#[test]
fn the_skipped_hook_replays_compile_only_for_tests() {
    let parent = crates_root().join("gdaemon/src/hook_dispatch_composition.rs");
    let text = std::fs::read_to_string(parent).expect("a source file reads");
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let declared = lines
        .iter()
        .position(|line| line.ends_with("mod recorded_corpus;"))
        .expect("the replay module is declared");
    assert_eq!(lines[declared - 1], "#[cfg(test)]");
}

/// Each spelling of an update a raw checkout can issue is flagged: plain, aliased with and
/// without `AS`, qualified by an interpolated schema, and continued over a line's end.
#[test]
fn every_spelling_of_a_raw_update_is_flagged() {
    let patterns = Patterns::new();
    for statement in [
        "UPDATE messages SET seen = true",
        "UPDATE messages AS m SET seen = true",
        "UPDATE messages m\n         SET seen = true",
        "UPDATE {schema}.messages SET seen = true",
        "UPDATE messages \\\n         SET seen = true",
    ] {
        let source = format!(
            "async fn inline(pool: &Pool) {{\n    pool.get().await?.execute(\"{statement}\", &[]).await?;\n}}\n\
             const MARK: &str = \"{statement}\";\n\
             async fn named(pool: &Pool) {{\n    pool.get().await?.execute(MARK, &[]).await?;\n}}\n"
        );
        let names: Vec<String> = file_violations(&patterns, Path::new("synthetic.rs"), &source)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["inline", "named"], "{statement}");
    }
}

/// A write on a session handed in is refused raw and accepted inside each fenced transaction.
#[test]
fn a_write_on_a_session_runs_in_a_fenced_transaction() {
    let patterns = Patterns::new();
    let source = r#"async fn raw(session: &mut DedicatedSession) {
    session.execute("DELETE FROM messages", &[]).await?;
}
async fn on(pool: &Pool, session: &mut DedicatedSession) {
    pool.fenced_transaction_on(session, async |tx| tx.execute("DELETE FROM messages", &[]).await).await?;
}
async fn plain(pool: &Pool, session: &mut DedicatedSession) {
    pool.fenced_transaction(None, async |tx| tx.execute("DELETE FROM messages", &[]).await).await?;
}
async fn until(pool: &Pool, session: &mut DedicatedSession) {
    pool.fenced_transaction_until(end, None, async |tx| tx.execute("DELETE FROM messages", &[]).await).await?;
}
"#;
    let found = file_violations(&patterns, Path::new("synthetic.rs"), source);
    assert_eq!(found, [("raw".to_owned(), 1)]);
}

/// A function ends at its own closing brace: a constant that follows it is not part of it, and
/// the rest of a function around a nested one still is.
#[test]
fn a_function_is_scanned_to_its_own_closing_brace() {
    let source = r#"
async fn read(pool: &Pool) -> Result<()> {
    let client = pool.get().await?;
    client.query("SELECT 1", &[]).await?;
    Ok(())
}

const INSERT_ROW: &str = "INSERT INTO rows (id) VALUES ($1)";

async fn guarded(tx: &Transaction<'_>) -> Result<()> {
    tx.execute(INSERT_ROW, &[]).await
}

async fn around(pool: &Pool) -> Result<()> {
    fn nested() -> bool {
        true
    }
    pool.get().await?.execute(INSERT_ROW, &[]).await?;
    Ok(())
}
"#;
    assert_eq!(
        file_violations(&Patterns::new(), Path::new("synthetic.rs"), source),
        [("around".to_owned(), 14)]
    );
}

/// A raw checkout that calls a writing schema function is flagged. The same call inside a guarded
/// transaction is not, nor is a Rust function of the same name.
#[test]
fn a_raw_call_of_a_writing_schema_function_is_flagged() {
    let patterns = Patterns::new();
    for function in WRITING_FUNCTIONS {
        let source = format!(
            r#"
async fn raw(pool: &Pool, auth: &str) -> Result<()> {{
    let client = pool.get().await?;
    client.execute(&format!("SELECT {{auth}}.{function}($1)"), &[]).await?;
    Ok(())
}}

async fn raw_literal(pool: &Pool) -> Result<()> {{
    let client = pool.get().await?;
    client.execute("SELECT role_name FROM gobby_agent_auth.{function}($1)", &[]).await?;
    Ok(())
}}

async fn guarded(pool: &Pool, auth: &str) -> Result<()> {{
    let client = pool.get().await?;
    client.query("SELECT 1", &[]).await?;
    pool.transaction(async |tx| tx.execute(&format!("SELECT {{auth}}.{function}($1)"), &[]).await)
        .await
}}

async fn native(pool: &Pool) -> Result<()> {{
    let client = pool.get().await?;
    {function}(&client).await
}}
"#
        );
        assert_eq!(
            file_violations(&patterns, Path::new("synthetic.rs"), &source),
            [("raw".to_owned(), 2), ("raw_literal".to_owned(), 8)],
            "{function}"
        );
    }
}

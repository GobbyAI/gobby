use crate::output;
use clap::{ArgGroup, Parser, Subcommand};

mod graph_view;
pub(crate) use graph_view::{GraphViewArgs, GraphViewKind, GraphViewSeed};

const DEFAULT_SYMBOL_PATH_MAX_DEPTH: usize =
    crate::graph::code_graph::DEFAULT_SYMBOL_PATH_MAX_DEPTH;
const MAX_POSITIVE_USIZE_ARG: usize = 1_000_000_000;
const MAX_GREP_MAX_COUNT: usize = 10_000;

#[derive(Parser)]
#[command(
    name = "gcode",
    version,
    about = "Fast code index CLI for Gobby",
    after_help = "Examples:
  find call sites:   gcode grep -F \"spawn_ui_server(\" [PATH...] -m 50
  read function:    gcode search-symbol \"spawn_ui_server\" --kind function
                    gcode symbol <id>
  locate by line:   gcode symbol-at src/auth.ts:42
  find config key:  gcode grep -F \"config.ui.mode\" [PATH...] -m 50"
)]
pub(crate) struct Cli {
    /// Override project root (default: detect from cwd)
    #[arg(long, global = true)]
    pub(crate) project: Option<String>,

    /// Output format
    #[arg(long, global = true)]
    pub(crate) format: Option<output::Format>,

    /// Suppress warnings
    #[arg(long, global = true)]
    pub(crate) quiet: bool,

    /// Enable verbose output
    #[arg(long, global = true)]
    pub(crate) verbose: bool,

    /// Allow stale index data by skipping read-time freshness checks
    #[arg(long, global = true)]
    pub(crate) allow_stale: bool,

    #[command(subcommand)]
    pub(crate) command: Command,
}

const EVIDENCE_REQUEST_EXAMPLES: &str = r#"Examples:
  gcode evidence --request-json '{"schema_version":1,"operation":"read","read":{"kind":"commit_metadata"}}'
  gcode evidence --request-json '{"schema_version":1,"operation":"search","search":{"lane":"symbol","query":"main","paths":["src"]}}'
  gcode evidence --request-json '{"schema_version":1,"operation":"read","read":{"kind":"range","path":"src/main.rs","start_line":1,"end_line":40}}'
  gcode evidence --request-json '{"schema_version":1,"operation":"read","binding":{"project_id":"PROJECT_ID","commit_oid":"COMMIT_OID","tree_oid":"TREE_OID"},"read":{"kind":"range","path":"src/lib.rs","start_line":1,"end_line":1}}'

Search lanes are symbol, lexical_symbol, literal, regex, content, and hybrid.
Search paths are file or directory scopes relative to the project root. Omit
binding to resolve project_id, commit_oid, and tree_oid from --project or the
current directory. A bound request requires all three fields inside binding:
project_id from response.binding.project_id of an unbound request in the same
checkout, commit_oid from git rev-parse <commit>, and tree_oid from
git rev-parse '<commit>^{tree}'. Replace the example's uppercase placeholders.
Task project IDs or another checkout's persisted binding may differ."#;

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Emit the CLI contract for daemon conformance tests
    Contract,
    /// Print the embedded schema identity.
    SchemaIdentity {
        #[arg(long)]
        json: bool,
    },
    /// Read indexed working-tree evidence without agent or model orchestration
    #[command(after_help = EVIDENCE_REQUEST_EXAMPLES)]
    Evidence {
        /// Evidence request using the versioned JSON request contract
        #[arg(long, value_name = "JSON")]
        request_json: String,
        /// Write a diagnostic bundle beneath this machine's Gobby home
        #[arg(long)]
        output_debug_files: bool,
        /// Overrides the global flag so evidence help does not offer `text`.
        #[arg(long, hide = true, value_enum)]
        format: Option<output::Format>,
        /// Overrides the global flag so evidence help does not offer this bypass.
        #[arg(long, hide = true)]
        allow_stale: bool,
    },
    // ── Project Setup ────────────────────────────────────────────────
    /// Index this machine's registered Gobby checkout and install gcode skills
    Init,
    /// Index a directory (full or incremental). Writes symbols, files, and chunks to PostgreSQL hub
    Index {
        /// Path to index (default: project root)
        path: Option<String>,
        /// Index only specific files
        #[arg(long, num_args = 1..)]
        files: Option<Vec<String>>,
        /// Force full reindex (skip incremental hash check)
        #[arg(long)]
        full: bool,
        /// Fail C/C++ indexing when clangd or compile_commands.json semantics are unavailable
        #[arg(long)]
        require_cpp_semantics: bool,
        /// Synchronously update graph and vector projections after PostgreSQL indexing
        #[arg(long)]
        sync_projections: bool,
        /// Skip (exit 3) instead of blocking when another indexer holds the
        /// project index lock. Used by daemon-triggered per-file flushes so a
        /// concurrent reindex does not cause a blocking-waiter pileup (#17701).
        #[arg(long)]
        skip_if_locked: bool,
        /// Give up on a busy index lock after this many seconds instead of waiting the
        /// full default. Background hook runs use it so waiters cannot pile up.
        #[arg(long, value_name = "SECONDS", conflicts_with = "skip_if_locked")]
        lock_wait_seconds: Option<u64>,
    },
    /// Reconcile stranded index state and graph projection drift
    Repair,
    /// Pin the isolation marker's clean ancestor selectors into this overlay before indexing
    Pin,
    /// Show project index status
    Status,
    /// Clear index and force re-index
    Invalidate {
        /// Clear index state for this project id without resolving cwd project context
        #[arg(long)]
        project_id: Option<String>,
        /// Skip confirmation prompt
        #[arg(long)]
        force: bool,
    },
    /// Manage and inspect the code-index graph projection [requires FalkorDB]
    Graph {
        #[command(subcommand)]
        command: GraphCommand,
    },
    /// Manage the code-symbol vector projection [requires Qdrant and embeddings]
    Vector {
        #[command(subcommand)]
        command: VectorCommand,
    },
    /// Inspect embedding configuration consistency
    Embeddings {
        #[command(subcommand)]
        command: EmbeddingsCommand,
    },

    // ── Search (works in all modes) ──────────────────────────────────
    /// Hybrid symbol search: pg_search BM25 + semantic (Qdrant) + graph boost (FalkorDB)
    #[command(
        after_help = "`gcode search` is hybrid symbol search for fuzzy code concepts. Use `gcode search-symbol \"name\" [PATH...]` for a known symbol, `gcode grep -w identifier [PATH...] -m 50` for exact identifier occurrences, `gcode grep -F \"literal\" [PATH...] -m 50` for literal text, and `gcode search-content \"query\" [PATH...]` for repository text, docs, or config."
    )]
    Search {
        query: String,
        /// Optional file paths or globs to filter results
        #[arg(value_name = "PATH")]
        paths: Vec<String>,
        #[arg(long, default_value = "10")]
        limit: usize,
        /// Skip first N results (for pagination)
        #[arg(long, default_value = "0")]
        offset: usize,
        /// Filter by symbol kind
        #[arg(long)]
        kind: Option<String>,
        /// Filter by source language (e.g. rust, python, css)
        #[arg(long)]
        language: Option<String>,
        /// Page complete results to an approximate token budget
        #[arg(long, value_parser = positive_usize)]
        token_budget: Option<usize>,
    },
    /// Exact-first symbol/name search with deterministic ranking
    SearchSymbol {
        query: String,
        /// Optional file paths or globs to filter results
        #[arg(value_name = "PATH")]
        paths: Vec<String>,
        #[arg(long, default_value = "10")]
        limit: usize,
        /// Skip first N results (for pagination)
        #[arg(long, default_value = "0")]
        offset: usize,
        /// Filter by symbol kind
        #[arg(long)]
        kind: Option<String>,
        /// Filter by source language (e.g. rust, python, css)
        #[arg(long)]
        language: Option<String>,
        /// Include FalkorDB graph neighbors in the exact-first ranking [requires graph backend]
        #[arg(long)]
        with_graph: bool,
        /// Page results to an approximate token budget
        #[arg(long, value_parser = positive_usize)]
        token_budget: Option<usize>,
    },
    /// pg_search BM25 search on symbol metadata (names, signatures, docstrings)
    SearchText {
        query: String,
        /// Optional file paths or globs to filter results
        #[arg(value_name = "PATH")]
        paths: Vec<String>,
        #[arg(long, default_value = "10")]
        limit: usize,
        /// Skip first N results (for pagination)
        #[arg(long, default_value = "0")]
        offset: usize,
        /// Filter by source language (e.g. rust, python, css)
        #[arg(long)]
        language: Option<String>,
        /// Page results to an approximate token budget
        #[arg(long, value_parser = positive_usize)]
        token_budget: Option<usize>,
    },
    /// pg_search BM25 search on file content chunks
    SearchContent {
        query: String,
        /// Optional file paths or globs to filter results
        #[arg(value_name = "PATH")]
        paths: Vec<String>,
        #[arg(long, default_value = "10")]
        limit: usize,
        /// Skip first N results (for pagination)
        #[arg(long, default_value = "0")]
        offset: usize,
        /// Filter by source language (e.g. rust, python, css)
        #[arg(long)]
        language: Option<String>,
        /// Page results to an approximate token budget
        #[arg(long, value_parser = positive_usize)]
        token_budget: Option<usize>,
    },
    /// Indexed grep: exact pattern search on content chunks
    #[command(
        after_help = "gcode grep is indexed search over code_content_chunks. Accepted flags: -F -i -w -l -m -A -B -C -g plus accepted no-ops -E -n -r -R. Remaining grep/rg flags are not supported; use raw `rg` for filesystem grep.\n\nPatterns are Rust regex, not grep BRE: write alternation as `a|b`, because `a\\|b` matches a literal pipe and returns no matches."
    )]
    Grep {
        /// Pattern to search for (Rust regex, or fixed string with -F)
        #[arg(value_parser = non_empty_grep_pattern)]
        pattern: String,
        /// Optional file paths or globs to filter results
        #[arg(value_name = "PATH")]
        paths: Vec<String>,
        /// Treat pattern as fixed string, not regex
        #[arg(short = 'F', long)]
        fixed_strings: bool,
        /// Match case-insensitively
        #[arg(short = 'i', long)]
        ignore_case: bool,
        /// Match only standalone ASCII identifier words
        #[arg(short = 'w', long)]
        word: bool,
        /// List matching file paths instead of matching lines (rg -l)
        #[arg(short = 'l', long)]
        files_with_matches: bool,
        /// Accepted no-op: patterns are already extended regex (grep/rg -E)
        #[arg(short = 'E', long = "extended-regexp", hide = true)]
        extended_regexp: bool,
        /// Accepted no-op: line numbers are always shown (grep/rg -n)
        #[arg(short = 'n', long = "line-number", hide = true)]
        line_number: bool,
        /// Accepted no-op: indexed grep is always recursive (grep -r/-R)
        #[arg(short = 'r', long = "recursive", hide = true)]
        recursive: bool,
        #[arg(short = 'R', hide = true)]
        recursive_dereference: bool,
        /// Show N context lines before match
        #[arg(short = 'B', long)]
        before_context: Option<usize>,
        /// Show N context lines after match
        #[arg(short = 'A', long)]
        after_context: Option<usize>,
        /// Show N context lines before and after match
        #[arg(short = 'C', long)]
        context: Option<usize>,
        /// Glob pattern to filter files, ANDed with PATH filters when both are present
        /// (bare globs match basenames; slash globs match paths)
        #[arg(short = 'g', long)]
        glob: Vec<String>,
        /// Maximum matching lines to include, up to 10000
        #[arg(short = 'm', long = "limit", visible_alias = "max-count", value_parser = grep_max_count)]
        max_count: Option<usize>,
        /// Skip first N matches (for pagination)
        #[arg(long, default_value = "0")]
        offset: usize,
        /// Page results to an approximate token budget
        #[arg(long, value_parser = positive_usize)]
        token_budget: Option<usize>,
    },

    // ── Symbol Retrieval (works in all modes) ────────────────────────
    /// Hierarchical AST symbol tree for a parser-backed source file
    Outline {
        file: String,
        #[arg(long, value_parser = positive_usize)]
        limit: Option<usize>,
        #[arg(long, default_value = "0")]
        offset: usize,
        #[arg(long, value_parser = positive_usize)]
        token_budget: Option<usize>,
    },
    /// Fetch symbol source code by ID (byte-offset read)
    Symbol { id: String },
    /// Fetch symbol source code at PATH:LINE or PATH:LINE:COLUMN
    SymbolAt {
        /// Location containing line information; conflicts with separate LINE
        #[arg(value_name = "PATH[:LINE[:COLUMN]]")]
        location: String,
        /// 1-based line number; do not pass when LOCATION already includes a line
        #[arg(value_name = "LINE", value_parser = positive_usize)]
        line: Option<usize>,
    },
    /// Batch retrieve symbol source by ID and report stale or missing IDs
    #[command(
        after_help = "Edited files invalidate content-derived symbol IDs. Rerun `gcode outline <file> --verbose` for current IDs, or use `gcode symbol-at <path:line>`."
    )]
    Symbols {
        ids: Vec<String>,
        #[arg(long, value_parser = positive_usize)]
        limit: Option<usize>,
        #[arg(long, default_value = "0")]
        offset: usize,
        #[arg(long, value_parser = positive_usize)]
        token_budget: Option<usize>,
    },
    /// List distinct symbol kinds in the index
    Kinds {
        #[arg(long, value_parser = positive_usize)]
        limit: Option<usize>,
        #[arg(long, default_value = "0")]
        offset: usize,
        #[arg(long, value_parser = positive_usize)]
        token_budget: Option<usize>,
    },
    /// File tree with symbol counts
    Tree {
        /// Project file, directory, or glob filter (repeatable; OR semantics)
        #[arg(value_name = "PATH")]
        paths: Vec<String>,
        #[arg(long, value_parser = positive_usize)]
        limit: Option<usize>,
        #[arg(long, default_value = "0")]
        offset: usize,
        #[arg(long, value_parser = positive_usize)]
        token_budget: Option<usize>,
    },
    // ── Dependency Graph (requires graph backend) ──────────────────────
    /// Find callers of a symbol query, resolved to a canonical symbol ID [requires graph backend]
    Callers {
        symbol_name: String,
        #[arg(long, default_value = "10")]
        limit: usize,
        /// Skip first N results (for pagination)
        #[arg(long, default_value = "0")]
        offset: usize,
        #[arg(long, value_parser = positive_usize)]
        token_budget: Option<usize>,
    },
    /// Find callees of a symbol query, resolved to a canonical symbol ID [requires graph backend]
    Callees {
        symbol_name: String,
        #[arg(long, default_value = "10")]
        limit: usize,
        /// Skip first N results (for pagination)
        #[arg(long, default_value = "0")]
        offset: usize,
        #[arg(long, value_parser = positive_usize)]
        token_budget: Option<usize>,
    },
    /// Find incoming call usages of a symbol query, resolved to a canonical symbol ID [requires graph backend]
    Usages {
        symbol_name: String,
        #[arg(long, default_value = "10")]
        limit: usize,
        /// Skip first N results (for pagination)
        #[arg(long, default_value = "0")]
        offset: usize,
        /// Page complete results to an approximate token budget
        #[arg(long, value_parser = positive_usize)]
        token_budget: Option<usize>,
    },
    /// Show import graph for a file [requires graph backend]
    Imports {
        file: String,
        #[arg(long, value_parser = positive_usize)]
        limit: Option<usize>,
        #[arg(long, default_value = "0")]
        offset: usize,
        #[arg(long, value_parser = positive_usize)]
        token_budget: Option<usize>,
    },
    /// Shortest CALLS path from one symbol query to another [requires graph backend]
    Path {
        /// Source symbol query
        #[arg(value_name = "SYMBOL_A")]
        symbol_a: String,
        /// Target symbol query
        #[arg(value_name = "SYMBOL_B")]
        symbol_b: String,
        /// Maximum CALLS hops to search
        #[arg(long, default_value_t = DEFAULT_SYMBOL_PATH_MAX_DEPTH, value_parser = positive_usize)]
        max_depth: usize,
    },
    /// Transitive impact analysis for a symbol query, resolved to a canonical symbol ID [requires graph backend]
    BlastRadius {
        /// Symbol query
        target: String,
        #[arg(long, default_value = "3")]
        depth: usize,
        #[arg(long, value_parser = positive_usize)]
        limit: Option<usize>,
        #[arg(long, default_value = "0")]
        offset: usize,
        /// Page results to an approximate token budget
        #[arg(long, value_parser = positive_usize)]
        token_budget: Option<usize>,
    },

    // ── Project Management ───────────────────────────────────────────
    /// Directory-grouped project stats
    RepoOutline {
        #[arg(long, value_parser = positive_usize)]
        limit: Option<usize>,
        #[arg(long, default_value = "0")]
        offset: usize,
        #[arg(long, value_parser = positive_usize)]
        token_budget: Option<usize>,
    },
    /// List indexed projects
    Projects,
    /// Validate or apply exact manifest-bound retirement of missing file content
    RetireFiles {
        /// Private manifest containing exact project, path and content identities
        #[arg(long)]
        manifest: String,
        /// Delete admitted content and projections; requires a durable receipt
        #[arg(long, requires = "receipt")]
        apply: bool,
        /// Private receipt file for interruption-safe progress
        #[arg(long, requires = "apply")]
        receipt: Option<String>,
    },
    /// Remove stale projects and garbage-collect unreferenced content versions across indexed projects
    Prune {
        /// Skip confirmation prompt
        #[arg(long)]
        force: bool,
        /// Retain unreferenced content and recent Git history for this many days
        /// (matches the daemon's `code_index.content_retention_days` default)
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
        retention_days: u32,
        /// Stop content garbage collection after this many seconds and report the
        /// remaining versions as deferred to a later run (requires --project)
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        max_seconds: Option<u64>,
    },
}

#[derive(Subcommand)]
pub(crate) enum GraphCommand {
    /// Sync one indexed file into the code-index graph projection
    SyncFile {
        /// Indexed file path to sync
        #[arg(long)]
        file: String,
        /// Skip sync if indexed file not found (daemon/background-worker only)
        #[arg(long)]
        allow_missing_indexed_file: bool,
    },
    /// Clear the current project's code-index graph projection
    Clear {
        /// Clear graph projection for this project id without resolving cwd project context
        #[arg(long)]
        project_id: Option<String>,
        /// Clear only if the project is still orphaned under the maintenance grant
        #[arg(long, requires = "project_id")]
        orphan_only: bool,
    },
    /// Rebuild the current project's code-index graph projection from PostgreSQL facts
    Rebuild,
    /// Remove project-wide orphaned graph nodes (run periodically; not on every file sync)
    CleanupOrphans,
    /// List every project namespace the code-index graph holds
    Projects {
        /// Use a maintenance target without resolving a checkout
        #[arg(long, conflicts_with = "project")]
        project_id: Option<String>,
    },
    /// Generate a project graph report
    Report {
        /// Number of top hotspot and target rows to include
        #[arg(long, default_value = "10")]
        top_n: usize,
    },
    /// Show an overview graph for the current project
    Overview {
        /// Maximum files to include
        #[arg(long, default_value = "100")]
        limit: usize,
    },
    /// Show graph nodes and links for one indexed file
    File {
        /// Indexed file path to inspect
        #[arg(long)]
        file: String,
    },
    /// Show graph neighbors for one symbol ID
    Neighbors {
        /// Symbol ID to inspect
        #[arg(long)]
        symbol_id: String,
        #[arg(long, default_value = "100")]
        limit: usize,
    },
    /// Show transitive graph impact for a symbol ID or file path
    #[command(group(
        ArgGroup::new("target")
            .required(true)
            .args(["symbol_id", "file"])
    ))]
    BlastRadius {
        /// Symbol ID to inspect
        #[arg(long)]
        symbol_id: Option<String>,
        /// Indexed file path to inspect
        #[arg(long)]
        file: Option<String>,
        #[arg(long, default_value = "3")]
        depth: usize,
        #[arg(long, default_value = "100")]
        limit: usize,
    },
    /// Render a scoped graph view (fcg, mcg, or class-hierarchy)
    View(GraphViewArgs),
}

#[derive(Subcommand)]
pub(crate) enum VectorCommand {
    /// Sync one indexed file into the code-symbol vector projection
    SyncFile {
        /// Indexed file path to sync
        #[arg(long)]
        file: String,
        /// Skip sync if indexed file not found (daemon/background-worker only)
        #[arg(long)]
        allow_missing_indexed_file: bool,
    },
    /// Clear the current project's code-symbol vector projection
    Clear {
        /// Clear vector projection for this project id without resolving cwd project context
        #[arg(long)]
        project_id: Option<String>,
        /// Delete the project's whole code-symbol collection instead of its points (project purge)
        #[arg(long)]
        drop_collection: bool,
        /// Clear only if the project is still orphaned under the maintenance grant
        #[arg(long, requires = "project_id")]
        orphan_only: bool,
    },
    /// Rebuild the current project's code-symbol vector projection from PostgreSQL facts.
    /// Resumes an interrupted rebuild by embedding only files not yet synced.
    Rebuild {
        /// Re-embed every file, even ones already synced
        #[arg(long)]
        full: bool,
    },
    /// Dry-run inventory of code-symbol vectors against PostgreSQL. Deletes nothing
    /// unless --apply is given with the digest of a reviewed dry run.
    Reconcile {
        /// Apply the plan whose inventory digest matches --expect-digest
        #[arg(long, requires = "expect_digest", requires = "receipt")]
        apply: bool,
        /// Inventory digest (sha256:...) from a dry run of the same project
        #[arg(long, requires = "apply")]
        expect_digest: Option<String>,
        /// Receipt file recording the apply run; must sit in a private directory outside the repository
        #[arg(long, requires = "apply")]
        receipt: Option<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum EmbeddingsCommand {
    /// Emit embedding configuration doctor JSON
    Doctor,
}

fn non_empty_grep_pattern(value: &str) -> Result<String, String> {
    if value.is_empty() {
        Err("gcode grep pattern cannot be empty".to_string())
    } else {
        Ok(value.to_string())
    }
}

pub(super) fn positive_usize(value: &str) -> Result<usize, String> {
    bounded_positive_usize(value, MAX_POSITIVE_USIZE_ARG, "value")
}

fn grep_max_count(value: &str) -> Result<usize, String> {
    bounded_positive_usize(value, MAX_GREP_MAX_COUNT, "--limit")
}

pub(super) fn bounded_positive_usize(value: &str, max: usize, name: &str) -> Result<usize, String> {
    let parsed = value
        .parse::<usize>()
        .map_err(|_| format!("{name} must be a positive integer"))?;
    if parsed == 0 {
        Err(format!("{name} must be a positive integer"))
    } else if parsed > max {
        Err(format!("{name} must be no more than {max}"))
    } else {
        Ok(parsed)
    }
}

pub(crate) fn effective_format(
    explicit_format: Option<output::Format>,
    command: &Command,
) -> output::Format {
    explicit_format.unwrap_or_else(|| {
        if command.is_navigation() {
            output::Format::Text
        } else {
            output::Format::Json
        }
    })
}

pub(crate) fn effective_token_budget(format: output::Format, command: &Command) -> Option<usize> {
    command.requested_token_budget().or_else(|| {
        (matches!(format, output::Format::Text) && command.is_paged_navigation())
            .then_some(crate::commands::token_budget::AUTOMATIC_TEXT_TOKEN_BUDGET)
    })
}

impl Command {
    fn is_navigation(&self) -> bool {
        matches!(
            self,
            Self::Search { .. }
                | Self::SearchSymbol { .. }
                | Self::SearchText { .. }
                | Self::SearchContent { .. }
                | Self::Grep { .. }
                | Self::Outline { .. }
                | Self::Symbol { .. }
                | Self::SymbolAt { .. }
                | Self::Symbols { .. }
                | Self::Kinds { .. }
                | Self::Tree { .. }
                | Self::Callers { .. }
                | Self::Callees { .. }
                | Self::Usages { .. }
                | Self::Imports { .. }
                | Self::Path { .. }
                | Self::BlastRadius { .. }
                | Self::RepoOutline { .. }
        )
    }

    fn is_paged_navigation(&self) -> bool {
        self.is_navigation()
            && !matches!(
                self,
                Self::Symbol { .. } | Self::SymbolAt { .. } | Self::Path { .. }
            )
    }

    fn requested_token_budget(&self) -> Option<usize> {
        match self {
            Self::Search { token_budget, .. }
            | Self::SearchSymbol { token_budget, .. }
            | Self::SearchText { token_budget, .. }
            | Self::SearchContent { token_budget, .. }
            | Self::Grep { token_budget, .. }
            | Self::Outline { token_budget, .. }
            | Self::Symbols { token_budget, .. }
            | Self::Kinds { token_budget, .. }
            | Self::Tree { token_budget, .. }
            | Self::Callers { token_budget, .. }
            | Self::Callees { token_budget, .. }
            | Self::Usages { token_budget, .. }
            | Self::Imports { token_budget, .. }
            | Self::BlastRadius { token_budget, .. }
            | Self::RepoOutline { token_budget, .. } => *token_budget,
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod symbol_at_tests;

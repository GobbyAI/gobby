use crate::{commands, config, freshness, output};
use clap::Parser as _;
use std::path::Path;

use crate::cli::{
    self, Cli, Command, EmbeddingsCommand, GraphCommand, GraphViewSeed, VectorCommand,
};

#[path = "dispatch_navigation.rs"]
mod navigation;
mod usage;

static STDERR_LOGGER: StderrLogger = StderrLogger;

struct StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!("{}: {}", record.level(), record.args());
        }
    }

    fn flush(&self) {}
}

fn init_logger(quiet: bool) {
    let rust_log = std::env::var("RUST_LOG").ok();
    let _ = log::set_logger(&STDERR_LOGGER);
    log::set_max_level(stderr_log_level(quiet, rust_log.as_deref()));
}

fn stderr_log_level(quiet: bool, rust_log: Option<&str>) -> log::LevelFilter {
    if quiet {
        return log::LevelFilter::Off;
    }
    rust_log
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(log::LevelFilter::Warn)
}

pub(super) fn ensure_project_fresh(ctx: &config::Context, disabled: bool) -> anyhow::Result<()> {
    ensure_scope_fresh(ctx, disabled, freshness::FreshnessScope::Project).map(drop)
}

/// Whole-project freshness for a read-only navigation lane, which answers from
/// the indexed rows past the foreground budget rather than reconciling inline.
pub(super) fn ensure_project_read_fresh(
    ctx: &config::Context,
    disabled: bool,
) -> anyhow::Result<()> {
    ensure_scope_fresh(ctx, disabled, freshness::FreshnessScope::ProjectRead).map(drop)
}

fn ensure_files_fresh(
    ctx: &config::Context,
    disabled: bool,
    files: Vec<std::path::PathBuf>,
) -> anyhow::Result<()> {
    ensure_scope_fresh(ctx, disabled, freshness::FreshnessScope::Files(files)).map(drop)
}

/// Checks freshness for `scope`. Returns the stale paths in scope, so grep reads them
/// rather than walking the checkout again; `None` when the check does not know them. A
/// disabled check and a busy refresh lock return an empty set, so the read serves the
/// existing index as it stands, and so does a held checkout, whose files no refresh may
/// read by name.
pub(super) fn ensure_scope_fresh(
    ctx: &config::Context,
    disabled: bool,
    scope: freshness::FreshnessScope,
) -> anyhow::Result<Option<Vec<String>>> {
    if config::anchored::current().is_some() {
        return Ok(Some(Vec::new()));
    }
    warn_if_freshness_skipped(ctx, disabled);
    if disabled {
        return Ok(Some(Vec::new()));
    }
    let freshness::ReadFreshness { status, stale } = freshness::ensure_read_fresh(ctx, scope)?;
    warn_if_busy(ctx, status);
    Ok(stale)
}

pub(super) fn ensure_file_fresh(
    ctx: &config::Context,
    disabled: bool,
    file: &str,
) -> anyhow::Result<()> {
    ensure_files_fresh(ctx, disabled, vec![std::path::PathBuf::from(file)])
}

pub(super) fn ensure_symbol_fresh(
    ctx: &config::Context,
    disabled: bool,
    id: &str,
) -> anyhow::Result<()> {
    // A held checkout serves the index as it stands: no refresh reads its files by name.
    if config::anchored::current().is_some() {
        return Ok(());
    }
    warn_if_freshness_skipped(ctx, disabled);
    if !disabled {
        warn_if_busy(ctx, freshness::ensure_symbol_fresh(ctx, id)?);
    }
    Ok(())
}

pub(super) fn resolve_exact_file(
    ctx: &config::Context,
    cwd: &Path,
    file: &str,
) -> anyhow::Result<String> {
    Ok(commands::scope::resolve_path_input(
        ctx,
        cwd,
        commands::scope::ScopedPathInput::ExactFile(file),
    )?)
}

fn warn_if_busy(ctx: &config::Context, status: freshness::FreshnessStatus) {
    if let Some(line) = freshness_warning(ctx.quiet, &status) {
        log::warn!("{line}");
    }
}

fn freshness_warning(quiet: bool, status: &freshness::FreshnessStatus) -> Option<String> {
    if quiet {
        return None;
    }
    match status {
        freshness::FreshnessStatus::SkippedBusy(_) => status.busy_warning(),
        freshness::FreshnessStatus::Stale(_) => status.stale_warning(),
        freshness::FreshnessStatus::Deferred(_) => status.deferred_warning(),
        freshness::FreshnessStatus::Degraded(error) => Some(format!(
            "warning: index refresh failed ({error}); serving existing index \
             (pass --allow-stale to skip this check)"
        )),
        freshness::FreshnessStatus::Checked => None,
    }
}

fn freshness_skip_notice(quiet: bool, allow_stale: bool) -> Option<&'static str> {
    (allow_stale && !quiet).then_some("freshness check skipped (--allow-stale)")
}

fn warn_if_freshness_skipped(ctx: &config::Context, allow_stale: bool) {
    if let Some(line) = freshness_skip_notice(ctx.quiet, allow_stale) {
        eprintln!("{line}");
    }
}

fn service_config_selection(
    command: &Command,
    evidence_request: Option<&crate::evidence::EvidenceRequest>,
) -> config::ServiceConfigSelection {
    use config::ServiceConfigSelection;

    match command {
        Command::Index { .. } => ServiceConfigSelection::all().parent_optional(),
        Command::Repair => ServiceConfigSelection::falkordb_only(),
        Command::Status => ServiceConfigSelection::projection_cleanup().parent_optional(),
        Command::Invalidate { .. } => ServiceConfigSelection::projection_cleanup(),
        Command::Graph { .. }
        | Command::Callers { .. }
        | Command::Callees { .. }
        | Command::Usages { .. }
        | Command::Imports { .. }
        | Command::Path { .. }
        | Command::BlastRadius { .. } => ServiceConfigSelection::falkordb_only(),
        Command::Vector {
            command: VectorCommand::Reconcile { .. },
        } => ServiceConfigSelection::qdrant_only(),
        Command::Vector { .. } | Command::Embeddings { .. } => ServiceConfigSelection::vectors(),
        Command::Search { .. } => ServiceConfigSelection::hybrid_search(),
        Command::Evidence { .. } => commands::evidence::service_config_selection(
            evidence_request.expect("evidence request preflighted before service resolution"),
        ),
        Command::SearchSymbol { with_graph, .. } => {
            if *with_graph {
                ServiceConfigSelection::falkordb_only()
            } else {
                ServiceConfigSelection::database_only()
            }
        }
        Command::Contract
        | Command::SchemaIdentity { .. }
        | Command::Init
        | Command::Projects
        | Command::SearchText { .. }
        | Command::SearchContent { .. }
        | Command::Grep { .. }
        | Command::Outline { .. }
        | Command::Symbol { .. }
        | Command::SymbolAt { .. }
        | Command::Symbols { .. }
        | Command::Kinds { .. }
        | Command::Tree { .. }
        | Command::RepoOutline { .. }
        | Command::Pin => ServiceConfigSelection::database_only(),
        Command::Prune { .. } | Command::RetireFiles { .. } => {
            ServiceConfigSelection::projection_cleanup()
        }
    }
}

fn dispatch_early_command(cli: &Cli, format: output::Format) -> anyhow::Result<bool> {
    match &cli.command {
        Command::Init => {
            let root = match &cli.project {
                Some(p) => std::path::PathBuf::from(p).canonicalize()?,
                None => config::detect_project_root()?,
            };
            commands::init::run(&root, format, cli.quiet)?;
            Ok(true)
        }
        Command::Contract => {
            match format {
                output::Format::Json => output::print_json(&crate::contract::contract())?,
                output::Format::Text => output::print_text("gcode CLI contract v1")?,
            }
            Ok(true)
        }
        Command::SchemaIdentity { json } => {
            anyhow::ensure!(*json, "schema-identity requires --json");
            println!(
                "{}",
                serde_json::to_string(&gobby_core::schema::SchemaIdentityContract::embedded())?
            );
            Ok(true)
        }
        Command::Projects => {
            commands::status::projects(format)?;
            Ok(true)
        }
        Command::Prune {
            force,
            retention_days,
            max_seconds,
        } => {
            commands::status::prune(
                *force,
                cli.project.as_deref(),
                cli.quiet,
                *retention_days,
                *max_seconds,
            )?;
            Ok(true)
        }
        Command::Invalidate {
            project_id: Some(project_id),
            force,
        } => {
            let ctx = config::Context::resolve_for_project_id_with_services(
                project_id,
                cli.quiet,
                config::ServiceConfigSelection::projection_cleanup(),
            )?;
            commands::status::invalidate(&ctx, *force, format)?;
            Ok(true)
        }
        Command::Graph {
            command:
                GraphCommand::Clear {
                    project_id: Some(project_id),
                    orphan_only,
                },
        } => {
            let ctx = config::Context::resolve_for_project_id_with_services(
                project_id,
                cli.quiet,
                config::ServiceConfigSelection::falkordb_only(),
            )?;
            commands::graph::clear_with_mode(&ctx, format, *orphan_only)?;
            Ok(true)
        }
        Command::Graph {
            command:
                GraphCommand::Projects {
                    project_id: Some(project_id),
                },
        } => {
            if cli.project.is_some() {
                let error = clap::Error::raw(
                    clap::error::ErrorKind::ArgumentConflict,
                    "the argument '--project-id <PROJECT_ID>' cannot be used with '--project <PROJECT>'",
                );
                return Err(usage::usage_error_from_clap(&error).into());
            }
            let ctx = config::Context::resolve_for_project_id_with_services(
                project_id,
                cli.quiet,
                config::ServiceConfigSelection::falkordb_only(),
            )?;
            commands::graph::projects(&ctx, format)?;
            Ok(true)
        }
        Command::Vector {
            command:
                VectorCommand::Clear {
                    project_id: Some(project_id),
                    drop_collection,
                    orphan_only,
                },
        } => {
            let ctx = config::Context::resolve_for_project_id_with_services(
                project_id,
                cli.quiet,
                config::ServiceConfigSelection::projection_cleanup(),
            )?;
            commands::vector::clear_with_mode(&ctx, *drop_collection, format, *orphan_only)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn print_typed_error(
    print: impl FnOnce() -> anyhow::Result<()>,
    exit: u8,
) -> std::process::ExitCode {
    if let Err(print_error) = print() {
        eprintln!("Error: {print_error:?}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::from(exit)
}

pub(crate) struct ClassifiedRunError<'a> {
    pub exit: u8,
    printer: Option<Box<dyn FnOnce() -> anyhow::Result<()> + 'a>>,
}

pub(crate) fn classify_run_error(error: &anyhow::Error) -> ClassifiedRunError<'_> {
    if let Some(contract_error) = error.downcast_ref::<commands::graph::GraphSyncContractError>() {
        return ClassifiedRunError {
            exit: contract_error.exit_code(),
            printer: Some(Box::new(|| contract_error.print())),
        };
    }
    if let Some(doctor_exit) =
        error.downcast_ref::<commands::embeddings_doctor::EmbeddingsDoctorExit>()
    {
        return ClassifiedRunError {
            exit: doctor_exit.exit_code(),
            printer: Some(Box::new(|| doctor_exit.print())),
        };
    }
    if let Some(cli_error) = error.downcast_ref::<crate::cli_error::CliError>() {
        return ClassifiedRunError {
            exit: cli_error.exit_status,
            printer: Some(Box::new(|| cli_error.print())),
        };
    }
    if let Some(grant_error) = error.downcast_ref::<gobby_core::grant::GrantError>() {
        let cli_error = crate::cli_error::CliError::grant(grant_error.clone());
        return ClassifiedRunError {
            exit: cli_error.exit_status,
            printer: Some(Box::new(move || cli_error.print())),
        };
    }
    ClassifiedRunError {
        exit: 1,
        printer: None,
    }
}

pub(crate) fn run_with_exit_code() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            let classified = classify_run_error(&error);
            if let Some(print) = classified.printer {
                return print_typed_error(print, classified.exit);
            }
            eprintln!("Error: {error:?}");
            std::process::ExitCode::from(classified.exit)
        }
    }
}

fn run() -> anyhow::Result<()> {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => return usage::handle_parse_error(error),
    };
    init_logger(cli.quiet);
    let fence = match &cli.command {
        Command::Repair
        | Command::Index { full: true, .. }
        | Command::Vector {
            command: VectorCommand::Rebuild { .. } | VectorCommand::Reconcile { .. },
        } => gobby_core::write_fence::WriteFence::from_env(&|name| {
            std::env::var_os(name).map(|value| value.into_string().unwrap_or_default())
        })
        .map_err(|_| anyhow::anyhow!("invalid write fence environment"))?,
        _ => None,
    };
    // A tool-chat principal is held to its checkout before any path is resolved.
    config::anchored::admit(&cli)?;
    let format = cli::effective_format(cli.format, &cli.command);
    let effective_token_budget = cli::effective_token_budget(format, &cli.command);
    let evidence_request = match &cli.command {
        Command::Evidence {
            request_json,
            format: evidence_format,
            allow_stale,
            ..
        } => Some(commands::evidence::preflight(
            request_json,
            evidence_format.unwrap_or(format),
            cli.allow_stale || *allow_stale,
            cli.project.as_deref(),
        )?),
        _ => None,
    };

    // Commands that must run before Context::resolve() (work on uninitialized projects)
    if dispatch_early_command(&cli, format)? {
        return Ok(());
    }

    let mut index_timings = matches!(&cli.command, Command::Index { .. })
        .then(|| crate::index::indexer::IndexTimings::new("dispatch.context"));
    let mut ctx = config::Context::resolve_with_services(
        cli.project.as_deref(),
        cli.quiet,
        service_config_selection(
            &cli.command,
            evidence_request.as_ref().map(|value| &value.request),
        ),
    )
    .map_err(|error| {
        if evidence_request.is_some() {
            commands::evidence::classify_context_error(error)
        } else {
            error
        }
    })?;
    config::anchored::bind(&ctx)?;
    if let Some(fence) = fence {
        ctx.index_lease = Some(crate::db::IndexLease::for_child(fence));
        ctx.admit_index_effect()?;
    }
    if let Some(timings) = &mut index_timings {
        timings.phase("dispatch.command");
    }
    let cwd = std::env::current_dir()?;

    if navigation::dispatch(
        &ctx,
        &cwd,
        &cli.command,
        format,
        effective_token_budget,
        cli.allow_stale,
        cli.verbose,
    )? {
        return Ok(());
    }

    match cli.command {
        // These commands are handled before Context::resolve(); this arm keeps the
        // exhaustive match explicit if the early-dispatch block returns normally.
        Command::Contract
        | Command::SchemaIdentity { .. }
        | Command::Init
        | Command::Projects
        | Command::Prune { .. } => Ok(()),
        Command::Evidence {
            output_debug_files, ..
        } => commands::evidence::run(
            &ctx,
            evidence_request.expect("evidence request preflighted before dispatch"),
            output_debug_files,
        ),
        Command::RetireFiles {
            manifest,
            apply,
            receipt,
        } => commands::status::retire_files::run(
            &ctx,
            std::path::Path::new(&manifest),
            apply,
            receipt.as_deref().map(std::path::Path::new),
        ),
        Command::Index {
            path,
            files,
            full,
            require_cpp_semantics,
            sync_projections,
            skip_if_locked,
            lock_wait_seconds,
        } => commands::index::run(
            &ctx,
            &cwd,
            path,
            files,
            full,
            require_cpp_semantics,
            sync_projections,
            skip_if_locked,
            lock_wait_seconds,
            format,
        ),
        Command::Repair => commands::repair::run(&ctx, format),
        Command::Pin => commands::pin::run(&ctx, format),
        Command::Status => {
            ensure_project_read_fresh(&ctx, cli.allow_stale)?;
            commands::status::run(&ctx, format)
        }
        Command::Invalidate {
            project_id: None,
            force,
        } => commands::status::invalidate(&ctx, force, format),
        Command::Invalidate {
            project_id: Some(_),
            ..
        } => Ok(()),
        Command::Graph {
            command:
                GraphCommand::SyncFile {
                    file,
                    allow_missing_indexed_file,
                },
        } => {
            let file = resolve_exact_file(&ctx, &cwd, &file)?;
            commands::graph::sync_file(&ctx, &file, allow_missing_indexed_file, format)
        }
        Command::Graph {
            command: GraphCommand::Clear {
                project_id: None, ..
            },
        } => commands::graph::clear(&ctx, format),
        Command::Graph {
            command:
                GraphCommand::Clear {
                    project_id: Some(_),
                    ..
                },
        } => Ok(()),
        Command::Graph {
            command: GraphCommand::Rebuild,
        } => {
            // A rebuild writes the graph from the whole index, so it keeps the unbudgeted
            // Project reconcile rather than a deferred read of rows the checkout moved past.
            ensure_project_fresh(&ctx, cli.allow_stale)?;
            commands::graph::rebuild(&ctx, format)
        }
        Command::Graph {
            command: GraphCommand::CleanupOrphans,
        } => commands::graph::cleanup_orphans(&ctx, format),
        Command::Graph {
            command: GraphCommand::Projects { .. },
        } => commands::graph::projects(&ctx, format),
        Command::Graph {
            command: GraphCommand::Report { top_n },
        } => {
            ensure_project_read_fresh(&ctx, cli.allow_stale)?;
            commands::graph::report(&ctx, top_n, format)
        }
        Command::Vector {
            command:
                VectorCommand::SyncFile {
                    file,
                    allow_missing_indexed_file,
                },
        } => {
            let file = resolve_exact_file(&ctx, &cwd, &file)?;
            if !allow_missing_indexed_file {
                ensure_file_fresh(&ctx, cli.allow_stale, &file)?;
            }
            commands::vector::sync_file(&ctx, &file, allow_missing_indexed_file, format)
        }
        Command::Vector {
            command:
                VectorCommand::Clear {
                    project_id: None,
                    drop_collection,
                    ..
                },
        } => commands::vector::clear(&ctx, drop_collection, format),
        Command::Vector {
            command:
                VectorCommand::Clear {
                    project_id: Some(_),
                    ..
                },
        } => Ok(()),
        Command::Vector {
            command: VectorCommand::Rebuild { full },
        } => {
            // A vector rebuild embeds the whole index, so it keeps the unbudgeted Project
            // reconcile rather than a deferred read of rows the checkout moved past.
            ensure_project_fresh(&ctx, cli.allow_stale)?;
            commands::vector::rebuild(&ctx, full, format)
        }
        Command::Vector {
            command:
                VectorCommand::Reconcile {
                    apply,
                    expect_digest,
                    receipt,
                },
        } => commands::vector::reconcile::run_command(
            &ctx,
            apply,
            expect_digest.as_deref(),
            receipt.as_deref().map(std::path::Path::new),
            format,
        ),
        Command::Embeddings {
            command: EmbeddingsCommand::Doctor,
        } => commands::embeddings_doctor::run(&ctx),
        Command::Graph {
            command: GraphCommand::Overview { limit },
        } => {
            ensure_project_read_fresh(&ctx, cli.allow_stale)?;
            commands::graph::overview(&ctx, limit, format)
        }
        Command::Graph {
            command: GraphCommand::File { file },
        } => {
            let file = resolve_exact_file(&ctx, &cwd, &file)?;
            ensure_file_fresh(&ctx, cli.allow_stale, &file)?;
            commands::graph::file(&ctx, &file, format)
        }
        Command::Graph {
            command: GraphCommand::Neighbors { symbol_id, limit },
        } => {
            ensure_symbol_fresh(&ctx, cli.allow_stale, &symbol_id)?;
            commands::graph::neighbors(&ctx, &symbol_id, limit, format)
        }
        Command::Graph {
            command:
                GraphCommand::BlastRadius {
                    symbol_id,
                    file,
                    depth,
                    limit,
                },
        } => {
            let file = file
                .as_deref()
                .map(|file| resolve_exact_file(&ctx, &cwd, file))
                .transpose()?;
            ensure_project_read_fresh(&ctx, cli.allow_stale)?;
            commands::graph::graph_blast_radius(
                &ctx,
                symbol_id.as_deref(),
                file.as_deref(),
                depth,
                limit,
                format,
            )
        }
        Command::Graph {
            command: GraphCommand::View(mut args),
        } => {
            if let Some(GraphViewSeed::File(file)) = &mut args.seed {
                *file = resolve_exact_file(&ctx, &cwd, file)?;
            }
            ensure_project_read_fresh(&ctx, cli.allow_stale)?;
            commands::graph::view(&ctx, &args, format)?;
            config::anchored::print_notes(ctx.quiet);
            Ok(())
        }

        Command::Search { .. }
        | Command::SearchSymbol { .. }
        | Command::SearchText { .. }
        | Command::SearchContent { .. }
        | Command::Grep { .. }
        | Command::Outline { .. }
        | Command::Symbol { .. }
        | Command::SymbolAt { .. }
        | Command::Symbols { .. }
        | Command::Kinds { .. }
        | Command::Tree { .. }
        | Command::Callers { .. }
        | Command::Callees { .. }
        | Command::Usages { .. }
        | Command::Imports { .. }
        | Command::Path { .. }
        | Command::BlastRadius { .. }
        | Command::RepoOutline { .. } => unreachable!("navigation command dispatched earlier"),
    }
}

#[cfg(test)]
mod tests;

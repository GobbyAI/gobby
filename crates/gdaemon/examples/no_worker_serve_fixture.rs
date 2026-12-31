//! Isolated no-worker `gdaemon serve` for the start-sequence tests; never a production entry
//! point. Its readiness probes contact nothing and always fail.
#[cfg(all(unix, feature = "memory-recovery-fixture"))]
#[path = "no_worker_serve_fixture/memory_coordination.rs"]
mod memory_coordination;

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    feature = "memory-recovery-fixture"
))]
#[path = "no_worker_serve_fixture/composer_owners.rs"]
mod composer_owners;

#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    use gobby_daemon::{logging, serve, startup::StartForm};
    // Before any thread exists, as gdaemon's own main does.
    logging::install_pre_config();
    logging::capture_local_offset();
    // A fixture never re-executes.
    let probes = |_pool| probes::FixtureProbes;
    let mut args = std::env::args_os().skip(1);
    let arg = args.next();
    match arg.as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("--publish-embedded-templates") => {
            let imported: Option<fn() -> anyhow::Result<()>> = args
                .next()
                .filter(|arg| arg == "--import-landed")
                .map(|_| mark_import_complete as fn() -> anyhow::Result<()>);
            serve::run_template_fixture(
                probes,
                || {
                    std::fs::write("embedded-publication-complete", [])?;
                    Ok(())
                },
                imported,
            )
            .map(|_| ())
        }
        Some("--operator-memory") => operator_memory(probes),
        #[cfg(feature = "memory-recovery-fixture")]
        Some("--memory-recovery") => serve::run_memory_recovery_fixture(probes).map(|_| ()),
        #[cfg(not(feature = "memory-recovery-fixture"))]
        Some("--memory-recovery") => anyhow::bail!("build with --features memory-recovery-fixture"),
        #[cfg(feature = "memory-recovery-fixture")]
        Some("--memory-coordination") => {
            serve::run_memory_coordination_fixture(probes, memory_coordination::observe).map(|_| ())
        }
        #[cfg(not(feature = "memory-recovery-fixture"))]
        Some("--memory-coordination") => {
            anyhow::bail!("build with --features memory-recovery-fixture")
        }
        #[cfg(all(
            any(target_os = "linux", target_os = "macos"),
            feature = "memory-recovery-fixture"
        ))]
        Some("--composer-owners") => {
            serve::run_memory_coordination_fixture(probes, composer_owners::observe).map(|_| ())
        }
        #[cfg(not(feature = "memory-recovery-fixture"))]
        Some("--composer-owners") => {
            anyhow::bail!("build with --features memory-recovery-fixture")
        }
        _ => serve::run_form(StartForm::NoWorker, probes).map(|_| ()),
    }
}

#[cfg(unix)]
fn operator_memory<P, F>(probes: F) -> anyhow::Result<()>
where
    P: gobby_daemon::startup::readiness::ReadinessProbes + Send + Sync + 'static,
    F: FnOnce(std::sync::Arc<gobby_core::postgres_pool::Pool>) -> P,
{
    use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
    use gobby_daemon::mcp::routing::ToolKey;
    use gobby_daemon::mcp::surface::GatewayMount;
    use gobby_daemon::{serve, startup::StartForm};

    anyhow::ensure!(std::env::var("GOBBY_TEST_PROTECT").as_deref() == Ok("1"));
    let tools = [
        ToolKey::new("gobby-memory", "create_memory"),
        ToolKey::new("gobby-memory", "delete_memory"),
        ToolKey::new("gobby-memory", "update_memory"),
        ToolKey::new("gobby-memory", "move_memory"),
        ToolKey::new("gobby-memory", "promote_memory_to_global"),
        ToolKey::new("gobby-memory", "demote_memory_from_global"),
        ToolKey::new("gobby-memory", "restore_memory"),
        ToolKey::new("gobby-memory", "surface_memories"),
        ToolKey::new("gobby-review-learning", "list_check_keys"),
        ToolKey::new("gobby-review-learning", "recall_review_context"),
        ToolKey::new("gobby-review-learning", "recall_review_lessons_by_class"),
        ToolKey::new("gobby-review-learning", "recall_review_lessons_for_files"),
        ToolKey::new("gobby-review-learning", "record_review_lesson"),
        ToolKey::new("gobby-review-learning", "retire_review_lesson"),
    ];
    serve::run_form_with_native_tools(
        StartForm::NoWorker,
        RunnerMode::Rust,
        GatewayMount::Native,
        &tools,
        probes,
    )?;
    Ok(())
}

#[cfg(unix)]
fn mark_import_complete() -> anyhow::Result<()> {
    use std::io::Write as _;

    let mut invocations = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open("landed-import-invocations")?;
    writeln!(invocations, "completed")?;
    std::fs::write("landed-import-complete", [])?;
    Ok(())
}

#[cfg(unix)]
mod probes {
    use gobby_core::postgres_pool::PoolError;
    use gobby_daemon::startup::readiness::{ProbeError, ReadinessConfig, ReadinessProbes};

    /// Probes that fail without any connection.
    pub struct FixtureProbes;

    impl ReadinessProbes for FixtureProbes {
        async fn postgres(&self) -> Result<bool, ProbeError> {
            Err(ProbeError::Pool(PoolError::AcquireTimeout))
        }

        async fn qdrant(&self, _url: &str) -> bool {
            false
        }

        async fn falkor(&self, _config: &ReadinessConfig, _graph: &str) -> bool {
            false
        }
    }
}

#[cfg(not(unix))]
fn main() {}

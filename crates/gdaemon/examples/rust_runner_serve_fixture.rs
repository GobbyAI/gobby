//! Isolated Rust-mode `gdaemon serve` for the recovery serve and crash-point tests; never a
//! production entry point. Its readiness probes contact nothing and always pass. It dispatches
//! `schema sweep-test-schemas --age-hours <n>` to the real sweep CLI. The harness's `serve`
//! argument takes the fixture's normal serve path.
#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    use gobby_daemon::{
        lifecycle::worker_handshake::RunnerMode, logging, serve, startup::StartForm,
    };
    // Before any thread exists, as gdaemon's own main does.
    logging::install_pre_config();
    logging::capture_local_offset();
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let [domain, action, flag, age] = args.as_slice()
        && domain == "schema"
        && action == "sweep-test-schemas"
        && flag == "--age-hours"
    {
        return gobby_daemon::periodic::sweep::run_sweep_cli(age.parse()?);
    }
    serve::run_form_with_runner(StartForm::Worker, RunnerMode::Rust, |_pool| {
        probes::PassingProbes
    })
    // A fixture never re-executes.
    .map(|_| ())
}

#[cfg(unix)]
mod probes {
    use gobby_daemon::startup::readiness::{ProbeError, ReadinessConfig, ReadinessProbes};

    /// Probes that pass without any connection.
    pub struct PassingProbes;

    impl ReadinessProbes for PassingProbes {
        async fn postgres(&self) -> Result<bool, ProbeError> {
            Ok(true)
        }

        async fn qdrant(&self, _url: &str) -> bool {
            true
        }

        async fn falkor(&self, _config: &ReadinessConfig, _graph: &str) -> bool {
            true
        }
    }
}

#[cfg(not(unix))]
fn main() {}

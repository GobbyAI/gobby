//! Isolated Rust-mode `gdaemon serve` for the recovery serve and crash-point tests; never a
//! production entry point. Its readiness probes contact nothing and always pass. It ignores its
//! arguments, so the harness's `serve` argument is harmless.
#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    use gobby_daemon::{
        lifecycle::worker_handshake::RunnerMode, logging, serve, startup::StartForm,
    };
    // Before any thread exists, as gdaemon's own main does.
    logging::install_pre_config();
    logging::capture_local_offset();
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

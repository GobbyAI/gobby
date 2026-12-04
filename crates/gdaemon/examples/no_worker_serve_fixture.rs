//! Isolated no-worker `gdaemon serve` for the start-sequence tests; never a production entry
//! point. Its readiness probes contact nothing and always fail.
#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    use gobby_daemon::{logging, serve, startup::StartForm};
    // Before any thread exists, as gdaemon's own main does.
    logging::install_pre_config();
    logging::capture_local_offset();
    // A fixture never re-executes.
    serve::run_form(StartForm::NoWorker, |_pool| probes::FixtureProbes).map(|_| ())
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

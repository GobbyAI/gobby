//! Isolated Python-mode `gdaemon serve` for the tests that compare with or pin the Python runner;
//! never a production entry point. It is `gdaemon serve` with the production probes in every
//! respect but the runner mode, which the binary compiles to Rust.
#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    use gobby_daemon::{
        lifecycle::worker_handshake::RunnerMode,
        logging, serve,
        startup::{START_FORM, readiness::ProductionProbes},
    };
    // Before any thread exists, as gdaemon's own main does.
    logging::install_pre_config();
    logging::capture_local_offset();
    serve::run_form_with_runner(START_FORM, RunnerMode::Python, ProductionProbes::new)
        // A fixture never re-executes.
        .map(|_| ())
}

#[cfg(not(unix))]
fn main() {}

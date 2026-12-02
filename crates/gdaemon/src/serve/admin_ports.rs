//! The admin lifecycle ports the serve path installs.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::Pool;

use crate::admin_lifecycle::bindings::{
    SessionCookies, WorkerManagedActivation, WorkerNotices, WorkerProtectedRuns, WorkerStartProof,
};
use crate::admin_lifecycle::blockers::PgBlockerCounts;
use crate::admin_lifecycle::handlers::RestartGate;
use crate::admin_lifecycle::handoff_guard::PgHandoffGuard;
use crate::admin_lifecycle::ports::{AdminLifecyclePorts, StartProofPort};
use crate::front_door::admission::cookie::SessionCookieVerifier;
use crate::lifecycle::start_proof::RustStartProof;
use crate::lifecycle::stop::control::StopControl;
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::startup::StartForm;

/// The directories the ports read.
pub(super) struct Dirs<'a> {
    pub home: &'a Path,
    /// The installed native binaries.
    pub bin: PathBuf,
}

/// The ports of a Rust-mode daemon, over the loopback `worker`. Python mode has none, because
/// its rows are Python's. A home with no readable machine id has none either, so the claim
/// answers the typed 503.
pub(super) fn build(
    form: StartForm,
    mode: RunnerMode,
    stop: StopControl,
    ops: WorkerOps,
    worker: SocketAddr,
    Dirs { home, bin }: Dirs<'_>,
    pool: &Arc<Pool>,
) -> Option<AdminLifecyclePorts> {
    if mode != RunnerMode::Rust {
        return None;
    }
    let machine_id = match read_machine_id_from_home(home) {
        Ok(machine_id) => machine_id,
        Err(error) => {
            tracing::warn!(
                target: "gobby.lifecycle",
                "gdaemon serve: the admin lifecycle rows are unavailable: {error}"
            );
            return None;
        }
    };
    let cookies = SessionCookieVerifier::new(Arc::clone(pool));
    let start_proof: Arc<dyn StartProofPort> = match form {
        StartForm::Worker => Arc::new(WorkerStartProof::new(ops.clone())),
        StartForm::NoWorker => Arc::new(RustStartProof::without_config(home, bin)),
    };
    Some(AdminLifecyclePorts {
        cookie: Arc::new(SessionCookies::new(Some(Arc::new(cookies)))),
        managed: Arc::new(WorkerManagedActivation::new(ops.clone())),
        protected_runs: Arc::new(WorkerProtectedRuns::new(worker, home.to_owned())),
        start_proof,
        notices: Arc::new(WorkerNotices::new(ops)),
        blockers: Arc::new(PgBlockerCounts::new(Arc::clone(pool))),
        handoff: Arc::new(PgHandoffGuard::new(Arc::clone(pool))),
        stop,
        restart_gate: RestartGate::default(),
        machine_id,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gobby_core::postgres_pool::PoolSettings;
    use tokio::sync::watch;

    use super::*;
    use crate::admin_lifecycle::ports::PortUnavailable;

    const MACHINE: &str = "41000000-0000-4000-8000-00000000000a";

    fn built(mode: RunnerMode, home: &Path) -> Option<AdminLifecyclePorts> {
        built_as(StartForm::Worker, mode, home)
    }

    fn built_as(form: StartForm, mode: RunnerMode, home: &Path) -> Option<AdminLifecyclePorts> {
        let pool = Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-admin-ports-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("lazy pool");
        build(
            form,
            mode,
            StopControl::new().0,
            WorkerOps::new(watch::channel(None).1),
            ([127, 0, 0, 1], 1).into(),
            Dirs {
                home,
                bin: home.join("bin"),
            },
            &Arc::new(pool),
        )
    }

    #[tokio::test]
    async fn only_rust_mode_with_a_machine_id_installs_the_admin_ports() {
        let home = tempfile::tempdir().expect("a home");
        let without_machine = built(RunnerMode::Rust, home.path());
        std::fs::write(home.path().join("machine_id"), MACHINE).expect("write the machine id");
        let machine = built(RunnerMode::Rust, home.path()).map(|ports| ports.machine_id);
        assert_eq!(machine.as_deref(), Some(MACHINE));
        assert!(built(RunnerMode::Python, home.path()).is_none());
        assert!(without_machine.is_none());
    }

    /// The worker form asks the worker, which is not serving here. The no-worker form runs the
    /// Rust proof, which refuses at its first configuration read. The mixed set refuses first,
    /// so the proof reads the bin directory it was given.
    #[tokio::test]
    async fn no_worker_form_binds_rust_proof_failing_closed_without_config() {
        let home = tempfile::tempdir().expect("a home");
        std::fs::write(home.path().join("machine_id"), MACHINE).expect("write the machine id");
        let proof = |form| {
            built_as(form, RunnerMode::Rust, home.path())
                .expect("admin ports")
                .start_proof
        };
        let no_config = "agent_build.build_root is invalid: \
                         start proof is unavailable: no config service";

        assert_eq!(
            proof(StartForm::Worker).refusal().await,
            Err(PortUnavailable)
        );
        assert_eq!(
            proof(StartForm::NoWorker).refusal().await,
            Ok(Some(no_config.to_owned()))
        );

        std::fs::create_dir(home.path().join("bin")).expect("create the bin directory");
        std::fs::write(home.path().join("bin/ghook"), "").expect("install a member");
        let refusal = proof(StartForm::NoWorker).refusal().await;
        assert!(
            matches!(&refusal, Ok(Some(text)) if text.starts_with("mixed installed binary set: ")),
            "{refusal:?}"
        );
    }
}

//! The admin lifecycle ports the serve path installs.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

#[cfg(unix)]
use crate::admin_lifecycle::bindings::WorkerProtectedRuns;
use crate::admin_lifecycle::bindings::{
    WorkerManagedActivation, WorkerStartProof, mailbox_notices,
};
use crate::admin_lifecycle::blockers::PgBlockerCounts;
use crate::admin_lifecycle::handlers::RestartGate;
use crate::admin_lifecycle::handoff_guard::PgHandoffGuard;
use crate::admin_lifecycle::native_activation::{
    NativeManagedActivation, SignedProof, WorkerActivationCapability,
};
use crate::admin_lifecycle::ports::{AdminLifecyclePorts, StartProofPort};
use crate::front_door::admission::agent::HubAgentAuthority;
#[cfg(unix)]
use crate::lifecycle::backend::BackNotices;
use crate::lifecycle::backend::BackendSupervisor;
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

/// Builds the ports over `supervisor`'s stop control and worker ops and, when there are ports,
/// binds the supervisor's no-worker HOLD to their notices, so a restart with no worker sends
/// HOLD through the same binding the claim reads.
pub(super) fn wire(
    supervisor: BackendSupervisor,
    form: StartForm,
    mode: RunnerMode,
    worker: SocketAddr,
    dirs: Dirs<'_>,
    pool: &Arc<Pool>,
) -> (BackendSupervisor, Option<AdminLifecyclePorts>) {
    let ports = build(
        form,
        mode,
        supervisor.stop_control(),
        supervisor.worker_ops(),
        worker,
        dirs,
        pool,
    );
    match ports {
        Some((ports, _machine_id)) => {
            let supervisor = supervisor.with_notices(Arc::clone(&ports.notices));
            #[cfg(unix)]
            let supervisor = supervisor.with_back_notices(BackNotices::Mailbox {
                pool: Arc::clone(pool),
                machine_id: _machine_id,
            });
            (supervisor, Some(ports))
        }
        #[cfg(unix)]
        None if mode == RunnerMode::Rust => {
            (supervisor.with_back_notices(BackNotices::Unavailable), None)
        }
        None => (supervisor, None),
    }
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
) -> Option<(AdminLifecyclePorts, Uuid)> {
    #[cfg(windows)]
    let _ = worker;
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
    let mailbox_machine = match machine_id.parse::<Uuid>() {
        Ok(machine_id) => machine_id,
        Err(error) => {
            tracing::warn!(target: "gobby.lifecycle", %error, "gdaemon serve: admin lifecycle notices require a UUID machine ID");
            return None;
        }
    };
    let start_proof: Arc<dyn StartProofPort> = match form {
        StartForm::Worker => {
            Arc::new(WorkerStartProof::new(ops.clone()).with_pool(Arc::clone(pool)))
        }
        StartForm::NoWorker => Arc::new(RustStartProof::without_config(home, bin)),
    };
    let ports = AdminLifecyclePorts {
        // Dormant until the runtime-signed family owns the signed-request store: every
        // request takes the worker's decision until then (rulings 5c164d9d, 105a24b3).
        managed: Arc::new(NativeManagedActivation::new(
            WorkerManagedActivation::new(ops.clone()),
            Some(Arc::new(WorkerActivationCapability::new(
                WorkerManagedActivation::new(ops.clone()),
            ))),
            SignedProof::runtime(
                home.to_owned(),
                Some(Arc::new(HubAgentAuthority::new(Arc::clone(pool)))),
            ),
        )),
        #[cfg(unix)]
        protected_runs: Arc::new(WorkerProtectedRuns::new(worker, home.to_owned())),
        #[cfg(windows)]
        protected_runs: Arc::new(UnavailableProtectedRuns),
        start_proof,
        notices: Arc::new(mailbox_notices(Arc::clone(pool), mailbox_machine, ops)),
        blockers: Arc::new(PgBlockerCounts::new(Arc::clone(pool))),
        handoff: Arc::new(PgHandoffGuard::new(Arc::clone(pool))),
        stop,
        restart_gate: RestartGate::default(),
        machine_id,
    };
    Some((ports, mailbox_machine))
}

#[cfg(windows)]
struct UnavailableProtectedRuns;

#[cfg(windows)]
impl crate::admin_lifecycle::ports::ProtectedRunsPort for UnavailableProtectedRuns {
    fn protected_runs(
        &self,
        _caller: &crate::admin_lifecycle::admission::Caller,
    ) -> futures_util::future::BoxFuture<
        '_,
        Result<Vec<serde_json::Value>, crate::admin_lifecycle::ports::PortUnavailable>,
    > {
        Box::pin(async { Err(crate::admin_lifecycle::ports::PortUnavailable) })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::time::Duration;

    use gobby_core::postgres_pool::PoolSettings;
    use tokio::sync::watch;

    use super::*;
    use crate::admin_lifecycle::ports::PortUnavailable;
    use crate::lifecycle::backend::BackendConfig;
    use crate::lifecycle::pid_file::{Role, claim_pid_file};

    const MACHINE: &str = "41000000-0000-4000-8000-00000000000a";

    pub(in crate::serve) fn built(mode: RunnerMode, home: &Path) -> Option<AdminLifecyclePorts> {
        built_as(StartForm::Worker, mode, home)
    }

    fn lazy_pool() -> Arc<Pool> {
        let pool = Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-admin-ports-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("lazy pool");
        Arc::new(pool)
    }

    fn built_as(form: StartForm, mode: RunnerMode, home: &Path) -> Option<AdminLifecyclePorts> {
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
            &lazy_pool(),
        )
        .map(|(ports, _)| ports)
    }

    /// Serve's wiring of a `mode` supervisor in a home with a machine id.
    fn wired(mode: RunnerMode, home: &Path) -> (BackendSupervisor, Option<AdminLifecyclePorts>) {
        std::fs::write(home.join("machine_id"), MACHINE).expect("write the machine id");
        let claim = claim_pid_file(&home.join("gobby.pid"), Role::Daemon)
            .expect("the pid file is writable")
            .expect("a fresh pid file is claimable");
        let config = BackendConfig::from_command_json(home, None).expect("the default config");
        let supervisor = BackendSupervisor::with_runner(None, claim, config, mode);
        wire(
            supervisor,
            StartForm::Worker,
            mode,
            ([127, 0, 0, 1], 1).into(),
            Dirs {
                home,
                bin: home.join("bin"),
            },
            &lazy_pool(),
        )
    }

    /// The served supervisor's restart with no worker sends HOLD through the very notices the
    /// claim reads; a daemon without ports leaves the supervisor without notices.
    #[tokio::test]
    async fn wire_binds_the_supervisors_hold_to_the_ports_notices() {
        let home = tempfile::tempdir().expect("a home");
        let (supervisor, ports) = wired(RunnerMode::Rust, home.path());
        let ports = ports.expect("a Rust-mode daemon with a machine id has admin ports");
        assert!(
            supervisor
                .notices()
                .is_some_and(|notices| Arc::ptr_eq(notices, &ports.notices)),
            "the supervisor's HOLD goes through the ports' own notices"
        );

        let home = tempfile::tempdir().expect("a home");
        let (supervisor, ports) = wired(RunnerMode::Python, home.path());
        assert!(ports.is_none(), "Python mode has no admin ports");
        assert!(supervisor.notices().is_none(), "and so no notices to bind");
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

//! The admin lifecycle ports the serve path installs.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use gobby_core::postgres_pool::Pool;

use crate::admin_lifecycle::ports::AdminLifecyclePorts;
use crate::lifecycle::stop::control::StopControl;
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::lifecycle::worker_ops::WorkerOps;

/// The ports of a Rust-mode daemon, over the loopback `worker`. Python mode has none, because
/// its rows are Python's. A home with no readable machine id has none either, so the claim
/// answers the typed 503.
pub(super) fn build(
    _mode: RunnerMode,
    _stop: StopControl,
    _ops: WorkerOps,
    _worker: SocketAddr,
    _home: &Path,
    _pool: &Arc<Pool>,
) -> Option<AdminLifecyclePorts> {
    None
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gobby_core::postgres_pool::PoolSettings;
    use tokio::sync::watch;

    use super::*;

    const MACHINE: &str = "41000000-0000-4000-8000-00000000000a";

    fn built(mode: RunnerMode, home: &Path) -> Option<AdminLifecyclePorts> {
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
            mode,
            StopControl::new().0,
            WorkerOps::new(watch::channel(None).1),
            ([127, 0, 0, 1], 1).into(),
            home,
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
}

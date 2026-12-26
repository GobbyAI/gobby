use super::fake_hub;
use anyhow::{Context, Result};
use gobby_core::bootstrap::parse_hub_database_bootstrap;
use gobby_daemon::{lifecycle::pid_file::PidFileClaim, state::NodeServices};
use std::sync::Arc;
use tempfile::TempDir;

pub const NODE_KEY: &str = "node-receipt-test-key";

pub struct NodeHome {
    pub home: TempDir,
    pub node: Arc<NodeServices>,
    _claim: PidFileClaim,
}

impl NodeHome {
    pub fn new(hub: &fake_hub::FakeHub) -> Result<Self> {
        Self::with_bootstrap(hub, "", None, NODE_KEY)
    }

    pub fn with_projects(hub: &fake_hub::FakeHub, machine: uuid::Uuid) -> Result<Self> {
        Self::with_projects_key(hub, machine, NODE_KEY)
    }

    pub fn with_projects_key(
        hub: &fake_hub::FakeHub,
        machine: uuid::Uuid,
        key: &str,
    ) -> Result<Self> {
        Self::with_bootstrap(
            hub,
            "front_door:\n  routes:\n    projects: native\n",
            Some(machine),
            key,
        )
    }

    fn with_bootstrap(
        hub: &fake_hub::FakeHub,
        extra: &str,
        machine: Option<uuid::Uuid>,
        key: &str,
    ) -> Result<Self> {
        let home = tempfile::tempdir()?;
        if let Some(machine) = machine {
            std::fs::write(home.path().join("machine_id"), machine.to_string())?;
        }
        let path = home.path().join("bootstrap.yaml");
        let contents = format!(
            "datastore_mode: remote\nhub_daemon_url: {}\napi_key: {key}\n{extra}",
            hub.origin
        );
        std::fs::write(&path, &contents)?;
        Self::open(home)
    }

    pub fn restart(self) -> Result<Self> {
        let Self { home, node, _claim } = self;
        drop(node);
        drop(_claim);
        Self::open(home)
    }

    fn open(home: TempDir) -> Result<Self> {
        let path = home.path().join("bootstrap.yaml");
        let contents = std::fs::read_to_string(&path)?;
        let bootstrap = parse_hub_database_bootstrap(&contents)?.context("node bootstrap")?;
        let (node, claim) =
            NodeServices::prepare(&bootstrap, &path, home.path())?.context("PID claim")?;
        Ok(Self {
            home,
            node,
            _claim: claim,
        })
    }
}

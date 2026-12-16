use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::model::{Error, Pane, Tab, Workspace};

#[derive(Debug)]
pub(super) struct Snapshot {
    pub(super) workspace: Workspace,
    pub(super) tabs: Vec<Tab>,
    pub(super) panes: Vec<Pane>,
}

pub(super) async fn read(
    _pool: &Pool,
    _local_machine: Uuid,
    _workspace_id: Uuid,
) -> Result<Snapshot, Error> {
    Err(Error::InvalidOp(
        "Workspace snapshot projection unavailable".into(),
    ))
}

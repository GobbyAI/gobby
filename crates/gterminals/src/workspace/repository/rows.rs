use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::{Error, Pane, Tab, Workspace};

pub(crate) async fn ensure_project_default(
    _pool: &Pool,
    _machine: Uuid,
    _project: Uuid,
) -> Result<(Workspace, bool), Error> {
    Err(unavailable())
}

pub(crate) async fn rename_workspace(
    _pool: &Pool,
    _workspace: Uuid,
    _name: &str,
) -> Result<Workspace, Error> {
    Err(unavailable())
}

pub(crate) async fn rename_tab(
    _pool: &Pool,
    _tab: Uuid,
    _title: Option<&str>,
) -> Result<Tab, Error> {
    Err(unavailable())
}

pub(crate) async fn rename_pane(
    _pool: &Pool,
    _pane: Uuid,
    _label: Option<&str>,
) -> Result<Pane, Error> {
    Err(unavailable())
}

pub(crate) async fn resize_pane(_pool: &Pool, _pane: Uuid, _ratio: f64) -> Result<Tab, Error> {
    Err(unavailable())
}

fn unavailable() -> Error {
    Error::InvalidOp("workspace row operation is not implemented".into())
}

//! The hub's reader of `project_checkouts`: which checkout roots a machine registered.
//!
//! Hook project resolution maps a node event's cwd through these rows and never asks
//! the node. Ports Python's `LocalProjectCheckoutManager.list_for_machine`.

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

/// One registered checkout root and the project it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckoutRow {
    pub project_id: String,
    pub root_path: String,
}

/// Every checkout `machine` registered, ordered by `root_path`.
pub async fn checkouts_for_machine(pool: &Pool, machine: Uuid) -> anyhow::Result<Vec<CheckoutRow>> {
    let _ = (pool, machine);
    anyhow::bail!("project_checkouts reader not ported")
}

//! Query and result types shared by terminal inventory routes.

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::repository::{Backend, State, Terminal};

/// A machine-scoped page. `projects: None` selects all projects on that machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryQuery {
    pub machine: Uuid,
    pub projects: Option<Vec<Uuid>>,
    pub states: Vec<State>,
    pub backend: Option<Backend>,
    pub before: Option<(DateTime<Utc>, Uuid)>,
    pub limit: usize,
}

#[derive(Debug)]
pub struct InventoryPage {
    pub rows: Vec<Terminal>,
    pub has_more: bool,
}

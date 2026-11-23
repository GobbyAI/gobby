//! The Projects family's method, path and principal inventory.

/// Who may call a route through the front door.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Principal {
    /// Operator reads (GET).
    OperatorRead,
    /// Operator writes (POST, PUT, PATCH, DELETE).
    OperatorWrite,
}

/// One HTTP route in the family's inventory, spelled as the parity ledger spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteRow {
    /// The HTTP method.
    pub method: &'static str,
    /// The path in ledger spelling, for example `/api/projects/{project_id}`.
    pub path: &'static str,
    /// The principal class the route admits.
    pub principal: Principal,
}

/// Every route the family owns.
pub static ROUTES: &[RouteRow] = &[];

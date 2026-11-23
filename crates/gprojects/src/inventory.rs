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

const fn read(path: &'static str) -> RouteRow {
    RouteRow {
        method: "GET",
        path,
        principal: Principal::OperatorRead,
    }
}

const fn write(method: &'static str, path: &'static str) -> RouteRow {
    RouteRow {
        method,
        path,
        principal: Principal::OperatorWrite,
    }
}

/// Every route the family owns: one row per parity-ledger `HTTP` key under the family's
/// prefixes. No row is in the agent capability matrix, so agent tokens are refused on
/// all of them; browser sessions reach only the reads.
pub static ROUTES: &[RouteRow] = &[
    read("/api/projects"),
    read("/api/projects/{project_id}"),
    read("/api/projects/{project_id}/checkouts"),
    write("PATCH", "/api/projects/{project_id}"),
    write("PUT", "/api/projects/{project_id}"),
    write("DELETE", "/api/projects/{project_id}"),
    write("POST", "/api/projects/init"),
    write("POST", "/api/projects/{project_id}/checkouts"),
    write(
        "POST",
        "/api/projects/{project_id}/checkouts/{machine_id}/rebind",
    ),
    write("POST", "/api/projects/{project_id}/purge"),
    read("/api/files/git-diff"),
    read("/api/files/git-status"),
    read("/api/files/image"),
    read("/api/files/projects"),
    read("/api/files/read"),
    read("/api/files/tree"),
    read("/api/files/user-md"),
    write("POST", "/api/files/write"),
    write("PUT", "/api/files/user-md"),
    read("/api/chat/attachments/limits"),
    read("/api/chat/attachments/{attachment_id}/content"),
    write("POST", "/api/chat/attachments"),
    write("DELETE", "/api/chat/attachments/{attachment_id}"),
];

//! The Projects family's method and path inventory.

/// One HTTP route in the family's inventory, spelled as the parity ledger spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteRow {
    /// The HTTP method.
    pub method: &'static str,
    /// The path in ledger spelling, for example `/api/projects/{project_id}`.
    pub path: &'static str,
}

const fn read(path: &'static str) -> RouteRow {
    RouteRow {
        method: "GET",
        path,
    }
}

const fn write(method: &'static str, path: &'static str) -> RouteRow {
    RouteRow { method, path }
}

/// Every route the family owns: one row per parity-ledger `HTTP` key under the family's
/// prefixes.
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
    read("/api/hub/user"),
    write("PUT", "/api/hub/user"),
    read("/api/hub/chat/attachments/limits"),
    read("/api/hub/chat/attachments/{attachment_id}/content"),
    write("POST", "/api/hub/chat/attachments"),
    write("DELETE", "/api/hub/chat/attachments/{attachment_id}"),
];

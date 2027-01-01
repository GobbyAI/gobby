//! Dormant checkout sync tools and routes.
//!
//! Git runs only in the row's own checkout, and only when this machine holds the row; a row
//! on another machine is refused before any Git. Every Git timeout is the value Python's
//! `sync_from_main` and `CloneGitManager.sync_clone` use.

use crate::{checkout_gate::Principal, deletion::Kind};
use axum::http::StatusCode;
use gobby_core::{
    admission::Caller,
    domain_error::{DomainError, DomainErrorClass},
    family::FamilyContext,
    git_child::{GitChildError, GitExit, GitOutput, run_git},
    machine::read_machine_id_from_home,
    postgres_pool::{FenceCapture, Pool, TransactionError},
    session_ref::python_uuid,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;
use uuid::Uuid;

const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const SYNC_TIMEOUT: Duration = Duration::from_secs(120);
const CONFLICTS_TIMEOUT: Duration = Duration::from_secs(10);
const ABORT_TIMEOUT: Duration = Duration::from_secs(30);
/// Python's `check-ref-format` timeout.
const REF_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const CLONE_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) fn failure(error: impl Into<String>) -> Value {
    json!({"success": false, "error": error.into()})
}

pub(crate) fn route_refusal(code: &str) -> Value {
    json!({"success": false, "error": code, "error_code": code, "stage": "none"})
}

fn machine_mismatch(kind: Kind, id: Uuid, owner: Uuid, local: Uuid) -> Value {
    let label = match kind {
        Kind::Worktree => "Worktree",
        Kind::Clone => "Clone",
    };
    json!({
        "success": false,
        "error": format!("{label} {id} belongs to machine {owner}, not current machine {local}"),
        "error_code": "machine_ownership_mismatch",
        "resource_kind": kind.name(),
        "resource_id": id,
        "owner_machine_id": owner,
        "current_machine_id": local,
    })
}

fn removal_in_progress(id: Uuid) -> Value {
    json!({"success": false, "id": id, "error_code": "worktree_removal_in_progress"})
}

/// The row a sync runs on, already proven to sit on this machine.
pub(crate) struct Checkout {
    pub(crate) id: Uuid,
    pub(crate) path: String,
    pub(crate) branch: Option<String>,
    pub(crate) base: String,
    deleting: bool,
    pub(crate) version: String,
}

/// The caller's user, or `None` for break-glass; `Err` when the caller has no user.
fn caller_owner(principal: &Principal, project: Uuid) -> Result<(Option<Uuid>, bool), ()> {
    let caller = match principal {
        Principal::Route(caller) => caller,
        Principal::Owner(user) => return Ok((Some(*user), false)),
        Principal::Unbound => return Ok((None, false)),
    };
    match caller {
        Caller::BreakGlass => Ok((None, false)),
        Caller::ApiKey { user_id, .. } | Caller::Browser { user_id } => user_id
            .parse()
            .map(|owner| (Some(owner), false))
            .map_err(|_| ()),
        Caller::BrowserConfined(scope) if scope.project_id.parse() == Ok(project) => scope
            .user_id
            .parse()
            .map(|owner| (Some(owner), true))
            .map_err(|_| ()),
        _ => Err(()),
    }
}

pub(crate) fn local_machine(context: &FamilyContext) -> Option<Uuid> {
    read_machine_id_from_home(context.home())
        .ok()
        .and_then(|id| id.parse().ok())
}

pub(crate) fn storage(context: &FamilyContext) -> Result<Arc<Pool>, DomainError> {
    context.serve_pool().ok_or_else(|| {
        DomainError::new(
            DomainErrorClass::Unavailable,
            "Checkout storage not available",
        )
    })
}

/// The MCP ownership gate and reference lookup: the same order and refusals as the checkout
/// attribution tools.
pub(crate) async fn locate(
    pool: &Pool,
    kind: Kind,
    project: Uuid,
    caller: &Principal,
    local: Uuid,
    reference: &str,
) -> Result<Result<Checkout, Value>, DomainError> {
    let row = locate_row(pool, kind, project, caller, local, reference, false).await?;
    Ok(row.and_then(|row| checkout(kind, &row, local)))
}

pub(crate) async fn locate_row(
    pool: &Pool,
    kind: Kind,
    project: Uuid,
    caller: &Principal,
    local: Uuid,
    reference: &str,
    allow_remote: bool,
) -> Result<Result<tokio_postgres::Row, Value>, DomainError> {
    let Ok((owner, confined)) = caller_owner(caller, project) else {
        return Ok(Err(route_refusal("machine_not_owned")));
    };
    let conn = pool.get().await.map_err(DomainError::internal)?;
    let local_refusal = match conn
        .query_opt("SELECT owner_user_id FROM machines WHERE id=$1", &[&local])
        .await
        .map_err(DomainError::internal)?
    {
        None => Some(route_refusal("machine_not_found")),
        Some(row) if owner.is_some() && row.get::<_, Option<Uuid>>(0) != owner => {
            Some(route_refusal("machine_not_owned"))
        }
        Some(_) => None,
    };
    if !allow_remote && let Some(refusal) = local_refusal {
        return Ok(Err(refusal));
    }
    let reference = match kind {
        Kind::Worktree => reference.trim(),
        Kind::Clone => reference,
    };
    let exact = python_uuid(reference).and_then(|id| id.parse::<Uuid>().ok());
    let prefix = (matches!(kind, Kind::Worktree)
        && exact.is_none()
        && !reference.is_empty()
        && reference
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-'))
    .then_some(reference);
    let missing = || match kind {
        Kind::Worktree => failure(format!(
            "Worktree '{}' not found",
            exact.map_or_else(|| reference.to_owned(), |id| id.to_string())
        )),
        Kind::Clone => failure(format!("Clone not found: {reference}")),
    };
    if exact.is_none() && prefix.is_none() {
        return Ok(Err(local_refusal.unwrap_or_else(missing)));
    }
    let (table, path_column) = table(kind);
    let scope = confined.then_some(project);
    let rows = conn
        .query(
            &format!(
                "SELECT w.id, w.machine_id, w.branch_name, w.{path_column} AS checkout_path,
                      w.base_branch, m.owner_user_id, w.status, w.xmin::text AS checkout_version,
                      w.project_id
                      FROM {table} w JOIN machines m ON m.id=w.machine_id
                      WHERE ($3::uuid IS NULL OR w.project_id=$3)
                      AND (w.id=$1 OR starts_with(w.id::text,$2)) ORDER BY w.id LIMIT 2"
            ),
            &[&exact, &prefix, &scope],
        )
        .await
        .map_err(DomainError::internal)?;
    // A unique remote merge is authorized by the owner of that row's machine. The hub
    // ownership gate still applies to local calls and to references with no unique owner.
    if let Some(refusal) = local_refusal
        && (rows.len() != 1 || rows[0].get::<_, Uuid>("machine_id") == local)
    {
        return Ok(Err(refusal));
    }
    let mut rows = rows.into_iter();
    let Some(row) = rows.next() else {
        return Ok(Err(missing()));
    };
    if let Some(second) = rows.next() {
        if row.get::<_, Uuid>(1) != local || second.get::<_, Uuid>(1) != local {
            return Ok(Err(json!({
                "success": false,
                "error": "Ambiguous workspace reference; pass the full workspace UUID to disambiguate.",
                "error_code": "ambiguous_reference",
                "stage": "none",
            })));
        }
        let first: Uuid = row.get(0);
        let second: Uuid = second.get(0);
        return Ok(Err(failure(format!(
            "Ambiguous worktree reference '{reference}' matches: {first}, {second}. Pass the full worktree UUID to disambiguate."
        ))));
    }
    if owner.is_some() && row.get::<_, Option<Uuid>>(5) != owner {
        return Ok(Err(route_refusal("machine_not_owned")));
    }
    Ok(Ok(row))
}

fn table(kind: Kind) -> (&'static str, &'static str) {
    match kind {
        Kind::Worktree => ("worktrees", "worktree_path"),
        Kind::Clone => ("clones", "clone_path"),
    }
}

/// The located row, or the machine-ownership refusal when another machine holds it.
pub(crate) fn checkout(
    kind: Kind,
    row: &tokio_postgres::Row,
    local: Uuid,
) -> Result<Checkout, Value> {
    let id: Uuid = row.get(0);
    let machine: Uuid = row.get(1);
    if machine != local {
        return Err(machine_mismatch(kind, id, machine, local));
    }
    Ok(Checkout {
        id,
        path: row.get(3),
        branch: row.get(2),
        base: row
            .get::<_, Option<String>>(4)
            .unwrap_or_else(|| "main".into()),
        deleting: row.get::<_, Option<String>>(6).as_deref() == Some("deleting"),
        version: row.get("checkout_version"),
    })
}

pub(crate) async fn mcp(
    context: &FamilyContext,
    project: Uuid,
    caller: &Principal,
    server: &str,
    tool: &str,
    arguments: &Value,
) -> Option<Result<Value, DomainError>> {
    let kind = match (server, tool) {
        ("gobby-worktrees", "sync_worktree") => Kind::Worktree,
        ("gobby-clones", "sync_clone") => Kind::Clone,
        _ => return None,
    };
    Some(sync_tool(context, kind, project, caller, arguments).await)
}

/// An optional string argument: absent or null takes the default.
pub(crate) fn text_argument<'a>(
    arguments: &'a Value,
    key: &str,
    default: Option<&'a str>,
) -> Result<Option<&'a str>, Value> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(failure(format!("{key} must be a string"))),
    }
}

async fn sync_tool(
    context: &FamilyContext,
    kind: Kind,
    project: Uuid,
    caller: &Principal,
    arguments: &Value,
) -> Result<Value, DomainError> {
    let id_key = match kind {
        Kind::Worktree => "worktree_id",
        Kind::Clone => "clone_id",
    };
    let Some(reference) = arguments[id_key].as_str() else {
        return Ok(failure(format!("{id_key} must be a string")));
    };
    let pool = storage(context)?;
    let Some(local) = local_machine(context) else {
        return Ok(route_refusal("machine_not_found"));
    };
    let checkout = match locate(&pool, kind, project, caller, local, reference).await? {
        Ok(checkout) => checkout,
        Err(refusal) => return Ok(refusal),
    };
    match kind {
        Kind::Worktree => worktree_tool(&pool, local, checkout, arguments).await,
        Kind::Clone => {
            let direction = match text_argument(arguments, "direction", Some("pull")) {
                Ok(direction) => direction.unwrap_or("pull"),
                Err(refusal) => return Ok(refusal),
            };
            let Some(direction) = Direction::parse(direction) else {
                return Ok(failure(format!(
                    "Invalid direction '{direction}'. Must be 'pull', 'push' or 'both'."
                )));
            };
            Ok(
                match clone_sync(context.home(), Arc::clone(&pool), checkout, direction).await? {
                    Ok(message) => json!({"message": message}),
                    Err(refusal) => refusal,
                },
            )
        }
    }
}

async fn worktree_tool(
    pool: &Pool,
    local: Uuid,
    checkout: Checkout,
    arguments: &Value,
) -> Result<Value, DomainError> {
    let id = checkout.id;
    if checkout.branch.is_none() {
        return Ok(failure(format!(
            "Detached worktree '{id}' cannot be synced"
        )));
    }
    let strategy = match text_argument(arguments, "strategy", Some("merge")) {
        Ok(strategy) => strategy.unwrap_or("merge"),
        Err(refusal) => return Ok(refusal),
    };
    let Some(strategy) = Strategy::parse(strategy) else {
        return Ok(failure(format!(
            "Invalid strategy '{strategy}'. Must be 'rebase' or 'merge'."
        )));
    };
    let source = match text_argument(arguments, "source_branch", None) {
        Ok(source) => source.map(str::to_owned),
        Err(refusal) => return Ok(refusal),
    };
    if checkout.deleting {
        return Ok(removal_in_progress(id));
    }
    let source = source.unwrap_or(checkout.base);
    let result = run_blocking({
        let path = PathBuf::from(&checkout.path);
        let source = source.clone();
        move || sync_from_main(&path, &source, strategy)
    })
    .await?;
    if !result.success {
        return Ok(failure(
            result.error.unwrap_or_else(|| "Sync failed".into()),
        ));
    }
    let changed = pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        tx.execute(
            "UPDATE worktrees SET last_activity_at=now(), updated_at=now() \
             WHERE id=$1 AND machine_id=$2 AND status IS DISTINCT FROM 'deleting' AND xmin::text=$3",
            &[&id, &local, &checkout.version],
        )
        .await
    }).await.map_err(DomainError::internal)?;
    if changed == 0 {
        return Ok(failure("Worktree changed during sync"));
    }
    Ok(json!({
        "message": result.message,
        "output": result.output,
        "strategy": strategy.name(),
        "source_branch": source,
    }))
}

/// The clones a sync holds in this daemon, keyed by the daemon's home and the clone. One
/// daemon owns a machine's clone rows, so holding the clone here makes its sync exclusive.
static SYNCING: LazyLock<Mutex<HashSet<(PathBuf, Uuid)>>> = LazyLock::new(Default::default);

/// One sync's hold on a clone, released when the guard drops: at the sync's end, on a panic
/// or when its task is cancelled.
struct SyncGuard((PathBuf, Uuid));

impl SyncGuard {
    fn take(home: &Path, id: Uuid) -> Option<Self> {
        let key = (home.to_path_buf(), id);
        // The set's lock ends with this statement, and a guard exists only for an insert
        // that took the clone: a refused take builds no guard whose drop would free it.
        let taken = held_clones().insert(key.clone());
        taken.then(|| Self(key))
    }
}

impl Drop for SyncGuard {
    fn drop(&mut self) {
        held_clones().remove(&self.0);
    }
}

fn held_clones() -> std::sync::MutexGuard<'static, HashSet<(PathBuf, Uuid)>> {
    SYNCING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Mark the clone syncing, pull and push as asked, then record the sync or restore the
/// status. `Ok` carries the success message, `Err` the failure result. The work runs as its
/// own task, so a dropped request neither stops Git nor releases the clone before Git ends.
async fn clone_sync(
    home: &Path,
    pool: Arc<Pool>,
    checkout: Checkout,
    direction: Direction,
) -> Result<Result<String, Value>, DomainError> {
    tokio::spawn(FenceCapture::carry(clone_sync_owned(
        home.to_path_buf(),
        pool,
        checkout,
        direction,
    )))
    .await
    .map_err(DomainError::internal)?
}

async fn clone_sync_owned(
    home: PathBuf,
    pool: Arc<Pool>,
    checkout: Checkout,
    direction: Direction,
) -> Result<Result<String, Value>, DomainError> {
    let id = checkout.id;
    if checkout.branch.is_none() {
        return Ok(Err(failure(format!(
            "Detached clone '{id}' cannot be synced"
        ))));
    }
    // Every database step takes its own short connection, and none is held across Git.
    let Some(_guard) = SyncGuard::take(&home, id) else {
        return Ok(Err(
            clone_unavailable(&pool, id, "clone_sync_in_progress").await?
        ));
    };
    // With the clone held here, a `syncing` mark already on the row is stale and is taken
    // over.
    let marked = pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        tx.query_opt(
            "UPDATE clones SET status='syncing', updated_at=now() \
             WHERE id=$1 AND status IS DISTINCT FROM 'deleting' AND xmin::text=$2 RETURNING xmin::text",
            &[&id, &checkout.version],
        )
        .await
    }).await.map_err(DomainError::internal)?;
    let Some(marked) = marked else {
        return Ok(Err(
            clone_unavailable(&pool, id, "clone_sync_unsettled").await?
        ));
    };
    let reservation: String = marked.get(0);
    let result = run_blocking({
        let path = PathBuf::from(&checkout.path);
        move || sync_clone(&path, direction)
    })
    .await;
    let succeeded = matches!(&result, Ok(outcome) if outcome.success);
    // Only the exact reservation may settle, even if another writer also set syncing.
    let sql = if succeeded {
        "UPDATE clones SET status='active', last_sync_at=now(), cleanup_after=NULL, updated_at=now() \
         WHERE id=$1 AND status='syncing' AND xmin::text=$2"
    } else {
        RESTORE_CLONE
    };
    let settled = match write_clone(&pool, sql, id, &reservation).await {
        Ok(rows) => rows,
        Err(error) => {
            // Python's `finally`: one more try to hand the clone back while it is still held
            // here. Should that fail too, the next sync takes the stale mark over.
            let _ = write_clone(&pool, RESTORE_CLONE, id, &reservation).await;
            return Err(error);
        }
    };
    if settled == 0 {
        return Ok(Err(json!({
            "success": false,
            "id": id,
            "error_code": "clone_sync_unsettled",
            "error": format!("Clone {id} left 'syncing' during the sync; its result was not recorded"),
        })));
    }
    let result = result?;
    if succeeded {
        return Ok(Ok(format!("Synced clone {id} ({})", direction.name())));
    }
    Ok(Err(failure(format!(
        "Sync failed: {}",
        result.error.unwrap_or(result.message)
    ))))
}

/// Settlement and best-effort restoration each recheck the lease and reservation.
async fn write_clone(
    pool: &Pool,
    sql: &str,
    id: Uuid,
    reservation: &str,
) -> Result<u64, DomainError> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        tx.execute(sql, &[&id, &reservation]).await
    })
    .await
    .map_err(DomainError::internal)
}

const RESTORE_CLONE: &str = "UPDATE clones SET status='active', updated_at=now() \
    WHERE id=$1 AND status='syncing' AND xmin::text=$2";

/// The refusal for a clone no sync may take: `deleting`, gone, or else `held`.
async fn clone_unavailable(pool: &Pool, id: Uuid, held: &str) -> Result<Value, DomainError> {
    let status = pool
        .get()
        .await
        .map_err(DomainError::internal)?
        .query_opt("SELECT status FROM clones WHERE id=$1", &[&id])
        .await
        .map_err(DomainError::internal)?
        .map(|row| row.get::<_, Option<String>>(0));
    Ok(match status {
        None => failure(format!("Clone not found: {id}")),
        Some(Some(status)) if status == "deleting" => removal_in_progress(id),
        Some(_) => json!({"success": false, "id": id, "error_code": held}),
    })
}

pub(crate) async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, DomainError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(DomainError::internal)
}

/// Answer `POST /api/source-control/{worktrees,clones}/{id}/sync`, or `None` for any other
/// path.
pub(crate) async fn http(
    context: Option<&FamilyContext>,
    caller: &Caller,
    path: &str,
    query: Option<&str>,
) -> Option<(StatusCode, Value)> {
    let (kind, id) = if let Some(rest) = path.strip_prefix("/api/source-control/worktrees/") {
        (Kind::Worktree, rest.strip_suffix("/sync")?)
    } else {
        (
            Kind::Clone,
            path.strip_prefix("/api/source-control/clones/")?
                .strip_suffix("/sync")?,
        )
    };
    if id.contains('/') {
        return None;
    }
    let Some(context) = context else {
        return Some((
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail": "Checkout storage not available"}),
        ));
    };
    Some(match http_sync(context, kind, caller, id, query).await {
        Ok(answer) => answer,
        Err(error) => (
            gobby_core::domain_error::http::status(error.class()),
            json!({"detail": error.message()}),
        ),
    })
}

async fn http_sync(
    context: &FamilyContext,
    kind: Kind,
    caller: &Caller,
    id: &str,
    query: Option<&str>,
) -> Result<(StatusCode, Value), DomainError> {
    let not_found = || {
        let label = match kind {
            Kind::Worktree => "Worktree not found",
            Kind::Clone => "Clone not found",
        };
        (StatusCode::NOT_FOUND, json!({"detail": label}))
    };
    let Ok(id) = id.parse::<Uuid>() else {
        return Ok(not_found());
    };
    let pool = storage(context)?;
    let local = local_machine(context).ok_or_else(|| {
        DomainError::new(
            DomainErrorClass::Unavailable,
            "machine identity unavailable",
        )
    })?;
    let (table, path_column) = table(kind);
    let conn = pool.get().await.map_err(DomainError::internal)?;
    let Some(row) = conn
        .query_opt(
            &format!("SELECT w.id, w.machine_id, w.branch_name, w.{path_column}, w.base_branch,
                      m.owner_user_id, w.status, pc.root_path, w.xmin::text AS checkout_version
                      FROM {table} w JOIN machines m ON m.id=w.machine_id
                      LEFT JOIN project_checkouts pc ON pc.project_id=w.project_id AND pc.machine_id=$2
                      WHERE w.id=$1"),
            &[&id, &local],
        )
        .await
        .map_err(DomainError::internal)?
    else {
        return Ok(not_found());
    };
    drop(conn);
    // Python's clone route authorizes the caller against the row's machine; its worktree
    // route has no such check.
    if matches!(kind, Kind::Clone) && !authorized(caller, row.get(5)) {
        return Ok((
            StatusCode::FORBIDDEN,
            json!({"detail": {"error_code": "machine_not_owned", "stage": "none"}}),
        ));
    }
    let checkout = match checkout(kind, &row, local) {
        Ok(checkout) => checkout,
        Err(mismatch) => return Ok((StatusCode::CONFLICT, json!({"detail": mismatch}))),
    };
    if checkout.deleting {
        return Ok((
            StatusCode::CONFLICT,
            json!({"detail": removal_in_progress(id)}),
        ));
    }
    match kind {
        Kind::Worktree => {
            let source = query
                .and_then(|query| {
                    form_urlencoded::parse(query.as_bytes())
                        .find(|(key, _)| key == "source_branch")
                        .map(|(_, value)| value.into_owned())
                })
                .unwrap_or(checkout.base);
            let result = run_blocking({
                let path = PathBuf::from(&checkout.path);
                let source = source.clone();
                move || sync_from_main(&path, &source, Strategy::Rebase)
            })
            .await?;
            let response = json!({
                "success": result.success,
                "message": result.message,
                "id": id,
                "source_branch": source,
            });
            Ok(if result.success {
                (StatusCode::OK, response)
            } else {
                (StatusCode::CONFLICT, json!({"detail": response}))
            })
        }
        Kind::Clone => {
            if row.get::<_, Option<String>>("root_path").is_none() {
                return Ok((
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"detail": "Clone project checkout not available"}),
                ));
            }
            Ok(
                match clone_sync(context.home(), Arc::clone(&pool), checkout, Direction::Pull)
                    .await?
                {
                    Ok(message) => (
                        StatusCode::OK,
                        json!({"success": true, "message": message, "id": id}),
                    ),
                    Err(result) => (StatusCode::CONFLICT, json!({"detail": result})),
                },
            )
        }
    }
}

/// Python's `authorize_machine`: the caller's user owns the row's machine. The caller's
/// project plays no part.
fn authorized(caller: &Caller, owner: Option<Uuid>) -> bool {
    let user = match caller {
        Caller::BreakGlass => return true,
        Caller::ApiKey { user_id, .. } | Caller::Browser { user_id } => user_id,
        Caller::BrowserConfined(scope) => &scope.user_id,
        _ => return false,
    };
    owner.is_some() && user.parse().ok() == owner
}

#[derive(Clone, Copy)]
enum Strategy {
    Rebase,
    Merge,
}

impl Strategy {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "rebase" => Some(Self::Rebase),
            "merge" => Some(Self::Merge),
            _ => None,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Rebase => "rebase",
            Self::Merge => "merge",
        }
    }
}

#[derive(Clone, Copy)]
enum Direction {
    Pull,
    Push,
    Both,
}

impl Direction {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "pull" => Some(Self::Pull),
            "push" => Some(Self::Push),
            "both" => Some(Self::Both),
            _ => None,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Pull => "pull",
            Self::Push => "push",
            Self::Both => "both",
        }
    }
}

/// Python's `GitOperationResult`.
struct GitResult {
    success: bool,
    message: String,
    output: Option<String>,
    error: Option<String>,
}

impl GitResult {
    fn failed(message: String, error: Option<String>) -> Self {
        Self {
            success: false,
            message,
            output: None,
            error,
        }
    }
}

pub(crate) fn git(
    path: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<GitOutput, GitChildError> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    run_git(path, &args, None, timeout)
}

pub(crate) fn succeeded(output: &GitOutput) -> bool {
    output.status == GitExit::Code(0)
}

pub(crate) fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Python's `stderr or stdout`: the first non-empty stream.
fn stderr_or_stdout(output: &GitOutput) -> String {
    if output.stderr.is_empty() {
        text(&output.stdout)
    } else {
        text(&output.stderr)
    }
}

/// Abort the interrupted sync and describe the outcome as Python does. A failed abort is
/// reported only; the checkout is left as Git left it.
fn abort_detail(path: &Path, strategy: Strategy) -> String {
    match git(path, &[strategy.name(), "--abort"], ABORT_TIMEOUT) {
        Ok(output) if succeeded(&output) => "; aborted".into(),
        Ok(output) => {
            let stderr = text(&output.stderr);
            let detail = if stderr.trim().is_empty() {
                text(&output.stdout)
            } else {
                stderr
            };
            format!("; abort failed: {}", detail.trim())
        }
        Err(error) => format!("; abort failed: {error}"),
    }
}

/// The source names a branch: `refs/heads/<source>` passes `git check-ref-format`, as the
/// daemon's checkout effects check a branch, and neither the name nor its fetched part opens
/// with '-' or '+', so caller text never reaches Git as an option or a forced refspec.
fn valid_branch(path: &Path, source: &str) -> bool {
    let fetched = source.strip_prefix("origin/").unwrap_or(source);
    let opens = |name: &str| name.starts_with(['-', '+']);
    !opens(source)
        && !opens(fetched)
        && git(
            path,
            &["check-ref-format", &format!("refs/heads/{source}")],
            REF_CHECK_TIMEOUT,
        )
        .is_ok_and(|output| succeeded(&output))
}

/// Python's `sync_from_main` for a stored checkout path.
fn sync_from_main(path: &Path, source: &str, strategy: Strategy) -> GitResult {
    if !path.exists() {
        return GitResult::failed(
            format!("Worktree path does not exist: {}", path.display()),
            None,
        );
    }
    if !valid_branch(path, source) {
        let error = format!("Invalid source branch '{source}'");
        return GitResult::failed(error.clone(), Some(error));
    }
    match sync_steps(path, source, strategy) {
        Ok(result) => result,
        Err(GitChildError::TimedOut) => GitResult::failed(
            format!("Git command timed out{}", abort_detail(path, strategy)),
            None,
        ),
        Err(error) => GitResult::failed(
            format!("Error syncing worktree: {error}"),
            Some(error.to_string()),
        ),
    }
}

fn sync_steps(path: &Path, source: &str, strategy: Strategy) -> Result<GitResult, GitChildError> {
    if let Some(branch) = source.strip_prefix("origin/") {
        let fetch = git(path, &["fetch", "origin", branch], FETCH_TIMEOUT)?;
        if !succeeded(&fetch) {
            let stderr = text(&fetch.stderr);
            return Ok(GitResult::failed(
                format!("Failed to fetch: {stderr}"),
                Some(stderr),
            ));
        }
    }
    let sync = match strategy {
        Strategy::Rebase => git(path, &["rebase", source], SYNC_TIMEOUT)?,
        Strategy::Merge => git(path, &["merge", source, "--no-edit"], SYNC_TIMEOUT)?,
    };
    if succeeded(&sync) {
        return Ok(GitResult {
            success: true,
            message: format!(
                "Successfully synced with {source} using {}",
                strategy.name()
            ),
            output: Some(text(&sync.stdout)),
            error: None,
        });
    }
    let stdout = text(&sync.stdout);
    let stderr = text(&sync.stderr);
    let conflicted = stdout.contains("CONFLICT") || stderr.contains("CONFLICT");
    let mut files = Vec::new();
    if conflicted {
        let listed = git(
            path,
            &["diff", "--name-only", "--diff-filter=U"],
            CONFLICTS_TIMEOUT,
        )?;
        if succeeded(&listed) {
            files = text(&listed.stdout)
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect();
        }
    }
    let detail = abort_detail(path, strategy);
    if conflicted {
        return Ok(GitResult {
            success: false,
            message: format!("Sync failed due to conflicts{detail}"),
            output: Some(files.join("\n")),
            error: Some(stderr_or_stdout(&sync)),
        });
    }
    Ok(GitResult::failed(
        format!("Failed to {}: {stderr}{detail}", strategy.name()),
        Some(stderr),
    ))
}

/// Python's `CloneGitManager.sync_clone` against `origin`.
fn sync_clone(path: &Path, direction: Direction) -> GitResult {
    if !path.exists() {
        return GitResult::failed(
            format!("Clone path does not exist: {}", path.display()),
            None,
        );
    }
    let steps = || -> Result<GitResult, GitChildError> {
        if matches!(direction, Direction::Pull | Direction::Both) {
            let pull = git(path, &["pull", "--rebase", "origin"], CLONE_TIMEOUT)?;
            if !succeeded(&pull) {
                let detail = stderr_or_stdout(&pull);
                return Ok(GitResult::failed(
                    format!("Pull failed: {detail}"),
                    Some(detail),
                ));
            }
        }
        if matches!(direction, Direction::Push | Direction::Both) {
            let push = git(path, &["push", "origin"], CLONE_TIMEOUT)?;
            if !succeeded(&push) {
                let detail = stderr_or_stdout(&push);
                return Ok(GitResult::failed(
                    format!("Push failed: {detail}"),
                    Some(detail),
                ));
            }
        }
        Ok(GitResult {
            success: true,
            message: format!("Successfully synced ({}) with origin", direction.name()),
            output: None,
            error: None,
        })
    };
    match steps() {
        Ok(result) => result,
        Err(GitChildError::TimedOut) => GitResult::failed("Git sync timed out".into(), None),
        Err(error) => GitResult::failed(
            format!("Error syncing clone: {error}"),
            Some(error.to_string()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refused take leaves the holder's entry: the clone stays held until the holder drops.
    #[test]
    fn a_refused_take_leaves_the_clone_held() {
        let home = Path::new("/sync-guard-refusal-home");
        let id = Uuid::from_u128(0x5afe);
        let holder = SyncGuard::take(home, id).expect("the first sync takes the clone");
        assert!(SyncGuard::take(home, id).is_none());
        assert!(
            SyncGuard::take(home, id).is_none(),
            "the refused take kept the holder's entry"
        );
        drop(holder);
        assert!(SyncGuard::take(home, id).is_some());
    }

    /// A sync that panics while it holds a clone releases the clone as the panic unwinds.
    #[test]
    fn sync_guard_releases_the_clone_on_panic() {
        let home = Path::new("/sync-guard-test-home");
        let id = Uuid::from_u128(0x5afe);
        let panicked = std::panic::catch_unwind(|| {
            let _guard = SyncGuard::take(home, id).expect("the first sync takes the clone");
            assert!(
                SyncGuard::take(home, id).is_none(),
                "a held clone is refused"
            );
            panic!("sync panicked while holding the clone");
        });
        assert!(panicked.is_err());
        assert!(
            SyncGuard::take(home, id).is_some(),
            "the panic released the clone"
        );
    }
}

//! The gobby-worktrees and gobby-clones MCP families, mounted and still answered by Python.
//!
//! The names, descriptions and input schemas are Python's, copied from the frozen contract
//! recordings into `assets/checkout_tools.json`, so each definition hashes to its recorded
//! value. A handled tool maps its verified MCP caller onto the admission Python's caller
//! scope gives it, then runs as the routes do; a tool with no native handler fails closed as
//! unavailable. A call with no project is answered as by a Python daemon without one.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::FamilyContext;
use gobby_core::mcp::{
    LauncherScope, ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer,
};
use gobby_core::project::find_project_root;
use gobby_core::project_metadata;
use gobby_core::session_lineage::current_run_session_id;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::checkout_gate::{Principal, admit, route_refusal};
use crate::checkout_sync;
use crate::deletion::{Kind, NOT_OWNED};

/// The recorded tools that have no native handler.
#[cfg(unix)]
const UNHANDLED: &[&str] = &[];
#[cfg(not(unix))]
const UNHANDLED: &[&str] = &[
    "merge_worktree",
    "push_branch",
    "create_clone",
    "merge_clone",
];

pub(crate) const NO_PROJECT: &str =
    "No project_path provided and no project context available. Pass project_path parameter.";

const SERVERS: [(&str, &str); 2] = [
    (
        "gobby-worktrees",
        "Git worktree management - create, manage, and cleanup isolated development directories",
    ),
    (
        "gobby-clones",
        "Git clone management for isolated development",
    ),
];

/// One recorded tool: its server, Python's definition and its mutation class.
struct Descriptor {
    server: String,
    name: String,
    description: String,
    input_schema: Value,
    read_only: bool,
}

static DESCRIPTORS: LazyLock<Vec<Descriptor>> = LazyLock::new(|| {
    let entries: Vec<Value> = serde_json::from_str(include_str!("../assets/checkout_tools.json"))
        .expect("the bundled checkout tool descriptors are JSON");
    entries.into_iter().map(descriptor).collect()
});

/// Python's input schema of `create_worktree`, as its argument check answers it.
pub(crate) fn create_input_schema() -> Value {
    DESCRIPTORS
        .iter()
        .find(|descriptor| {
            descriptor.server == "gobby-worktrees" && descriptor.name == "create_worktree"
        })
        .map(|descriptor| descriptor.input_schema.clone())
        .unwrap_or(Value::Null)
}

#[cfg(unix)]
pub(crate) fn clone_input_schema() -> Value {
    DESCRIPTORS
        .iter()
        .find(|descriptor| descriptor.server == "gobby-clones" && descriptor.name == "create_clone")
        .map(|descriptor| descriptor.input_schema.clone())
        .unwrap_or(Value::Null)
}

fn descriptor(mut entry: Value) -> Descriptor {
    let text = |entry: &Value, key: &str| {
        entry[key]
            .as_str()
            .unwrap_or_else(|| panic!("checkout tool descriptor {key}"))
            .to_owned()
    };
    Descriptor {
        server: text(&entry, "server"),
        name: text(&entry, "name"),
        description: text(&entry, "description"),
        read_only: entry["read_only"]
            .as_bool()
            .expect("checkout tool descriptor read_only"),
        input_schema: entry["inputSchema"].take(),
    }
}

struct Family {
    name: &'static str,
    description: &'static str,
    context: FamilyContext,
}

impl ToolFamily for Family {
    fn server(&self) -> ToolServer {
        let tools = DESCRIPTORS
            .iter()
            .filter(|descriptor| descriptor.server == self.name)
            .map(|descriptor| {
                let (name, schema) = (descriptor.name.as_str(), descriptor.input_schema.clone());
                let definition = if UNHANDLED.contains(&name) {
                    ToolDefinition::from_input_schema(
                        name,
                        &descriptor.description,
                        schema,
                        unavailable,
                    )
                } else {
                    let (context, server) = (self.context.clone(), self.name);
                    ToolDefinition::from_input_schema(
                        name,
                        &descriptor.description,
                        schema,
                        move |call, arguments| {
                            let context = context.clone();
                            async move { serve(&context, server, name, call, arguments).await }
                        },
                    )
                };
                definition.read_only(descriptor.read_only)
            })
            .collect();
        ToolServer::new(self.name, self.description, tools)
    }
}

async fn unavailable(_: ToolContext, _: Value) -> Result<Value, ToolError> {
    Err(not_active())
}

fn not_active() -> ToolError {
    ToolError::Failed {
        code: DomainErrorClass::Unavailable.as_str().into(),
        message: "Checkout tools are not active".into(),
    }
}

fn failed(error: DomainError) -> ToolError {
    ToolError::Failed {
        code: error.class().as_str().into(),
        message: error.message().into(),
    }
}

fn refusal(error: impl Into<String>) -> Value {
    json!({"success": false, "error": error.into()})
}

/// The user a caller acts as, which must name one.
fn owner(user: Option<&str>) -> Option<Principal> {
    user?.parse().ok().map(Principal::Owner)
}

/// Map the verified caller onto checkout admission and run the tool as the routes do.
async fn serve(
    context: &FamilyContext,
    server: &str,
    tool: &str,
    call: ToolContext,
    arguments: Value,
) -> Result<Value, ToolError> {
    // Python's caller scope refuses a caller with no user before the tool reads anything
    // (`caller_scope.py:63-64`, `remote_workspaces.py:266`).
    let principal = match &call.caller {
        Some(ToolCaller::ApiKey { user_id } | ToolCaller::Browser { user_id }) => {
            owner(Some(user_id.as_str()))
        }
        Some(
            ToolCaller::Session { user_id, .. }
            | ToolCaller::Agent { user_id, .. }
            | ToolCaller::DaemonOwned {
                launcher: LauncherScope::Bound { user_id, .. },
            },
        ) => owner(user_id.as_deref()),
        Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::Unbound { .. },
        }) => Some(Principal::Unbound),
        None => None,
    };
    let Some(principal) = principal else {
        return Ok(route_refusal("machine_not_owned"));
    };
    let session = match call.session_id.as_deref().map(str::parse::<Uuid>) {
        None => None,
        Some(Ok(session)) => Some(session),
        Some(Err(_)) => return Err(not_active()),
    };
    // A session or agent acts only for its own session or its live run's `/clear`
    // successor; a session token carries no run (`mcp_proxy/server.py:435-500`).
    let claims = match &call.caller {
        Some(ToolCaller::Session {
            session_id,
            project_id,
            ..
        }) => Some((session_id, project_id, None)),
        Some(ToolCaller::Agent {
            session_id,
            project_id,
            agent_run_id,
            ..
        }) => Some((session_id, project_id, agent_run_id.as_deref())),
        _ => None,
    };
    if let (Some((own, claims_project, run)), Some(current)) = (claims, session)
        && !speaks_for(context, own, claims_project, run, current).await?
    {
        return Err(ToolError::Failed {
            code: DomainErrorClass::Forbidden.as_str().into(),
            message: format!(
                "session_id '{current}' is not the authenticated caller's session. Pass your \
                 own session; call_tool takes a target session in arguments.session_id."
            ),
        });
    }
    // The context project, else the claims project of a session or agent.
    let default: Option<Uuid> = call
        .project_id
        .as_ref()
        .or(claims.map(|(_, project, _)| project))
        .map(|project| project.parse().map_err(|_| not_active()))
        .transpose()?;
    // A create checks this machine's ownership, then the frozen workspace, before it reads
    // a `project_path` (`_create.py`), so it resolves its own project.
    if tool == "create_worktree" {
        return crate::checkout_create::mcp(context, default, &principal, session, &arguments)
            .await
            .map_err(failed);
    }
    #[cfg(unix)]
    if (server, tool) == ("gobby-clones", "create_clone") {
        return crate::checkout_clone::mcp(context, default, &principal, session, &arguments)
            .await
            .map_err(failed);
    }
    let path = arguments
        .get("project_path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty());
    // A tool that resolves a project takes an explicit `project_path` over the default, and
    // refuses a call with neither (`worktrees/_helpers.py:63-117`). Three clone tools work only
    // in the context project's repository (`_clones_operations.py:71,273,370`).
    let resolves = resolves_project(tool, &arguments) && (path.is_some() || default.is_none());
    let needs_repository =
        matches!(tool, "sync_clone" | "merge_clone" | "delete_clone") && default.is_none();
    let counts_nothing = tool == "get_clone_stats" && default.is_none();
    let project = if resolves || needs_repository || counts_nothing {
        // Python's hub guard checks machine ownership, and sends another machine's row to its
        // node, before the tool asks for a project; only the list tools are exempt
        // (`hub/remote_workspaces.py:54,305-361`).
        let guard = match tool {
            "list_worktrees" => Guarded::Here,
            _ => guard(context, &principal, tool, &arguments).await?,
        };
        match guard {
            Guarded::Refused(refused) => return Ok(refused),
            Guarded::Remote => default,
            Guarded::Here if counts_nothing => default,
            Guarded::Here if needs_repository => {
                return Ok(refusal("Clone tools require a git repository context"));
            }
            // Reading the project's metadata opens its lock sidecar, creating it when absent.
            // A read-only tool may still take this path: the sidecar is created idempotently,
            // holds no state and writes no database row.
            Guarded::Here => match project_at(path).await? {
                // The list reads the path itself, and a `#N` session in the default project.
                Ok(_) if tool == "list_worktrees" => default,
                Ok(project) => Some(project),
                Err(refused) => return Ok(refused),
            },
        }
    } else {
        default
    };
    crate::mcp::dispatch(
        context, project, &principal, session, server, tool, &arguments,
    )
    .await
    .or_else(|error| match tool {
        // Python's hub guard answers a delete of another user's row as a tool result.
        "delete_worktree" | "delete_clone" if error.message() == NOT_OWNED => {
            Ok(route_refusal(NOT_OWNED))
        }
        _ => Err(failed(error)),
    })
}

/// Whether a session or agent caller speaks for `current`: its claims session, or the
/// session its live run is bound to now.
async fn speaks_for(
    context: &FamilyContext,
    own: &str,
    project: &str,
    run: Option<&str>,
    current: Uuid,
) -> Result<bool, ToolError> {
    let (Ok(own), Ok(project)) = (own.parse::<Uuid>(), project.parse::<Uuid>()) else {
        return Ok(false);
    };
    if current == own {
        return Ok(true);
    }
    let Some(run) = run.and_then(|run| run.parse().ok()) else {
        return Ok(false);
    };
    let Some(pool) = context.serve_pool() else {
        return Err(failed(DomainError::new(
            DomainErrorClass::Unavailable,
            "Checkout storage not available",
        )));
    };
    let successor = current_run_session_id(&pool, Some(run), own, project)
        .await
        .map_err(|error| failed(DomainError::internal(error)))?;
    Ok(current == successor)
}

/// What Python's hub guard makes of a call before its tool runs.
enum Guarded {
    Refused(Value),
    /// The call goes to the node of the other machine that holds its row.
    Remote,
    /// The tool runs here.
    Here,
}

/// Python's hub guard (`hub/remote_workspaces.py:340-361`): a call that names one row needs the
/// owner of that row's machine, any other call the owner of this one. A missing row is the
/// tool's own answer, after it has a project.
async fn guard(
    context: &FamilyContext,
    principal: &Principal,
    tool: &str,
    arguments: &Value,
) -> Result<Guarded, ToolError> {
    let row = match tool {
        "sync_worktree" | "merge_worktree" | "push_branch" => (Kind::Worktree, "worktree_id"),
        "sync_clone" | "merge_clone" | "delete_clone" => (Kind::Clone, "clone_id"),
        _ => (Kind::Worktree, ""),
    };
    let (kind, reference) = (row.0, arguments.get(row.1).and_then(Value::as_str));
    let (Some(reference), Some(local)) = (reference, checkout_sync::local_machine(context)) else {
        return Ok(match machine_refusal(context, principal).await? {
            Some(refused) => Guarded::Refused(refused),
            None => Guarded::Here,
        });
    };
    let pool = checkout_sync::storage(context).map_err(failed)?;
    // No confined principal reaches here, so the lookup's project is unused.
    let row =
        checkout_sync::locate_row(&pool, kind, Uuid::nil(), principal, local, reference, true)
            .await
            .map_err(failed)?;
    Ok(match row {
        Ok(row)
            if row.get::<_, Uuid>("machine_id") != local
                && matches!(tool, "merge_worktree" | "merge_clone" | "delete_clone") =>
        {
            Guarded::Remote
        }
        Err(refused) if refused.get("error_code").is_some() => Guarded::Refused(refused),
        Ok(_) | Err(_) => Guarded::Here,
    })
}

/// The refusal unless the principal's user owns this machine; break-glass-equivalent work
/// passes.
async fn machine_refusal(
    context: &FamilyContext,
    principal: &Principal,
) -> Result<Option<Value>, ToolError> {
    // No confined principal reaches here, so the gate's project is unused.
    let (pool, gate) = match admit(context, Uuid::nil(), principal) {
        Ok(admitted) => admitted,
        Err(Ok(refused)) => return Ok(Some(refused)),
        Err(Err(error)) => return Err(failed(error)),
    };
    pool.transaction(None, async |tx| gate.machine(tx).await)
        .await
        .map_err(|error| failed(DomainError::internal(error)))
}

/// Whether Python resolves a project for this call, refusing one it cannot resolve
/// (`worktrees/_helpers.py:63-117`): the stats, stale, cleanup, sync, merge and push worktree
/// tools always, `list_worktrees` without a `project_id`, and `delete_worktree` when it adopts
/// a `worktree_path`.
fn resolves_project(tool: &str, arguments: &Value) -> bool {
    let given = |key: &str| arguments.get(key).is_some_and(|value| !value.is_null());
    match tool {
        "get_worktree_stats"
        | "detect_stale_worktrees"
        | "cleanup_stale_worktrees"
        | "sync_worktree"
        | "merge_worktree"
        | "push_branch" => true,
        "list_worktrees" => !given("project_id"),
        "delete_worktree" => given("worktree_path"),
        _ => false,
    }
}

/// The project `.gobby/project.json` names at or above `project_path`, or Python's refusal.
async fn project_at(project_path: Option<&str>) -> Result<Result<Uuid, Value>, ToolError> {
    let Some(path) = project_path else {
        return Ok(Err(refusal(NO_PROJECT)));
    };
    Ok(project_root_at(path)
        .await
        .map_err(|error| failed(DomainError::internal(error)))?
        .map(|(project, _)| project))
}

/// The project `.gobby/project.json` names at or above `path`, with the directory holding
/// that marker, or Python's refusal (`worktrees/_helpers.py:79-95`).
pub(crate) async fn project_root_at(
    path: &str,
) -> Result<Result<(Uuid, PathBuf), Value>, tokio::task::JoinError> {
    let requested = path.to_owned();
    // `None` when the path does not exist; `Some(None)` when no project marker names an id.
    let found = tokio::task::spawn_blocking(move || {
        let requested = Path::new(&requested);
        requested.exists().then(|| {
            let root = find_project_root(requested)?;
            let metadata = project_metadata::read(&root, project_metadata::MAX_LOCK_WAIT)
                .ok()
                .flatten()?;
            let project = metadata.get("id")?.as_str()?.trim().parse::<Uuid>().ok()?;
            Some((project, root))
        })
    })
    .await?;
    Ok(match found {
        Some(Some(found)) => Ok(found),
        Some(None) => Err(refusal(format!("No .gobby/project.json found in {path}"))),
        None => Err(refusal(format!("Project path does not exist: {path}"))),
    })
}

/// The worktree and clone tool families, one per server, serving from `context`.
pub fn families(context: FamilyContext) -> Vec<Box<dyn ToolFamily>> {
    SERVERS
        .into_iter()
        .map(|(name, description)| {
            Box::new(Family {
                name,
                description,
                context: context.clone(),
            }) as Box<dyn ToolFamily>
        })
        .collect()
}

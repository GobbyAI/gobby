use std::borrow::Cow;
use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::model::python_repr;
use super::pane_io::PaneCapture;
use super::ws::{WorkspaceOpError, WorkspaceOperation, WorkspaceOps, op_repr};
use crate::repository::Terminal;
use crate::write::Coordinator;
use crate::write::verified_submit::ComposerProbe;

const FORBIDDEN: &str = "Workspace tools act only for a session or the operator's local token";

#[derive(Debug, PartialEq, Eq)]
pub enum WorkspaceMcpActor {
    Session(String),
    Operator,
}

#[derive(Debug, PartialEq, Eq)]
pub struct WorkspaceMcpScope {
    pub actor: WorkspaceMcpActor,
    pub caller: ToolCaller,
    pub sweep_dead_panes: bool,
}

impl WorkspaceOps {
    /// Supply the native pane I/O ports for an explicitly bound workspace service.
    pub fn with_pane_io<C, A>(
        self,
        _pool: Arc<Pool>,
        _local_machine: Uuid,
        _capture: Arc<C>,
        _coordinator: Arc<Coordinator>,
        _probe: Arc<dyn ComposerProbe>,
        _admits: A,
    ) -> Self
    where
        C: PaneCapture + Send + 'static,
        A: for<'a> Fn(&'a WorkspaceMcpScope, &'a Terminal) -> BoxFut<'a, bool>
            + Send
            + Sync
            + 'static,
    {
        self
    }
}

/// A dormant workspace tool contribution over the service shared with WS.
pub struct WorkspaceMcp(Option<Arc<WorkspaceOps>>);

impl WorkspaceMcp {
    pub fn new(ops: Option<Arc<WorkspaceOps>>) -> Self {
        Self(ops)
    }

    /// Compose the family from the same context that serves workspace WebSockets.
    pub fn from_context(context: &gobby_core::family::FamilyContext) -> Self {
        Self::new(context.extension::<WorkspaceOps>())
    }
}

#[derive(Clone, Copy)]
enum Access {
    Inventory,
    Read,
    Write,
    Held,
}

// Python publishes scalar types for optional fields and includes only non-None
// defaults. Keep that discovery schema while accepting its validated JSON map.
macro_rules! tool {
    ($service:expr, $name:literal, $description:literal, $access:ident,
     [$($required:literal),* $(,)?], {$($property:literal : $schema:tt),* $(,)?}) => {{
        #[derive(Deserialize)]
        #[serde(transparent)]
        struct Args(Map<String, Value>);

        impl JsonSchema for Args {
            fn schema_name() -> Cow<'static, str> {
                $name.into()
            }

            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                schemars::json_schema!({
                    "type": "object",
                    "properties": {"node": {"type": "string"}, $($property: $schema),*},
                    "required": [$($required),*],
                })
            }
        }

        let service = $service.clone();
        let schema = schemars::schema_for!(Args).to_value();
        let access = Access::$access;
        ToolDefinition::new::<Args, _, _>(
            $name,
            concat!($description, " Optional `node` (ref, hostname, label, or id) resolves refs on that machine."),
            move |context, Args(arguments)| {
                let service = service.clone();
                let arguments = prepare_arguments(&schema["properties"], arguments);
                async move {
                    Ok(reply(dispatch(service, context, access, $name, arguments).await))
                }
            },
        )
        .read_only(matches!(access, Access::Inventory | Access::Read))
    }};
}

impl ToolFamily for WorkspaceMcp {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            "gobby-workspaces",
            "Workspaces, tabs, and panes addressed by node:workspace:tab:pane refs",
            vec![
                tool!(
                    self.0,
                    "list_nodes",
                    "List the operator's machines; `local` marks this daemon's node.",
                    Inventory,
                    [],
                    {}
                ),
                tool!(
                    self.0,
                    "list_workspaces",
                    "List a node's workspaces (this node by default).",
                    Inventory,
                    [],
                    {}
                ),
                tool!(self.0, "get_workspace", "Read a workspace with its tabs and panes.", Inventory, ["workspace"], {
                    "workspace": {"type":"string"}
                }),
                tool!(self.0, "create_workspace", "Return the workspace named `name`, creating it.", Write, [], {
                    "name": {"type":"string", "default":"default"}
                }),
                tool!(self.0, "close_workspace", "Close a workspace and kill its owned terminals.", Write, ["workspace"], {
                    "workspace": {"type":"string"}
                }),
                tool!(self.0, "create_tab", "Open a tab in a workspace: a new shell in the project (or worktree), or an adopted `terminal_id`.", Write, ["workspace", "project_id"], {
                    "workspace": {"type":"string"}, "project_id": {"type":"string"},
                    "worktree_id": {"type":"string"}, "title": {"type":"string"}, "terminal_id": {"type":"string"}
                }),
                tool!(self.0, "close_tab", "Close a tab and kill its owned terminals.", Write, ["tab"], {
                    "tab": {"type":"string"}
                }),
                tool!(self.0, "move_tab", "Move a tab to zero-based `position` among its workspace's tabs, or into another `workspace`.", Write, ["tab", "position"], {
                    "tab": {"type":"string"}, "position": {"type":"integer"}, "workspace": {"type":"string"}
                }),
                tool!(self.0, "split_pane", "Split a pane, opening a new shell or adopting `terminal_id`.", Write, ["pane", "axis"], {
                    "pane": {"type":"string"}, "axis": {"type":"string", "enum":["horizontal", "vertical"]},
                    "terminal_id": {"type":"string"}
                }),
                tool!(self.0, "close_pane", "Close a pane and kill its owned terminal.", Write, ["pane"], {
                    "pane": {"type":"string"}
                }),
                tool!(self.0, "move_pane", "Move a pane into another tab, optionally beside one of its panes.", Write, ["pane", "tab"], {
                    "pane": {"type":"string"}, "tab": {"type":"string"}, "beside": {"type":"string"},
                    "axis": {"type":"string", "enum":["horizontal", "vertical"], "default":"horizontal"}
                }),
                tool!(self.0, "swap_panes", "Swap two panes' places.", Write, ["pane", "other"], {
                    "pane": {"type":"string"}, "other": {"type":"string"}
                }),
                tool!(self.0, "rebalance_tab", "Balance a tab from viewport dimensions: at an 80-column, 12-row floor when it fits, else tiled evenly across the viewport. layout='tiled' always tiles, as gclient's Arrange > Tiled does. With workspace, tab is the title of that workspace's one tab.", Write, ["tab", "rows"], {
                    "tab": {"type":"string"}, "rows": {"type":"integer"},
                    "columns": {"type":"integer", "default":80},
                    "layout": {"type":"string", "enum":["balanced", "tiled"], "default":"balanced"},
                    "workspace": {"type":"string"}, "seats": {"type":"array"}
                }),
                tool!(self.0, "rename_workspace_item", "Rename what `ref` names: a workspace's name, or a tab's title or pane's label (omit `name` to clear those).", Write, ["ref"], {
                    "ref": {"type":"string"}, "name": {"type":"string"}
                }),
                tool!(self.0, "send_text", "Type text into a pane; `submit` presses Enter after it. Reuse `idempotency_key` to retry an indeterminate write safely.", Held, ["pane", "text"], {
                    "pane": {"type":"string"}, "text": {"type":"string"}, "submit": {"type":"boolean", "default":false},
                    "idempotency_key": {"type":"string"}
                }),
                tool!(self.0, "send_pane_keys", "Send keys as gobby-sessions send_keys does: a trailing newline submits, and with `literal` false a key name (enter, escape, c-c) is pressed.", Held, ["pane", "keys"], {
                    "pane": {"type":"string"}, "keys": {"type":"string"}, "literal": {"type":"boolean", "default":true},
                    "idempotency_key": {"type":"string"}
                }),
                tool!(self.0, "read_pane", "Read the last `lines` lines of a pane's screen.", Read, ["pane"], {
                    "pane": {"type":"string"}, "lines": {"type":"integer", "default":50}
                }),
                tool!(self.0, "wait_for_pane_output", "Wait until a pane's screen matches the `pattern` regex. `reason` is matched, timeout, or pane_lost; `timeout_seconds` is capped at 300.", Held, ["pane", "pattern"], {
                    "pane": {"type":"string"}, "pattern": {"type":"string"},
                    "timeout_seconds": {"type":"number", "default":300.0},
                    "poll_interval_seconds": {"type":"number", "default":2.0}
                }),
            ],
        )
    }
}

fn prepare_arguments(
    properties: &Value,
    mut arguments: Map<String, Value>,
) -> Result<Map<String, Value>, WorkspaceOpError> {
    let mut unknown: Vec<_> = arguments
        .keys()
        .filter(|key| properties.get(*key).is_none())
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(WorkspaceOpError {
            code: "invalid_op",
            reason: format!("Unknown argument(s) for tool: {}", unknown.join(", ")),
        });
    }
    if let Some(fields) = properties.as_object() {
        for (name, field) in fields {
            if let Some(default) = field.get("default") {
                arguments
                    .entry(name.clone())
                    .or_insert_with(|| default.clone());
            }
        }
    }
    Ok(arguments)
}

fn scope(context: ToolContext, access: Access) -> Option<WorkspaceMcpScope> {
    let caller = context.caller?;
    let (actor, sweep_dead_panes) = match &caller {
        ToolCaller::Session { session_id, .. }
            if context.session_id.as_ref() == Some(session_id) =>
        {
            (WorkspaceMcpActor::Session(session_id.clone()), false)
        }
        ToolCaller::Agent { session_id, .. }
            if matches!(access, Access::Inventory)
                && context.session_id.as_ref() == Some(session_id) =>
        {
            (WorkspaceMcpActor::Session(session_id.clone()), false)
        }
        ToolCaller::Session { .. } | ToolCaller::Agent { .. } => return None,
        ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. } | ToolCaller::DaemonOwned { .. } => {
            let actor = context
                .session_id
                .map_or(WorkspaceMcpActor::Operator, WorkspaceMcpActor::Session);
            (actor, true)
        }
    };
    Some(WorkspaceMcpScope {
        actor,
        caller,
        sweep_dead_panes,
    })
}

async fn dispatch(
    service: Option<Arc<WorkspaceOps>>,
    context: ToolContext,
    access: Access,
    name: &'static str,
    arguments: Result<Map<String, Value>, WorkspaceOpError>,
) -> Result<Map<String, Value>, WorkspaceOpError> {
    let scope = scope(context, access).ok_or_else(|| WorkspaceOpError {
        code: "forbidden",
        reason: FORBIDDEN.into(),
    })?;
    if matches!(access, Access::Held) {
        return Err(WorkspaceOpError::unavailable());
    }
    let mut arguments = arguments?;
    let seat_fields = if name == "rebalance_tab" {
        arguments.remove("seats").map(seat_outcome).transpose()?
    } else {
        None
    };
    let ops = service.ok_or_else(WorkspaceOpError::unavailable)?;
    let result = ops
        .0
        .execute_mcp(&scope, WorkspaceOperation { name, arguments })
        .await?;
    let Value::Object(mut payload) = result else {
        return Err(WorkspaceOpError {
            code: "terminal_failed",
            reason: "Workspace operation returned an invalid result".into(),
        });
    };
    if let Some(seats) = seat_fields {
        payload.extend(seats);
    }
    Ok(payload)
}

fn seat_outcome(seats: Value) -> Result<Map<String, Value>, WorkspaceOpError> {
    let invalid = |reason| WorkspaceOpError {
        code: "invalid_ref",
        reason,
    };
    let Value::Array(seats) = seats else {
        return Err(invalid("Expected a list of seat entries".into()));
    };
    let mut tiled = Vec::new();
    let mut skipped = Vec::new();
    for seat in seats {
        let Some(name) = seat.get("name").and_then(Value::as_str) else {
            return Err(invalid(format!(
                "A seat entry needs a name: {}",
                op_repr(&seat)
            )));
        };
        match seat.get("pane") {
            Some(Value::String(pane)) if !pane.is_empty() => tiled.push(name.to_owned()),
            Some(Value::String(_) | Value::Null) | None => {
                skipped.push(json!({"seat":name,"reason":"pane_missing"}));
            }
            _ => {
                return Err(invalid(format!(
                    "Seat {} needs a pane ref or null",
                    python_repr(name)
                )));
            }
        }
    }
    Ok(Map::from_iter([
        ("tiled".into(), json!(tiled)),
        ("skipped".into(), json!(skipped)),
    ]))
}

fn reply(result: Result<Map<String, Value>, WorkspaceOpError>) -> Value {
    match result {
        Ok(mut payload) => {
            payload.insert("success".into(), Value::Bool(true));
            Value::Object(payload)
        }
        Err(error) => json!({"success":false,"code":error.code,"error":error.reason}),
    }
}

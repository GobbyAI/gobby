//! Wire validation and scheduling for the workspace operation claim.

use std::sync::Arc;

use gobby_core::admission::Caller;
use gobby_core::family::FamilyContext;
use gobby_core::family::websocket::{WsConnection, WsFrame, WsHandlerError, WsSchedule};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};

use super::model::python_repr;

pub(crate) const MESSAGE: &str = "workspace_op";
const CHAIN: &str = "workspace";
const ENVELOPE: &[&str] = &["type", "request_id", "op"];

/// The decoded operation passed to the shared workspace service.
pub struct WorkspaceOperation {
    pub name: &'static str,
    pub arguments: Map<String, Value>,
}

/// A workspace refusal whose reason is suitable for the caller.
pub struct WorkspaceOpError {
    pub code: &'static str,
    pub reason: String,
}

impl WorkspaceOpError {
    pub(super) fn invalid(reason: String) -> Self {
        Self {
            code: "invalid_op",
            reason,
        }
    }

    pub fn unavailable() -> Self {
        Self {
            code: "terminal_failed",
            reason: "Workspace ops are not configured".into(),
        }
    }
}

pub trait WorkspaceOpService: Send + Sync + 'static {
    fn execute_mcp<'a>(
        &'a self,
        _scope: &'a super::mcp::WorkspaceMcpScope,
        _operation: WorkspaceOperation,
    ) -> BoxFut<'a, Result<Value, WorkspaceOpError>> {
        Box::pin(async { Err(WorkspaceOpError::unavailable()) })
    }

    fn execute<'a>(
        &'a self,
        caller: &'a Caller,
        operation: WorkspaceOperation,
    ) -> BoxFut<'a, Result<Value, WorkspaceOpError>>;
}

/// Typed service shared through the family context. Its absence leaves the route on Python.
pub struct WorkspaceOps {
    pub(super) service: Arc<dyn WorkspaceOpService>,
    pub(super) pane_mcp: Option<Arc<dyn super::mcp::WorkspacePaneMcp>>,
}

impl WorkspaceOps {
    pub fn new(service: Arc<dyn WorkspaceOpService>) -> Self {
        Self {
            service,
            pane_mcp: None,
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Text,
    Integer,
    Number,
    Object,
    TextList,
    Boolean,
}

impl Kind {
    fn accepts(self, value: &Value) -> bool {
        match self {
            Self::Text => value.is_string(),
            Self::Boolean => value.is_boolean(),
            Self::Integer => value.is_i64() || value.is_u64(),
            Self::Number => value.is_number(),
            Self::Object => value.is_object(),
            Self::TextList => value
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string)),
        }
    }

    fn display(self) -> &'static str {
        match self {
            Self::Text => "str",
            Self::Boolean => "bool",
            Self::Integer => "int",
            Self::Number => "float",
            Self::Object => "dict",
            Self::TextList => "list of str",
        }
    }
}

struct Field {
    name: &'static str,
    kind: Kind,
    required: bool,
    nullable: bool,
}

const fn required(name: &'static str, kind: Kind) -> Field {
    Field {
        name,
        kind,
        required: true,
        nullable: false,
    }
}

const fn defaulted(name: &'static str, kind: Kind) -> Field {
    Field {
        required: false,
        ..required(name, kind)
    }
}

const fn nullable(field: Field) -> Field {
    Field {
        nullable: true,
        ..field
    }
}

struct Operation {
    name: &'static str,
    durable: bool,
    fields: &'static [Field],
}

use Kind::{Boolean, Integer, Number, Object, Text, TextList};

const NODE: Field = nullable(defaulted("node", Text));
const WORKSPACE: Field = required("workspace", Text);
const TAB: Field = required("tab", Text);
const PANE: Field = required("pane", Text);
const PROJECT: Field = required("project_id", Text);
const CWD: Field = nullable(defaulted("cwd", Text));
const ROLE: Field = nullable(defaulted("role", Text));
const TERMINAL: Field = nullable(defaulted("terminal_id", Text));
const THEME: Field = nullable(defaulted("terminal_theme", Object));
const ROWS: Field = nullable(defaulted("rows", Integer));
const COLS: Field = nullable(defaulted("cols", Integer));

const fn mutation(name: &'static str, fields: &'static [Field]) -> Operation {
    Operation {
        name,
        durable: true,
        fields,
    }
}

const fn read(name: &'static str, fields: &'static [Field]) -> Operation {
    Operation {
        name,
        durable: false,
        fields,
    }
}

// Send operations and output wait stay with the Python owner until their gates clear.
const OPERATIONS: &[Operation] = &[
    mutation("workspace.create", &[defaulted("name", Text), NODE]),
    read("workspace.list", &[NODE]),
    mutation(
        "workspace.rename",
        &[WORKSPACE, required("name", Text), NODE],
    ),
    mutation("workspace.close", &[WORKSPACE, NODE]),
    mutation(
        "workspace.set_focus_hints",
        &[
            WORKSPACE,
            nullable(PROJECT),
            nullable(TAB),
            nullable(PANE),
            NODE,
        ],
    ),
    mutation(
        "workspace.select",
        &[WORKSPACE, TAB, nullable(defaulted("pane", Text)), NODE],
    ),
    mutation(
        "tab.create",
        &[
            WORKSPACE,
            PROJECT,
            nullable(defaulted("worktree_id", Text)),
            nullable(defaulted("title", Text)),
            ROLE,
            TERMINAL,
            CWD,
            NODE,
            THEME,
            ROWS,
            COLS,
        ],
    ),
    mutation(
        "tab.rename",
        &[TAB, nullable(required("title", Text)), NODE],
    ),
    mutation(
        "tab.move",
        &[
            TAB,
            required("position", Integer),
            nullable(defaulted("workspace", Text)),
            NODE,
        ],
    ),
    mutation(
        "tab.reorder",
        &[WORKSPACE, required("order", TextList), NODE],
    ),
    mutation("tab.close", &[TAB, NODE]),
    mutation(
        "tab.rebalance",
        &[
            TAB,
            defaulted("columns", Integer),
            ROWS,
            NODE,
            nullable(defaulted("workspace", Text)),
            defaulted("arrangement", Text),
        ],
    ),
    mutation(
        "pane.split",
        &[
            PANE,
            required("axis", Text),
            ROLE,
            TERMINAL,
            CWD,
            NODE,
            THEME,
            ROWS,
            COLS,
        ],
    ),
    mutation("pane.swap", &[PANE, required("other", Text), NODE]),
    mutation(
        "pane.move",
        &[
            PANE,
            TAB,
            nullable(defaulted("beside", Text)),
            defaulted("axis", Text),
            NODE,
        ],
    ),
    mutation("pane.resize", &[PANE, required("ratio", Number), NODE]),
    mutation(
        "pane.rename",
        &[PANE, nullable(required("label", Text)), NODE],
    ),
    mutation("pane.close", &[PANE, NODE]),
    read("pane.read", &[PANE, defaulted("lines", Integer), NODE]),
];

fn operation(frame: &Value) -> Option<&'static Operation> {
    let name = frame.get("op")?.as_str()?;
    OPERATIONS.iter().find(|op| op.name == name)
}

pub(crate) fn schedule(frame: &Value) -> WsSchedule {
    let chain_key = CHAIN.to_owned();
    if operation(frame).is_some_and(|op| op.durable) {
        WsSchedule::Durable { chain_key }
    } else {
        WsSchedule::OffLoop { chain_key }
    }
}

impl Operation {
    fn decode(&self, frame: &Value) -> Result<WorkspaceOperation, WorkspaceOpError> {
        self.decode_with_envelope(frame, ENVELOPE)
    }

    fn decode_with_envelope(
        &self,
        frame: &Value,
        envelope: &[&str],
    ) -> Result<WorkspaceOperation, WorkspaceOpError> {
        let Some(object) = frame.as_object() else {
            return Err(WorkspaceOpError::invalid(
                "Workspace frame must be an object".into(),
            ));
        };
        let mut unknown: Vec<_> = object
            .keys()
            .map(String::as_str)
            .filter(|key| {
                !envelope.contains(key) && !self.fields.iter().any(|field| field.name == *key)
            })
            .collect();
        if !unknown.is_empty() {
            unknown.sort_unstable();
            return Err(WorkspaceOpError::invalid(format!(
                "Unknown fields: {}",
                unknown.join(", ")
            )));
        }
        let mut arguments = Map::new();
        for field in self.fields {
            let Some(value) = object.get(field.name) else {
                if field.required {
                    return Err(WorkspaceOpError::invalid(format!(
                        "Missing field: {}",
                        field.name
                    )));
                }
                continue;
            };
            if !(field.kind.accepts(value) || field.nullable && value.is_null()) {
                let null = if field.nullable { " or null" } else { "" };
                return Err(WorkspaceOpError::invalid(format!(
                    "Field {} must be {}{null}",
                    field.name,
                    field.kind.display()
                )));
            }
            arguments.insert(field.name.to_owned(), value.clone());
        }
        Ok(WorkspaceOperation {
            name: self.name,
            arguments,
        })
    }
}

pub(super) fn op_repr(value: &Value) -> String {
    match value {
        Value::String(value) => python_repr(value),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(value) => value.to_string(),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(op_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(items) => format!(
            "{{{}}}",
            items
                .iter()
                .map(|(key, value)| format!("{}: {}", python_repr(key), op_repr(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

async fn dispatch(
    context: &FamilyContext,
    caller: &Caller,
    frame: &Value,
) -> Result<Value, WorkspaceOpError> {
    let Some(op) = operation(frame) else {
        return Err(WorkspaceOpError::invalid(format!(
            "Unknown workspace op: {}",
            op_repr(&frame["op"])
        )));
    };
    let request = op.decode(frame)?;
    let ops = context
        .extension::<WorkspaceOps>()
        .ok_or_else(WorkspaceOpError::unavailable)?;
    ops.service.execute(caller, request).await
}

pub(crate) async fn handle(
    context: &FamilyContext,
    connection: &WsConnection,
    frame: &Value,
) -> Result<(), WsHandlerError> {
    let request_id = &frame["request_id"];
    let reply = match dispatch(context, &connection.caller, frame).await {
        Ok(result) => {
            json!({"type": MESSAGE, "request_id": request_id, "op": frame["op"], "result": result})
        }
        Err(error) => {
            json!({"type": "workspace_error", "request_id": request_id, "code": error.code, "reason": error.reason})
        }
    };
    connection
        .sender
        .send(WsFrame::Text(reply.to_string()))
        .await
        .map_err(|_| WsHandlerError)
}

pub(super) fn decode_read(frame: &Value) -> Result<Map<String, Value>, WorkspaceOpError> {
    const SNAPSHOT: Operation = read(
        "workspace_snapshot",
        &[
            nullable(defaulted("workspace", Text)),
            NODE,
            nullable(defaulted("project_id", Text)),
            defaulted("sweep_dead_panes", Boolean),
        ],
    );
    SNAPSHOT
        .decode_with_envelope(frame, &["type", "request_id"])
        .map(|op| op.arguments)
}

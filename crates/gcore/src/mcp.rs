//! Internal MCP family contract: immutable tool descriptors and schema identity.
//!
//! Family crates depend inward on this module. The hub gateway owns registry
//! composition, caller authentication, policy, and backend selection.

use std::any::Any;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Write;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use jsonschema::{Draft, JSONSchema};
use schemars::{JsonSchema, generate::SchemaSettings};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::json::{CANONICAL, Json, dumps};

/// Authenticated caller context supplied by the gateway, never serialized input.
#[derive(Debug, Clone, Default)]
pub struct ToolContext {
    pub session_id: Option<String>,
    pub project_id: Option<String>,
    /// The machine the caller's verified session or agent token names. It says nothing about
    /// the machine of the daemon that dispatches the call.
    pub caller_machine: Option<String>,
    pub principal: Option<String>,
    /// The verified caller. A handler that decides by caller refuses a call without one.
    pub caller: Option<ToolCaller>,
    pub agent_run_id: Option<String>,
    /// The machine of the daemon that dispatches the call, not the one a caller's token names.
    pub machine_id: Option<String>,
    pub intent: Option<String>,
    pub origin: Option<String>,
    /// The receipt of the verified invocation this call runs in, which a nested in-process
    /// call passes on. Only the gateway fills it; a family never builds one.
    pub dispatch_authority: Option<DispatchAuthority>,
}

/// The class and user of a call's verified caller, set by the gateway from the authority it
/// authorized the call with and never from a header, a body field or a tool argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCaller {
    /// An API key, with the key's user.
    ApiKey { user_id: String },
    /// An unconfined browser session, with the signed-in user.
    Browser { user_id: String },
    /// A session's own bearer, the token kind `session`. `session_id` is the session its
    /// verified claims name, which can differ from [`ToolContext::session_id`], the session
    /// the call is dispatched for. `user_id` is the owner of the machine the claims name; no
    /// user means that owner is unknown, which grants no ownership. `project_id` is the
    /// project the claims name, which can differ from [`ToolContext::project_id`].
    Session {
        session_id: String,
        user_id: Option<String>,
        project_id: String,
    },
    /// An agent bearer of any other token kind, with the same facts as `Session` and the
    /// agent run its claims name. A managed token that names only its execution has no run.
    Agent {
        session_id: String,
        user_id: Option<String>,
        project_id: String,
        agent_run_id: Option<String>,
    },
    /// Execution the daemon owns, with the caller scope of the request that launched it.
    DaemonOwned { launcher: LauncherScope },
}

/// The origin of work that has no bound user scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnboundOrigin {
    NoRequest,
    Internal,
    BreakGlass,
}

/// The caller scope daemon-owned work inherits from the request that launched it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LauncherScope {
    /// No caller scope is bound: no request launched the work, or its caller binds none.
    Unbound {
        origin: UnboundOrigin,
        /// The verified run and step the work was invoked from, if any.
        run_fact: Option<VerifiedRunFact>,
    },
    /// The launching request bound a caller scope, with this user or with none.
    Bound {
        /// The bound user, or `None` when the scope is bound with no user.
        user_id: Option<String>,
        /// The verified run and step the work was invoked from, if any.
        run_fact: Option<VerifiedRunFact>,
    },
}

impl LauncherScope {
    /// A launch with no request and no run fact.
    pub fn unbound() -> Self {
        Self::unbound_from(UnboundOrigin::NoRequest)
    }

    /// A launch with an explicit unbound origin and no run fact.
    pub fn unbound_from(origin: UnboundOrigin) -> Self {
        Self::Unbound {
            origin,
            run_fact: None,
        }
    }

    /// A scope bound with `user_id`, or with no user, that carries no run fact.
    pub fn bound(user_id: Option<String>) -> Self {
        Self::Bound {
            user_id,
            run_fact: None,
        }
    }

    /// The verified run fact this launch carries, on either variant.
    pub fn run_fact(&self) -> Option<&VerifiedRunFact> {
        match self {
            Self::Unbound { run_fact, .. } | Self::Bound { run_fact, .. } => run_fact.as_ref(),
        }
    }

    /// This scope carrying `fact`.
    #[must_use]
    pub fn with_run_fact(mut self, fact: VerifiedRunFact) -> Self {
        match &mut self {
            Self::Unbound { run_fact, .. } | Self::Bound { run_fact, .. } => *run_fact = Some(fact),
        }
        self
    }
}

/// The verified run and step an in-process call was invoked from: the invoking pipeline
/// execution, its persisted lineage, and the step row that issued the call. Only
/// `admission::verify_run_fact` builds one, from the rows the hub holds in one read-only
/// snapshot, so no argument, header or credential claim can supply it, and no code outside
/// this crate can construct one:
///
/// ```compile_fail
/// let _ = gobby_core::mcp::VerifiedRunFact {
///     run_id: String::new(),
///     parent_execution_id: None,
///     root_execution_id: String::new(),
///     project_id: String::new(),
///     step_row_id: 0,
///     step_id: String::new(),
/// };
/// ```
///
/// The type itself is public, so outside code reads a fact it was handed:
///
/// ```
/// fn describe(fact: &gobby_core::mcp::VerifiedRunFact) -> (String, i64) {
///     let _ = (fact.parent_execution_id(), fact.root_execution_id(), fact.project_id());
///     (format!("{}:{}", fact.run_id(), fact.step_id()), fact.step_row_id())
/// }
/// ```
///
/// It has no other construction path: no `Default`, `Deserialize`, `From` or `TryFrom`, and
/// no public function but `admission::verify_run_fact` returns one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedRunFact {
    run_id: String,
    parent_execution_id: Option<String>,
    root_execution_id: String,
    project_id: String,
    step_row_id: i64,
    step_id: String,
}

impl VerifiedRunFact {
    /// The fact `admission::verify_run_fact` read; nothing else in the crate calls this.
    #[cfg(feature = "route-family")]
    pub(crate) fn new(
        run_id: String,
        parent_execution_id: Option<String>,
        root_execution_id: String,
        project_id: String,
        step_row_id: i64,
        step_id: String,
    ) -> Self {
        Self {
            run_id,
            parent_execution_id,
            root_execution_id,
            project_id,
            step_row_id,
            step_id,
        }
    }

    /// The invoking pipeline execution.
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    /// The invoking execution's persisted immediate parent, if it has one.
    pub fn parent_execution_id(&self) -> Option<&str> {
        self.parent_execution_id.as_deref()
    }

    /// The execution its lineage reaches at a null parent.
    pub fn root_execution_id(&self) -> &str {
        &self.root_execution_id
    }

    /// The project of the invoking execution's row.
    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    /// The persisted step execution row that issued the call.
    pub fn step_row_id(&self) -> i64 {
        self.step_row_id
    }

    /// The step's id in the pipeline definition.
    pub fn step_id(&self) -> &str {
        &self.step_id
    }
}

/// The opaque authority of one verified invocation, carried to an in-process call. It
/// holds a receipt whose type only the gateway can name, so an empty carrier, a carrier
/// holding any other value, and a context a family builds itself confer nothing.
#[derive(Clone, Default)]
pub struct DispatchAuthority(Option<Arc<dyn Any + Send + Sync>>);

impl DispatchAuthority {
    /// A carrier holding `receipt`.
    pub fn new<R: Any + Send + Sync>(receipt: R) -> Self {
        Self(Some(Arc::new(receipt)))
    }

    /// The receipt, when the carrier holds one of type `R`.
    pub fn receipt<R: Any + Send + Sync>(&self) -> Option<&R> {
        self.0.as_deref()?.downcast_ref()
    }
}

/// Redacted: a receipt binds a verified credential.
impl fmt::Debug for DispatchAuthority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DispatchAuthority(..)")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("unknown tool {server}/{tool}")]
    UnknownTool { server: String, tool: String },
    #[error("invalid arguments: {0}")]
    InvalidArguments(String),
    #[error("{code}: {message}")]
    Failed { code: String, message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    #[error("duplicate tool name {server}/{tool}")]
    DuplicateTool { server: String, tool: String },
    #[error("conflicting descriptions for server {server}")]
    ConflictingServerDescription { server: String },
    #[error("invalid public name {name:?}")]
    InvalidName { name: String },
    #[error("schema for {server}/{tool} exposes ToolContext")]
    ContextInSchema { server: String, tool: String },
    #[error("invalid schema for {server}/{tool}: {message}")]
    InvalidSchema {
        server: String,
        tool: String,
        message: String,
    },
}

pub type ToolFuture = Pin<Box<dyn Future<Output = Result<Value, ToolError>> + Send>>;
type Handler = Box<dyn Fn(ToolContext, Value) -> ToolFuture + Send + Sync>;

/// Builder consumed at startup; registered descriptors have no mutable access.
pub struct ToolDefinition {
    name: Cow<'static, str>,
    description: Cow<'static, str>,
    brief: Option<&'static str>,
    input_schema: Value,
    /// What calls are checked against instead of `input_schema`, when the two differ.
    checked_schema: Option<Value>,
    output_schema: Option<Value>,
    context_in_schema: bool,
    read_only: bool,
    nested_callable: bool,
    relay_argument: Option<&'static str>,
    terminal_control: bool,
    handler: Handler,
}

impl ToolDefinition {
    /// A tool named by a stored definition, such as an exposed pipeline. Its name starts with
    /// `pipeline:`, has no control character and at most 128 characters in all; any other name
    /// is [`RegistryError::InvalidName`]. Spaces and `/` are allowed, unlike in compiled names.
    ///
    /// The schema is published as given. A call is checked as Python checks it: a top-level
    /// property whose `type` JSON Schema does not know has no type check.
    pub fn exposed<F, Fut>(
        name: String,
        description: String,
        input_schema: Value,
        handler: F,
    ) -> Result<Self, RegistryError>
    where
        F: Fn(ToolContext, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, ToolError>> + Send + 'static,
    {
        if !name.starts_with(EXPOSED_PREFIX)
            || name.contains(char::is_control)
            || name.chars().count() > MAX_EXPOSED_NAME
        {
            return Err(RegistryError::InvalidName { name });
        }
        let checked = checked_schema(&input_schema);
        let mut definition = Self::from_input_schema("", "", input_schema, handler);
        definition.name = Cow::Owned(name);
        definition.description = Cow::Owned(description);
        definition.context_in_schema = exposes_context(&checked);
        definition.checked_schema = Some(checked);
        Ok(definition)
    }

    /// Register a JSON handler with its existing input schema, preserving the published schema.
    pub fn from_input_schema<F, Fut>(
        name: &'static str,
        description: &'static str,
        input_schema: Value,
        handler: F,
    ) -> Self
    where
        F: Fn(ToolContext, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, ToolError>> + Send + 'static,
    {
        let mut definition = Self::new(name, description, handler);
        definition.context_in_schema = exposes_context(&input_schema);
        definition.input_schema = input_schema;
        definition
    }

    /// Publish `input_schema` and keep checking calls against the present one. For a handler
    /// that answers a value outside the published schema itself.
    pub fn publishing(mut self, input_schema: Value) -> Self {
        self.context_in_schema |= exposes_context(&input_schema);
        let checked = std::mem::replace(&mut self.input_schema, input_schema);
        self.checked_schema.get_or_insert(checked);
        self
    }

    pub fn new<Req, F, Fut>(name: &'static str, description: &'static str, handler: F) -> Self
    where
        Req: DeserializeOwned + JsonSchema + Send + 'static,
        F: Fn(ToolContext, Req) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, ToolError>> + Send + 'static,
    {
        let (input_schema, context_in_schema) = normalized_schema::<Req>(SchemaSettings::draft07());
        Self {
            name: Cow::Borrowed(name),
            description: Cow::Borrowed(description),
            brief: None,
            input_schema,
            checked_schema: None,
            output_schema: None,
            context_in_schema,
            read_only: false,
            nested_callable: true,
            relay_argument: None,
            terminal_control: false,
            handler: Box::new(move |ctx, arguments| {
                // The registry validates first. Serde can still reject custom
                // constraints that JSON Schema cannot express.
                match serde_json::from_value::<Req>(arguments) {
                    Ok(request) => Box::pin(handler(ctx, request)),
                    Err(error) => {
                        Box::pin(async move { Err(ToolError::InvalidArguments(error.to_string())) })
                    }
                }
            }),
        }
    }

    pub fn brief(mut self, brief: &'static str) -> Self {
        self.brief = Some(brief);
        self
    }

    /// Publish an explicit root title on an object input schema.
    pub fn input_schema_title(mut self, title: &'static str) -> Self {
        if let Some(schema) = self.input_schema.as_object_mut() {
            schema.insert("title".into(), Value::from(title));
        }
        self
    }

    pub fn output_schema<Out: JsonSchema>(mut self) -> Self {
        let (schema, has_context) =
            normalized_schema::<Out>(SchemaSettings::draft07().for_serialize());
        self.output_schema = Some(schema);
        self.context_in_schema |= has_context;
        self
    }

    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Whether another tool may call this one in process. A read-only tool whose read has an
    /// effect a nested caller must not trigger declares `false`; the default is `true`. A tool
    /// that declares `false` also gets no read-only pass past a step's MCP list, and compare mode
    /// never shadow-runs it.
    pub fn nested_callable(mut self, nested_callable: bool) -> Self {
        self.nested_callable = nested_callable;
        self
    }

    /// Marks a call carrying `argument`, whatever its value, as one this handler does not
    /// serve. The gateway relays such a call whole, before any policy pass or effect.
    pub fn relay_with(mut self, argument: &'static str) -> Self {
        self.relay_argument = Some(argument);
        self
    }

    /// Classify terminal access in the registry, including read-only access.
    pub fn terminal_control(mut self, terminal_control: bool) -> Self {
        self.terminal_control = terminal_control;
        self
    }
}

/// One family's contribution to a public server; several families may
/// contribute to the same server name.
pub struct ToolServer {
    name: &'static str,
    description: &'static str,
    tools: Vec<ToolDefinition>,
}

impl ToolServer {
    pub fn new(name: &'static str, description: &'static str, tools: Vec<ToolDefinition>) -> Self {
        Self {
            name,
            description,
            tools,
        }
    }

    /// The server and tool names contributed by this family.
    pub fn tool_keys(&self) -> impl Iterator<Item = (&str, &str)> {
        self.tools
            .iter()
            .map(|tool| (self.name, tool.name.as_ref()))
    }
}

pub trait ToolFamily: Send + Sync {
    fn server(&self) -> ToolServer;
}

/// Discovery, validation and dispatch share this immutable definition.
pub struct RegisteredTool {
    definition: ToolDefinition,
    validator: JSONSchema,
    canonical_json: String,
    definition_hash: String,
}

impl RegisteredTool {
    pub fn name(&self) -> &str {
        &self.definition.name
    }
    pub fn description(&self) -> &str {
        &self.definition.description
    }
    pub fn brief(&self) -> Option<&str> {
        self.definition.brief
    }
    pub fn input_schema(&self) -> &Value {
        &self.definition.input_schema
    }
    pub fn output_schema(&self) -> Option<&Value> {
        self.definition.output_schema.as_ref()
    }
    pub fn read_only(&self) -> bool {
        self.definition.read_only
    }
    /// See [`ToolDefinition::nested_callable`].
    pub fn nested_callable(&self) -> bool {
        self.definition.nested_callable
    }
    /// Whether a call with `arguments` carries the argument this tool is marked to relay
    /// with ([`ToolDefinition::relay_with`]).
    pub fn relays(&self, arguments: &Map<String, Value>) -> bool {
        self.definition
            .relay_argument
            .is_some_and(|argument| arguments.contains_key(argument))
    }
    pub fn terminal_control(&self) -> bool {
        self.definition.terminal_control
    }
    pub fn definition_hash(&self) -> &str {
        &self.definition_hash
    }
    pub fn canonical_json(&self) -> &str {
        &self.canonical_json
    }
}

/// One public server, possibly composed from several families. `tools` keeps
/// discovery order (family order, then each family's declared order) and
/// `index` maps a tool name to its position.
struct RegisteredServer {
    description: &'static str,
    tools: Vec<RegisteredTool>,
    index: BTreeMap<Cow<'static, str>, usize>,
}

pub struct ToolRegistry {
    servers: BTreeMap<&'static str, RegisteredServer>,
}

impl ToolRegistry {
    /// Several families may contribute tools to one server. Construction fails
    /// on an empty server or tool name or one containing whitespace, a control
    /// character or `/` ([`ToolDefinition::exposed`] has checked its own names);
    /// on a duplicate server:tool; on contributors that
    /// disagree about the server's description; on an input or output schema
    /// that exposes `ToolContext`; and on an input schema that does not compile
    /// as Draft 7.
    pub fn new(families: Vec<Box<dyn ToolFamily>>) -> Result<Self, RegistryError> {
        let mut servers: BTreeMap<&'static str, RegisteredServer> = BTreeMap::new();
        for family in families {
            let server = family.server();
            validate_name(server.name)?;
            let registered = servers
                .entry(server.name)
                .or_insert_with(|| RegisteredServer {
                    description: server.description,
                    tools: Vec::new(),
                    index: BTreeMap::new(),
                });
            if registered.description != server.description {
                return Err(RegistryError::ConflictingServerDescription {
                    server: server.name.into(),
                });
            }
            for definition in server.tools {
                // Only `exposed` owns its name, and it has checked that name by its own rule.
                if let Cow::Borrowed(name) = definition.name {
                    validate_name(name)?;
                }
                if registered.index.contains_key(&definition.name) {
                    return Err(RegistryError::DuplicateTool {
                        server: server.name.into(),
                        tool: definition.name.into(),
                    });
                }
                if definition.context_in_schema {
                    return Err(RegistryError::ContextInSchema {
                        server: server.name.into(),
                        tool: definition.name.into(),
                    });
                }
                let checked = definition
                    .checked_schema
                    .as_ref()
                    .unwrap_or(&definition.input_schema);
                let validator = JSONSchema::options()
                    .with_draft(Draft::Draft7)
                    .compile(checked)
                    .map_err(|error| RegistryError::InvalidSchema {
                        server: server.name.into(),
                        tool: definition.name.to_string(),
                        message: error.to_string(),
                    })?;
                let canonical_json =
                    canonical_definition_json(&definition.description, &definition.input_schema);
                let definition_hash = hash_canonical(&canonical_json);
                registered
                    .index
                    .insert(definition.name.clone(), registered.tools.len());
                registered.tools.push(RegisteredTool {
                    definition,
                    validator,
                    canonical_json,
                    definition_hash,
                });
            }
        }
        Ok(Self { servers })
    }

    /// Stable public-name order for discovery.
    pub fn servers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.servers
            .iter()
            .map(|(name, server)| (*name, server.description))
    }

    pub fn tools(&self, server: &str) -> impl Iterator<Item = &RegisteredTool> {
        self.servers
            .get(server)
            .into_iter()
            .flat_map(|server| server.tools.iter())
    }

    pub fn tool(&self, server: &str, tool: &str) -> Option<&RegisteredTool> {
        let server = self.servers.get(server)?;
        server
            .index
            .get(tool)
            .map(|&position| &server.tools[position])
    }

    /// The registered tool once `arguments` pass its input schema: the check
    /// [`Self::call`] runs before the handler. An unknown tool is
    /// [`ToolError::UnknownTool`], and a refusal is [`ToolError::InvalidArguments`]
    /// spelled `<server>/<tool>: <errors>`.
    pub fn check(
        &self,
        server: &str,
        tool: &str,
        arguments: &Value,
    ) -> Result<&RegisteredTool, ToolError> {
        let registered = self
            .tool(server, tool)
            .ok_or_else(|| ToolError::UnknownTool {
                server: server.into(),
                tool: tool.into(),
            })?;
        if let Err(errors) = registered.validator.validate(arguments) {
            let message = errors
                .map(|error| format!("{}: {error}", error.instance_path))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(ToolError::InvalidArguments(format!(
                "{server}/{tool}: {message}"
            )));
        }
        Ok(registered)
    }

    pub async fn call(
        &self,
        server: &str,
        tool: &str,
        context: ToolContext,
        arguments: Value,
    ) -> Result<Value, ToolError> {
        let registered = self.check(server, tool, &arguments)?;
        (registered.definition.handler)(context, arguments).await
    }
}

/// The start of every [`ToolDefinition::exposed`] name.
const EXPOSED_PREFIX: &str = "pipeline:";

/// The longest [`ToolDefinition::exposed`] name in characters, with its prefix: the maximum the
/// MCP specification recommends.
const MAX_EXPOSED_NAME: usize = 128;

const JSON_TYPES: [&str; 7] = [
    "string", "number", "integer", "boolean", "array", "object", "null",
];

/// The part of an exposed tool's schema that Python's `check_arguments` enforces. Descriptions
/// and defaults are text of a stored definition, and a `type` can be anything there.
fn checked_schema(schema: &Value) -> Value {
    let mut checked = schema.clone();
    let properties = checked.get_mut("properties").and_then(Value::as_object_mut);
    for property in properties.into_iter().flat_map(Map::values_mut) {
        let Some(property) = property.as_object_mut() else {
            continue;
        };
        property.remove("description");
        property.remove("default");
        let known = |name: &Value| name.as_str().is_some_and(|name| JSON_TYPES.contains(&name));
        match property.get_mut("type") {
            Some(Value::Array(names)) if !names.is_empty() && names.iter().all(known) => {
                let mut seen = Vec::new();
                names.retain(|name| {
                    let first = !seen.contains(name);
                    if first {
                        seen.push(name.clone());
                    }
                    first
                });
            }
            Some(name) if known(name) => {}
            Some(_) => {
                property.remove("type");
            }
            None => {}
        }
    }
    checked
}

fn validate_name(name: &str) -> Result<(), RegistryError> {
    if name.is_empty()
        || name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '/')
    {
        return Err(RegistryError::InvalidName { name: name.into() });
    }
    Ok(())
}

fn normalized_schema<T: JsonSchema>(settings: SchemaSettings) -> (Value, bool) {
    // Draft 7 is supported by the startup validator, including local refs.
    let mut schema = settings
        .into_generator()
        .into_root_schema_for::<T>()
        .to_value();
    let context = exposes_context(&schema);
    if let Some(object) = schema.as_object_mut() {
        object.remove("$schema");
        object.remove("title");
    }
    (schema, context)
}

fn exposes_context(value: &Value) -> bool {
    match value {
        Value::Object(object) => {
            object.get("title").and_then(Value::as_str) == Some("ToolContext")
                || object
                    .get("$ref")
                    .and_then(Value::as_str)
                    .is_some_and(|reference| reference.ends_with("/ToolContext"))
                || ["$defs", "definitions"].iter().any(|key| {
                    object
                        .get(*key)
                        .and_then(Value::as_object)
                        .is_some_and(|definitions| definitions.contains_key("ToolContext"))
                })
                || object.values().any(exposes_context)
        }
        Value::Array(values) => values.iter().any(exposes_context),
        _ => false,
    }
}

/// Python json.dumps(sort_keys=True, separators=(",", ":"), ensure_ascii=True).
pub fn canonical_definition_json(description: &str, input_schema: &Value) -> String {
    let definition = Json::Object(vec![
        ("description".into(), Json::Str(description.into())),
        ("input_schema".into(), Json::from(input_schema)),
    ]);
    dumps(&definition, CANONICAL).expect("CANONICAL writes every float a Value can hold")
}

pub fn definition_hash(description: &str, input_schema: &Value) -> String {
    hash_canonical(&canonical_definition_json(description, input_schema))
}

fn hash_canonical(canonical: &str) -> String {
    let digest = Sha256::digest(canonical.as_bytes());
    let mut hash = String::with_capacity(16);
    for byte in &digest[..8] {
        write!(hash, "{byte:02x}").expect("writing to String is infallible");
    }
    hash
}

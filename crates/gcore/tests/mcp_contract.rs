//! Internal MCP family contract.
//!
//! Tests sit under the `mcp_contract` suite module so `cargo nextest run -p gobby-core
//! -E 'test(mcp_contract)'` selects them by name.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_core::mcp::{
    RegistryError, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolRegistry, ToolServer,
    canonical_definition_json, definition_hash,
};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

/// A family crate's view: a static server descriptor built from closures.
struct Family(fn() -> ToolServer);

impl ToolFamily for Family {
    fn server(&self) -> ToolServer {
        (self.0)()
    }
}

fn registry(families: Vec<fn() -> ToolServer>) -> Result<ToolRegistry, RegistryError> {
    ToolRegistry::new(
        families
            .into_iter()
            .map(|f| Box::new(Family(f)) as Box<dyn ToolFamily>)
            .collect(),
    )
}

#[derive(Deserialize, JsonSchema)]
struct Empty {}

fn noop(name: &'static str) -> ToolDefinition {
    ToolDefinition::new(
        name,
        "Does nothing.",
        |_ctx: ToolContext, _req: Empty| async { Ok(Value::Null) },
    )
}

// 1.1.2 ---------------------------------------------------------------

static DESERIALIZE_CALLS: AtomicUsize = AtomicUsize::new(0);

fn counted_string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    DESERIALIZE_CALLS.fetch_add(1, Ordering::SeqCst);
    String::deserialize(d)
}

#[derive(Deserialize, JsonSchema)]
struct EchoRequest {
    /// Text to echo.
    #[serde(deserialize_with = "counted_string")]
    message: String,
}

#[tokio::test]
async fn derived_schema_validates_before_dispatch() {
    let handled = Arc::new(AtomicUsize::new(0));
    let seen = handled.clone();
    let family = move || {
        let seen = seen.clone();
        ToolServer::new(
            "gobby-echo",
            "Echo server.",
            vec![ToolDefinition::new(
                "echo",
                "Echo a message back.",
                move |ctx: ToolContext, req: EchoRequest| {
                    let seen = seen.clone();
                    async move {
                        seen.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({"message": req.message, "caller": ctx.session_id}))
                    }
                },
            )],
        )
    };
    // Closures that capture state cannot coerce to `fn`; wrap them directly.
    struct Capturing<F>(F);
    impl<F: Fn() -> ToolServer + Send + Sync> ToolFamily for Capturing<F> {
        fn server(&self) -> ToolServer {
            (self.0)()
        }
    }
    let registry = ToolRegistry::new(vec![Box::new(Capturing(family))]).expect("registry");

    // Discovery and validation share one normalized schema: no `$schema` or
    // `title`, and no caller-context fields.
    let tool = registry
        .tool("gobby-echo", "echo")
        .expect("registered tool");
    assert_eq!(
        tool.input_schema(),
        &json!({
            "type": "object",
            "properties": {"message": {"type": "string", "description": "Text to echo."}},
            "required": ["message"],
        })
    );

    let ctx = ToolContext {
        session_id: Some("caller-session".into()),
        ..ToolContext::default()
    };
    for malformed in [json!({"message": 5}), json!({}), json!("not an object")] {
        let err = registry
            .call("gobby-echo", "echo", ctx.clone(), malformed.clone())
            .await
            .expect_err("malformed arguments must fail");
        assert!(
            matches!(err, ToolError::InvalidArguments(_)),
            "{malformed}: expected InvalidArguments, got {err:?}"
        );
    }
    assert_eq!(
        DESERIALIZE_CALLS.load(Ordering::SeqCst),
        0,
        "schema validation must reject before deserialization"
    );
    assert_eq!(
        handled.load(Ordering::SeqCst),
        0,
        "handler ran on bad input"
    );

    let ok = registry
        .call("gobby-echo", "echo", ctx, json!({"message": "hi"}))
        .await
        .expect("valid call");
    assert_eq!(ok, json!({"message": "hi", "caller": "caller-session"}));
    assert_eq!(handled.load(Ordering::SeqCst), 1);
}

// 1.1.3 ---------------------------------------------------------------

/// Generated with `gobby.mcp_proxy.schema_hash.compute_schema_hash(schema,
/// description)`; Python's `None` description hashes as `""`.
fn python_vectors() -> Vec<(&'static str, &'static str, Value, &'static str)> {
    vec![
        (
            "empty_description_null_schema",
            "",
            Value::Null,
            "e9f76ed3dc84fb4d",
        ),
        (
            "simple_object",
            "Echo a message back.",
            json!({"type": "object", "properties": {"message": {"type": "string"}},
                       "required": ["message"]}),
            "d8384b6c28802a82",
        ),
        (
            "nested_unsorted_keys",
            "List tasks \u{2014} filtered by status.",
            json!({"required": ["status"], "type": "object", "properties": {
                    "status": {"enum": ["open", "closed"], "type": "string",
                               "description": "Task state"},
                    "limit": {"type": "integer", "default": 50, "minimum": 1}}}),
            "d92e90268faaec0c",
        ),
        (
            "non_ascii_and_astral",
            "Caf\u{e9} na\u{ef}ve r\u{e9}sum\u{e9} \u{1F680} \"quoted\" back\\slash\nnewline",
            json!({"type": "object", "properties": {"emoji": {"type": "string",
                       "description": "\u{1F680} \u{fc}n\u{ef}c\u{f6}d\u{e9}"}}}),
            "f1ed5a5284dc8621",
        ),
        (
            "numbers_bools_nulls",
            "",
            json!({"type": "object", "properties": {
                    "ratio": {"type": "number", "default": 0.5, "maximum": 1.0},
                    "flag": {"type": "boolean", "default": false},
                    "x": {"default": null}}, "additionalProperties": false}),
            "0d25c67a2a609bb2",
        ),
    ]
}

#[test]
fn definition_hash_matches_python_vectors() {
    for (name, description, schema, expected) in python_vectors() {
        assert_eq!(
            definition_hash(description, &schema),
            expected,
            "vector {name}"
        );
    }

    // Python `json.dumps` defaults to ensure_ascii: non-ASCII becomes
    // `\uXXXX`, astral characters become surrogate pairs.
    let (_, description, schema, _) = python_vectors().swap_remove(3);
    assert_eq!(
        canonical_definition_json(description, &schema),
        r#"{"description":"Caf\u00e9 na\u00efve r\u00e9sum\u00e9 \ud83d\ude80 \"quoted\" back\\slash\nnewline","input_schema":{"properties":{"emoji":{"description":"\ud83d\ude80 \u00fcn\u00efc\u00f6d\u00e9","type":"string"}},"type":"object"}}"#
    );

    // Key order never changes the hash.
    let reordered: Value = serde_json::from_str(
        r#"{"properties":{"message":{"type":"string"}},"required":["message"],"type":"object"}"#,
    )
    .unwrap();
    assert_eq!(
        definition_hash("Echo a message back.", &reordered),
        "d8384b6c28802a82"
    );
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct ListRequest {
    status: String,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct ListResult {
    count: u32,
}

fn list_tool() -> ToolDefinition {
    ToolDefinition::new(
        "list",
        "List things.",
        |_ctx: ToolContext, _req: ListRequest| async { Ok(Value::Null) },
    )
}

#[test]
fn registered_hash_covers_only_description_and_input_schema() {
    let registry = registry(vec![
        || ToolServer::new("gobby-plain", "Plain.", vec![list_tool()]),
        || {
            ToolServer::new(
                "gobby-decorated",
                "Decorated.",
                vec![
                    list_tool()
                        .brief("List.")
                        .output_schema::<ListResult>()
                        .read_only(true),
                ],
            )
        },
    ])
    .expect("registry");

    let plain = registry.tool("gobby-plain", "list").expect("plain");
    let decorated = registry.tool("gobby-decorated", "list").expect("decorated");
    assert_eq!(
        plain.definition_hash(),
        definition_hash(plain.description(), plain.input_schema())
    );
    assert_eq!(plain.definition_hash(), decorated.definition_hash());

    // 1.1.1: descriptor metadata survives registration.
    assert_eq!(plain.brief(), None);
    assert!(!plain.read_only());
    assert!(plain.output_schema().is_none());
    assert_eq!(decorated.brief(), Some("List."));
    assert!(decorated.read_only());
    let output = decorated.output_schema().expect("output schema");
    assert_eq!(output["properties"]["count"]["type"], json!("integer"));
}

#[test]
fn terminal_control_is_registration_metadata() {
    let registry = registry(vec![|| {
        ToolServer::new(
            "fixture-tools",
            "Fixture tools.",
            vec![noop("plain"), noop("terminal").terminal_control(true)],
        )
    }])
    .expect("registry");

    let plain = registry.tool("fixture-tools", "plain").expect("plain tool");
    let terminal = registry
        .tool("fixture-tools", "terminal")
        .expect("terminal tool");
    assert!(!plain.terminal_control());
    assert!(terminal.terminal_control());
    assert!(!terminal.read_only());
    assert_eq!(plain.definition_hash(), terminal.definition_hash());
}

// 1.1.4 ---------------------------------------------------------------

/// Stands in for any request field that leaks the caller context into the
/// public schema; the real `ToolContext` has no `JsonSchema` impl.
#[allow(dead_code)]
mod leaky {
    #[derive(serde::Deserialize, schemars::JsonSchema)]
    pub struct ToolContext {
        pub session_id: String,
    }
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct LeakyRequest {
    context: leaky::ToolContext,
}

#[tokio::test]
async fn families_compose_into_one_server() {
    // Two families contribute disjoint tools under one server name and the
    // same description; discovery lists family order, then each family's
    // declared tool order. The first family declares its tools out of name
    // order, so a name-sorted listing inside one family fails this test.
    let composed = registry(vec![
        || {
            ToolServer::new(
                "fixture-composed",
                "Composed.",
                vec![noop("gamma_two"), noop("beta_one")],
            )
        },
        || ToolServer::new("fixture-composed", "Composed.", vec![noop("alpha_three")]),
    ]);
    assert!(
        composed.is_ok(),
        "two families on one server must compose: {:?}",
        composed.as_ref().err()
    );
    let composed = composed.expect("asserted above");

    let servers: Vec<(&str, &str)> = composed.servers().collect();
    assert_eq!(servers, vec![("fixture-composed", "Composed.")]);

    let names: Vec<&str> = composed
        .tools("fixture-composed")
        .map(|tool| tool.name())
        .collect();
    assert_eq!(names, vec!["gamma_two", "beta_one", "alpha_three"]);

    for tool in ["gamma_two", "beta_one", "alpha_three"] {
        let answer = composed
            .call("fixture-composed", tool, ToolContext::default(), json!({}))
            .await;
        assert!(
            matches!(answer, Ok(Value::Null)),
            "{tool}: composed tool did not dispatch: {answer:?}"
        );
    }
}

#[test]
fn duplicate_tool_across_families_is_refused() {
    assert_eq!(
        registry(vec![
            || ToolServer::new("fixture-composed", "Composed.", vec![noop("shared")]),
            || {
                ToolServer::new(
                    "fixture-composed",
                    "Composed.",
                    vec![noop("other"), noop("shared")],
                )
            },
        ])
        .err(),
        Some(RegistryError::DuplicateTool {
            server: "fixture-composed".into(),
            tool: "shared".into()
        })
    );
}

#[test]
fn conflicting_server_description_is_refused() {
    assert_eq!(
        registry(vec![
            || ToolServer::new("fixture-composed", "First.", vec![noop("one")]),
            || ToolServer::new("fixture-composed", "Second.", vec![noop("two")]),
        ])
        .err(),
        Some(RegistryError::ConflictingServerDescription {
            server: "fixture-composed".into()
        })
    );
}

#[test]
fn invalid_descriptors_fail_startup() {
    // One server lists a tool name twice.
    assert_eq!(
        registry(vec![|| {
            ToolServer::new("gobby-dup", "A.", vec![noop("same"), noop("same")])
        }])
        .err(),
        Some(RegistryError::DuplicateTool {
            server: "gobby-dup".into(),
            tool: "same".into()
        })
    );

    // Public names must be non-empty and contain no whitespace or slashes.
    let bad_server: Vec<fn() -> ToolServer> =
        vec![|| ToolServer::new("", "Empty.", vec![noop("ok")]), || {
            ToolServer::new("gobby tasks", "Space.", vec![noop("ok")])
        }];
    for family in bad_server {
        assert!(
            matches!(
                registry(vec![family]).err(),
                Some(RegistryError::InvalidName { .. })
            ),
            "invalid server name accepted"
        );
    }
    let bad_tool: Vec<fn() -> ToolServer> = vec![
        || ToolServer::new("gobby-names", "Names.", vec![noop("")]),
        || ToolServer::new("gobby-names", "Names.", vec![noop("list tasks")]),
        || ToolServer::new("gobby-names", "Names.", vec![noop("list/tasks")]),
    ];
    for family in bad_tool {
        assert!(
            matches!(
                registry(vec![family]).err(),
                Some(RegistryError::InvalidName { .. })
            ),
            "invalid tool name accepted"
        );
    }

    // A request schema that exposes ToolContext.
    assert_eq!(
        registry(vec![|| {
            ToolServer::new(
                "gobby-leaky",
                "Leaky.",
                vec![ToolDefinition::new(
                    "leak",
                    "Leaks caller context.",
                    |_ctx: ToolContext, _req: LeakyRequest| async { Ok(Value::Null) },
                )],
            )
        }])
        .err(),
        Some(RegistryError::ContextInSchema {
            server: "gobby-leaky".into(),
            tool: "leak".into()
        })
    );

    // A valid descriptor still registers.
    assert!(
        registry(vec![|| ToolServer::new(
            "gobby-ok",
            "Ok.",
            vec![noop("list_tasks")]
        )])
        .is_ok()
    );
}

// Exposed tools: names that are data ------------------------------------

/// A server whose tools are named by data, beside a compiled tool.
struct Exposed(Vec<(String, Value)>);

impl ToolFamily for Exposed {
    fn server(&self) -> ToolServer {
        let mut tools = vec![list_tool()];
        for (name, schema) in &self.0 {
            tools.push(expose(name, schema.clone()).expect("an exposed tool"));
        }
        ToolServer::new("fixture-exposed", "Exposed.", tools)
    }
}

/// Answers with its caller's session and its arguments.
fn expose(name: &str, schema: Value) -> Result<ToolDefinition, RegistryError> {
    ToolDefinition::exposed(
        name.to_owned(),
        "Echo a message back.".to_owned(),
        schema,
        |ctx: ToolContext, arguments| async move {
            Ok(json!({"caller": ctx.session_id, "arguments": arguments}))
        },
    )
}

fn exposed_registry(tools: &[(&str, Value)]) -> Result<ToolRegistry, RegistryError> {
    let tools = tools
        .iter()
        .map(|(name, schema)| ((*name).to_owned(), schema.clone()))
        .collect();
    ToolRegistry::new(vec![Box::new(Exposed(tools))])
}

async fn call_exposed(
    registry: &ToolRegistry,
    tool: &str,
    arguments: Value,
) -> Result<Value, ToolError> {
    let context = ToolContext {
        session_id: Some("fixture-session".into()),
        ..ToolContext::default()
    };
    registry
        .call("fixture-exposed", tool, context, arguments)
        .await
}

#[tokio::test]
async fn an_exposed_name_is_found_only_as_written() {
    let object = json!({"type": "object"});
    // The bound counts characters, not bytes.
    let longest = format!("pipeline:{}", "é".repeat(128 - "pipeline:".len()));
    let written = [
        "pipeline:plain",
        "pipeline:two words",
        "pipeline:with/slash",
        "pipeline:nested:colon",
        "pipeline: padded ",
        longest.as_str(),
    ];
    let tools: Vec<_> = written.map(|name| (name, object.clone())).into();
    let registry = exposed_registry(&tools).expect("registry");

    let listed: Vec<_> = registry
        .tools("fixture-exposed")
        .map(|tool| tool.name().to_owned())
        .collect();
    assert_eq!(listed[0], "list");
    assert_eq!(listed[1..], written);
    for name in written {
        let reply = call_exposed(&registry, name, json!({"value": 7})).await;
        assert_eq!(
            reply.unwrap_or_else(|error| panic!("{name}: {error}")),
            json!({"caller": "fixture-session", "arguments": {"value": 7}}),
            "{name}"
        );
    }
    for other in [
        "pipeline:two",
        "pipeline:padded",
        "pipeline:with",
        "slash",
        "plain",
        "PIPELINE:plain",
    ] {
        let reply = call_exposed(&registry, other, json!({})).await;
        assert!(
            matches!(reply, Err(ToolError::UnknownTool { .. })),
            "{other}: {reply:?}"
        );
    }
}

#[test]
fn an_exposed_name_is_prefixed_bounded_and_free_of_control_characters() {
    let object = json!({"type": "object"});
    // Python lists a pipeline with an empty name under the bare prefix.
    for name in ["pipeline:usable", "pipeline:"] {
        assert!(expose(name, object.clone()).is_ok(), "{name}");
    }
    let too_long = format!("pipeline:{}", "x".repeat(129 - "pipeline:".len()));
    for name in [
        "",
        "usable",
        "Pipeline:usable",
        " pipeline:usable",
        "pipeline",
        "pipeline:line\nbreak",
        "pipeline:escape\u{1b}",
        "pipeline:next\u{85}line",
        too_long.as_str(),
    ] {
        assert_eq!(
            expose(name, object.clone()).err(),
            Some(RegistryError::InvalidName { name: name.into() }),
            "{name:?}"
        );
    }
}

/// Only the exposed constructor takes such names, and it takes each once.
#[test]
fn exposed_names_change_no_other_rule() {
    let object = json!({"type": "object"});
    assert_eq!(
        exposed_registry(&[
            ("pipeline:same name", object.clone()),
            ("pipeline:same name", object),
        ])
        .err(),
        Some(RegistryError::DuplicateTool {
            server: "fixture-exposed".into(),
            tool: "pipeline:same name".into()
        })
    );
    let compiled: [fn() -> ToolServer; 2] = [
        || ToolServer::new("fixture", "Fixture.", vec![noop("pipeline:two words")]),
        || {
            let definition = ToolDefinition::from_input_schema(
                "pipeline:with/slash",
                "Does nothing.",
                json!({"type": "object"}),
                |_, _| async { Ok(Value::Null) },
            );
            ToolServer::new("fixture", "Fixture.", vec![definition])
        },
    ];
    for family in compiled {
        assert!(matches!(
            registry(vec![family]).err(),
            Some(RegistryError::InvalidName { .. })
        ));
    }
}

/// An exposed tool's schema is published as given. Python checks a declared type only when
/// every type in it is one JSON has, and never checks a description or a default.
#[tokio::test]
async fn an_exposed_schema_is_published_whole_and_checked_as_python_does() {
    let schema = json!({
        "type": "object",
        "properties": {
            "count": {"type": "integer"},
            "either": {"type": ["integer", "null", "integer"], "default": null},
            "unknown": {"type": "synthetic"},
            "partly": {"type": ["integer", "synthetic"], "default": 1},
            "shaped": {"type": {"synthetic": true}, "default": 1},
            "none": {"type": [], "default": 1},
            "noted": {
                "type": "string",
                "description": 7,
                "default": {"title": "ToolContext"}
            },
        },
        "required": ["count", "unknown"],
    });
    let tool = "pipeline:typed";
    let registry = exposed_registry(&[(tool, schema.clone())]).expect("registry");
    let registered = registry.tool("fixture-exposed", tool).expect("exposed");
    assert_eq!(*registered.input_schema(), schema);
    assert_eq!(
        registered.definition_hash(),
        definition_hash("Echo a message back.", &schema)
    );

    let unchecked = json!({
        "count": 7, "either": null, "unknown": {"nested": 1}, "partly": "text",
        "shaped": "text", "none": "text", "noted": "text",
    });
    let reply = call_exposed(&registry, tool, unchecked.clone()).await;
    assert_eq!(reply.expect("a valid call")["arguments"], unchecked);
    for (case, arguments) in [
        ("wrong type", json!({"count": "7", "unknown": 1})),
        (
            "wrong type in a list",
            json!({"count": 7, "unknown": 1, "either": "7"}),
        ),
        (
            "wrong type beside a default",
            json!({"count": 7, "unknown": 1, "noted": 7}),
        ),
        ("missing", json!({"unknown": 1})),
        ("missing unknown type", json!({"count": 7})),
        ("no object", json!([7])),
    ] {
        let reply = call_exposed(&registry, tool, arguments).await;
        assert!(
            matches!(reply, Err(ToolError::InvalidArguments(_))),
            "{case}: {reply:?}"
        );
    }
}

/// The recorded Python hash of one definition holds however it is registered, and a compiled
/// tool's hash stays the same beside exposed tools.
#[test]
fn exposed_tools_leave_definition_hashes_alone() {
    let (_, description, schema, recorded) = python_vectors().swap_remove(1);
    let mixed = exposed_registry(&[("pipeline:hashed", schema)]).expect("registry");
    let exposed = mixed.tool("fixture-exposed", "pipeline:hashed").unwrap();
    assert_eq!(exposed.description(), description);
    assert_eq!(exposed.definition_hash(), recorded);

    let alone = registry(vec![|| {
        ToolServer::new("alone", "Alone.", vec![list_tool()])
    }])
    .expect("registry");
    assert_eq!(
        mixed
            .tool("fixture-exposed", "list")
            .unwrap()
            .canonical_json(),
        alone.tool("alone", "list").unwrap().canonical_json()
    );
}

#[test]
fn python_float_and_escape_boundaries() {
    use gobby_core::mcp::canonical_definition_json;
    use serde_json::json;

    assert_eq!(
        canonical_definition_json("\u{7f}", &json!([1e-5, 1e-7, 1e16, 1e15, -0.0])),
        r#"{"description":"\u007f","input_schema":[1e-05,1e-07,1e+16,1000000000000000.0,-0.0]}"#
    );
}

#[test]
fn output_schema_uses_serialized_fields() {
    use gobby_core::mcp::{ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
    use schemars::JsonSchema;
    use serde::Deserialize;

    #[derive(Deserialize, JsonSchema)]
    struct Request {}
    #[derive(JsonSchema, serde::Serialize)]
    struct Output {
        #[serde(skip_serializing)]
        _internal: String,
        #[serde(skip_deserializing)]
        visible: String,
    }
    struct Family;
    impl ToolFamily for Family {
        fn server(&self) -> ToolServer {
            ToolServer::new(
                "output",
                "Output",
                vec![
                    ToolDefinition::new("get", "Get", |_, _: Request| async {
                        Ok(serde_json::Value::Null)
                    })
                    .output_schema::<Output>(),
                ],
            )
        }
    }
    let registry = ToolRegistry::new(vec![Box::new(Family)]).unwrap();
    let schema = registry
        .tool("output", "get")
        .unwrap()
        .output_schema()
        .unwrap();
    assert!(schema["properties"].get("_internal").is_none());
    assert_eq!(schema["properties"]["visible"]["type"], "string");
}

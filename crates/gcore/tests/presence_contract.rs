use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_core::mcp::{
    RegistryError, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolRegistry, ToolServer,
};
use gobby_core::presence::Presence;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const SERVER: &str = "presence-specimen";
const TOOL: &str = "observe_field_presence";
const DESCRIPTION: &str = "Report field presence.";

fn fixture() -> serde_json::Result<Value> {
    serde_json::from_str(include_str!("fixtures/presence/python_schema.json"))
}

fn field_state<T>(value: Presence<T>) -> (&'static str, Option<T>) {
    match value {
        Presence::Absent => ("absent", None),
        Presence::Null => ("null", None),
        Presence::Value(value) => ("value", Some(value)),
    }
}

#[derive(Deserialize, Serialize)]
struct RestPatch {
    #[serde(default, skip_serializing_if = "Presence::is_absent")]
    x: Presence<i64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OptionalNodeRequest {
    #[serde(default, skip_serializing_if = "Presence::is_absent")]
    x: Presence<i64>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RequiredNodeRequest {
    #[serde(deserialize_with = "Option::deserialize")]
    x: Option<i64>,
}

fn assert_optional_wire<Dto>(
    fixture_key: &str,
    state: impl Fn(Dto) -> (&'static str, Option<i64>),
) -> Result<(), Box<dyn Error>>
where
    Dto: DeserializeOwned + Serialize,
{
    let captured = fixture()?;
    let mut failures = Vec::new();
    for expected in [("absent", None), ("null", None), ("value", Some(1))] {
        let input = captured[fixture_key][expected.0]
            .as_str()
            .ok_or("missing wire vector")?;
        let decoded = serde_json::from_str::<Dto>(input)?;
        let encoded = serde_json::to_string(&decoded)?;
        let actual = state(decoded);
        if actual != expected {
            failures.push(format!(
                "{input}: decoded {actual:?}, expected {expected:?}"
            ));
        }
        if encoded != input {
            failures.push(format!("{input}: encoded {encoded}, expected {input}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[test]
fn rest_optional_field_preserves_three_states_and_bytes() -> Result<(), Box<dyn Error>> {
    assert!(serde_json::from_str::<RestPatch>(r#"{"x":"1"}"#).is_err());
    assert_optional_wire("rest", |patch: RestPatch| field_state(patch.x))
}

#[test]
fn node_optional_field_preserves_three_states_and_bytes() -> Result<(), Box<dyn Error>> {
    for invalid in [r#"{"x":"1"}"#, r#"{"x":1,"extra":0}"#] {
        assert!(serde_json::from_str::<OptionalNodeRequest>(invalid).is_err());
    }
    assert_optional_wire("node", |request: OptionalNodeRequest| {
        field_state(request.x)
    })
}

#[test]
fn node_required_nullable_refuses_missing() -> Result<(), Box<dyn Error>> {
    for invalid in [r#"{"x":"1"}"#, r#"{"x":1,"extra":0}"#] {
        assert!(serde_json::from_str::<RequiredNodeRequest>(invalid).is_err());
    }
    for (input, expected) in [(r#"{"x":null}"#, None), (r#"{"x":1}"#, Some(1))] {
        let request = serde_json::from_str::<RequiredNodeRequest>(input)?;
        assert_eq!(request.x, expected);
        assert_eq!(serde_json::to_string(&request)?, input);
    }
    let missing = serde_json::from_str::<RequiredNodeRequest>("{}");
    assert!(
        matches!(&missing, Err(error) if error.to_string().contains("missing field `x`")),
        "{missing:?}"
    );
    Ok(())
}

#[derive(Debug, Deserialize)]
struct DefaultlessRequest {
    x: Presence<i64>,
}

#[test]
fn presence_field_without_default_refuses_missing_key() -> Result<(), Box<dyn Error>> {
    let null = serde_json::from_str::<DefaultlessRequest>(r#"{"x":null}"#)?;
    assert_eq!(defaultless_state(null), ("null", None));
    let value = serde_json::from_str::<DefaultlessRequest>(r#"{"x":1}"#)?;
    assert_eq!(defaultless_state(value), ("value", Some(1)));
    let missing = serde_json::from_str::<DefaultlessRequest>("{}");
    assert!(
        matches!(&missing, Err(error) if error.to_string().contains("missing field `x`")),
        "{missing:?}"
    );
    Ok(())
}

fn defaultless_state(request: DefaultlessRequest) -> (&'static str, Option<i64>) {
    field_state(request.x)
}

struct Specimen<F>(F);

impl<F: Fn() -> ToolServer + Send + Sync> ToolFamily for Specimen<F> {
    fn server(&self) -> ToolServer {
        (self.0)()
    }
}

fn counted_registry<Req>(
    observe: impl Fn(Req) -> Value + Send + Sync + Copy + 'static,
) -> Result<(ToolRegistry, Arc<AtomicUsize>), RegistryError>
where
    Req: DeserializeOwned + JsonSchema + Send + 'static,
{
    let calls = Arc::new(AtomicUsize::new(0));
    let handled = Arc::clone(&calls);
    let family = Specimen(move || {
        let handled = Arc::clone(&handled);
        let tool = ToolDefinition::new(TOOL, DESCRIPTION, move |_, request| {
            handled.fetch_add(1, Ordering::Relaxed);
            let result = observe(request);
            async move { Ok(result) }
        });
        ToolServer::new(SERVER, "Field presence specimen.", vec![tool])
    });
    Ok((ToolRegistry::new(vec![Box::new(family)])?, calls))
}

#[derive(Deserialize, JsonSchema)]
struct StringRequest {
    #[serde(default, skip_serializing_if = "Presence::is_absent")]
    x: Presence<String>,
}

#[derive(Deserialize, JsonSchema)]
struct IntegerRequest {
    #[serde(default, skip_serializing_if = "Presence::is_absent")]
    x: Presence<i64>,
}

#[derive(Deserialize, JsonSchema)]
struct ListRequest {
    #[serde(default, skip_serializing_if = "Presence::is_absent")]
    x: Presence<Vec<String>>,
}

#[tokio::test]
async fn mcp_dispatch_preserves_three_states() -> Result<(), Box<dyn Error>> {
    let (registry, calls) =
        counted_registry(|request: StringRequest| json!(field_state(request.x)))?;
    let rejected = registry
        .call(SERVER, TOOL, ToolContext::default(), json!({"x": 1}))
        .await;
    assert!(matches!(rejected, Err(ToolError::InvalidArguments(_))));
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    let mut failures = Vec::new();
    for (input, expected) in [
        (json!({}), json!(["absent", null])),
        (json!({"x": null}), json!(["null", null])),
        (json!({"x": "value"}), json!(["value", "value"])),
    ] {
        let actual = registry
            .call(SERVER, TOOL, ToolContext::default(), input.clone())
            .await?;
        if actual != expected {
            failures.push(format!(
                "{input}: handler returned {actual}, expected {expected}"
            ));
        }
    }
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[test]
fn mcp_schema_and_hash_match_explicit_python_nullable_descriptor() -> Result<(), Box<dyn Error>> {
    let captured = fixture()?;
    assert_eq!(captured["description"], DESCRIPTION);
    let inferred = &captured["inferred"];
    let explicit = &captured["explicit"];
    assert_eq!(
        inferred["schema"],
        json!({"type": "object", "properties": {"x": {"type": "string"}}, "required": []})
    );
    assert_eq!(
        inferred["check"]["null"],
        json!(["Invalid type for parameter 'x': expected string, got null"])
    );
    let (registry, _) = counted_registry(|request: StringRequest| json!(field_state(request.x)))?;
    for (key, input) in [
        ("absent", json!({})),
        ("null", json!({"x": null})),
        ("string", json!({"x": "value"})),
    ] {
        assert_eq!(explicit["check"][key], json!([]));
        assert!(registry.check(SERVER, TOOL, &input).is_ok(), "{input}");
    }
    assert!(
        explicit["check"]["integer"]
            .as_array()
            .is_some_and(|errors| !errors.is_empty())
    );
    assert!(matches!(
        registry.check(SERVER, TOOL, &json!({"x": 1})),
        Err(ToolError::InvalidArguments(_))
    ));
    let tool = registry.tool(SERVER, TOOL).ok_or("missing specimen tool")?;
    let native = (tool.input_schema(), json!(tool.definition_hash()));
    assert_ne!(native.0, &inferred["schema"]);
    assert_ne!(native.1, inferred["hash"]);
    assert_eq!(native, (&explicit["schema"], explicit["hash"].clone()));
    Ok(())
}

#[tokio::test]
async fn mcp_nullable_field_is_not_coerced() -> Result<(), Box<dyn Error>> {
    let captured = fixture()?;
    assert!(
        captured["explicit_nullable_integer"]["check"]["quoted_integer"]
            .as_array()
            .is_some_and(|errors| !errors.is_empty())
    );
    let (registry, calls) =
        counted_registry(|request: IntegerRequest| json!(field_state(request.x)))?;
    let rejected = registry
        .call(SERVER, TOOL, ToolContext::default(), json!({"x": "1"}))
        .await;
    assert!(matches!(rejected, Err(ToolError::InvalidArguments(_))));
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    Ok(())
}

#[test]
fn isolated_absent_is_a_serialize_error() {
    let serialized = serde_json::to_string(&Presence::<String>::Absent);
    assert!(serialized.is_err(), "{serialized:?}");
}

#[tokio::test]
async fn schema_preserves_nested_constraints() -> Result<(), Box<dyn Error>> {
    let (registry, calls) = counted_registry(|request: ListRequest| json!(field_state(request.x)))?;
    let invalid = json!({"x": ["value", 1]});
    assert!(matches!(
        registry.check(SERVER, TOOL, &invalid),
        Err(ToolError::InvalidArguments(_))
    ));
    let rejected = registry
        .call(SERVER, TOOL, ToolContext::default(), invalid)
        .await;
    assert!(matches!(rejected, Err(ToolError::InvalidArguments(_))));
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    Ok(())
}

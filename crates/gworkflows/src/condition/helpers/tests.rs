use std::future::ready;
use std::sync::Arc;

use serde_json::{Map, Value as Json};

use super::sessions::{NamedDefinition, Reads};
use super::{bind_with, call_session_helper};
use crate::condition::rule_queries::{
    AgentDefinitions, AgentRunRecord, DefinitionRecord, MessageRecord, QueryFuture, SessionQueries,
    SessionRecord,
};
use crate::condition::value::{Dict, Value};
use crate::condition::{Args, HelperError};

/// Answers no read: every case below decides before its first one.
struct NoReads;

fn refused<T: Send + 'static>() -> QueryFuture<'static, T> {
    Box::pin(ready(Err(HelperError::Seam)))
}

impl SessionQueries for NoReads {
    fn session<'a>(
        &'a mut self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>> {
        refused()
    }
    fn has_pending_messages<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, bool> {
        refused()
    }
    fn pending_message_count<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, u64> {
        refused()
    }
    fn role<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<Json>> {
        refused()
    }
    fn live_terminal<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        refused()
    }
    fn composer<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, String> {
        refused()
    }
    fn agent_run<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<AgentRunRecord>> {
        refused()
    }
    fn message<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<MessageRecord>> {
        refused()
    }
    fn project_context<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<Map<String, Json>>> {
        refused()
    }
    fn assigned_run_checkout<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        refused()
    }
    fn predecessor_folder_readable<'a>(
        &'a mut self,
        _: &'a str,
        _: &'a str,
    ) -> QueryFuture<'a, bool> {
        refused()
    }
}

impl AgentDefinitions for NoReads {
    fn session_definition<'a>(
        &'a mut self,
        _: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        refused()
    }
    fn named_definition<'a>(
        &'a mut self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> QueryFuture<'a, NamedDefinition> {
        refused()
    }
}

fn text(value: &str) -> Value {
    Value::Str(Arc::from(value))
}

fn args(positional: Vec<Value>, keywords: &[(&str, Value)]) -> Args {
    Args {
        positional,
        keywords: keywords
            .iter()
            .map(|(name, value)| (Arc::from(*name), value.clone()))
            .collect(),
    }
}

fn call(name: &str, args: &Args) -> Option<Result<Value, HelperError>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("current-thread runtime");
    let mut queries = NoReads;
    let mut reads = Reads::new(&mut queries);
    runtime.block_on(call_session_helper(&mut reads, name, args))
}

fn shown(result: Option<Result<Value, HelperError>>) -> Option<Result<String, HelperError>> {
    result.map(|answer| answer.map(|value| value.to_json().to_string()))
}

#[test]
fn optional_parameters_default_to_none_and_bind_by_keyword() {
    let params = &["caller_ref", "tool_name", "agent", "resume_session_id"];
    let [_, _, agent, resume] = bind_with(
        &args(vec![text("c"), text("t")], &[("agent", text("a"))]),
        params,
        3,
    )
    .expect("binds");
    assert_eq!(agent.to_json(), Json::from("a"));
    assert_eq!(resume.to_json(), Json::Null);
    for refused in [
        args(vec![text("c"), text("t")], &[]),
        args(vec![text("c"); 5], &[]),
        args(
            vec![text("c"), text("t"), text("a")],
            &[("target", text("x"))],
        ),
        args(
            vec![text("c"), text("t"), text("a")],
            &[("agent", text("x"))],
        ),
    ] {
        assert!(bind_with(&refused, params, 3).is_err());
    }
}

/// Each authority helper is dispatched under its Python name and parameters. These cases
/// decide before any read: an invalid caller raises where Python raises and is false or
/// `"none"` where Python answers.
#[test]
fn authority_helpers_dispatch_under_their_python_names() {
    let mut empty = Dict::new();
    empty
        .insert(text("result"), Value::Dict(Dict::new()))
        .expect("inserts");
    let cases = [
        (
            "operator_session",
            args(vec![text("not-a-uuid")], &[]),
            Ok("false"),
        ),
        (
            "network_override_allowed",
            args(vec![Value::None], &[]),
            Err(()),
        ),
        (
            "send_message_target_allowed",
            args(vec![Value::None; 3], &[]),
            Err(()),
        ),
        (
            "spawn_target_allowed",
            args(vec![Value::None; 3], &[]),
            Err(()),
        ),
        (
            "spawn_capabilities_allowed",
            args(vec![Value::None; 2], &[]),
            Err(()),
        ),
        (
            "spawner_admitted",
            args(vec![Value::None], &[("agent", Value::None)]),
            Err(()),
        ),
        (
            "session_refs_equal",
            args(vec![Value::None; 3], &[]),
            Ok("false"),
        ),
        (
            "session_composer_state",
            args(vec![Value::None; 2], &[]),
            Ok("\"none\""),
        ),
        (
            "seat_readiness_completed",
            args(vec![text(""), Value::Dict(empty)], &[]),
            Ok("false"),
        ),
    ];
    for (name, args, expected) in cases {
        let expected = expected
            .map(str::to_owned)
            .map_err(|()| HelperError::Exception);
        assert_eq!(shown(call(name, &args)), Some(expected), "{name}");
    }
    assert_eq!(
        shown(call("spawner_admitted", &args(vec![Value::None], &[]))),
        Some(Err(HelperError::Exception)),
        "a missing required parameter raises"
    );
}

fn response_match(response: &str, patterns: &[&str], regex: bool) -> Result<Value, HelperError> {
    let patterns = Value::List(patterns.iter().map(|pattern| text(pattern)).collect());
    super::assistant_response_matches_any(response, &args(vec![patterns, Value::Bool(regex)], &[]))
}

fn found(fragment: &str) -> Result<String, HelperError> {
    Ok(text(fragment).to_json().to_string())
}

/// D33: the whole response is scanned. Python scans its first 8,000 characters.
#[test]
fn pattern_after_8000_chars_matches_on_long_prose() {
    let response = format!(
        "{}Speed matters, not polish here. This is not slow, but steady.",
        "Plain words fill this sentence. ".repeat(6_250)
    );
    let [_, second, third] = super::assistant_response::CONTRASTIVE_PATTERNS;
    let as_json =
        |result: Result<Value, HelperError>| result.map(|value| value.to_json().to_string());
    assert_eq!(
        as_json(response_match(&response, &["steady"], false)),
        found("steady")
    );
    assert_eq!(
        as_json(response_match(&response, &[second], true)),
        found("not slow, but steady")
    );
    assert_eq!(
        as_json(response_match(&response, &[third], true)),
        found("Speed matters, not polish here")
    );
}

/// One helper call is bounded by one capped backtracking find plus linear scans; a find past
/// the cap raises rather than running on. The evaluator checks no deadline of its own.
#[test]
fn contrastive_find_at_the_cap_fits_the_deadline() {
    let response = "a ".repeat(500_000);
    let started = std::time::Instant::now();
    let answer = response_match(
        &response,
        &super::assistant_response::CONTRASTIVE_PATTERNS,
        true,
    );
    let elapsed = started.elapsed();
    eprintln!("contrastive find at the cap: {elapsed:?}");
    assert!(matches!(answer, Err(HelperError::Exception)), "{answer:?}");
    assert!(elapsed < std::time::Duration::from_secs(15), "{elapsed:?}");
}

/// Each fixed contrastive pattern runs once per call, however often the definition repeats it.
#[test]
fn repeated_contrastive_patterns_run_once() {
    let response = "a ".repeat(4_000);
    let third = super::assistant_response::CONTRASTIVE_PATTERNS[2];
    let started = std::time::Instant::now();
    let answer = response_match(&response, &[third; 1_000], true);
    let elapsed = started.elapsed();
    assert!(matches!(answer, Ok(Value::None)), "{answer:?}");
    assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
}

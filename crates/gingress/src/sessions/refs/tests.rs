use std::sync::Mutex;
use std::task::{Context, Poll, Waker};

use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::*;

const OWN: &str = "21000000-0000-4000-8000-0000000000a1";
const FOREIGN: &str = "21000000-0000-4000-8000-0000000000a2";
const PROJECT: &str = "21000000-0000-4000-8000-0000000000a3";
const CALL: &str = "mcp__gobby__call_tool";

fn event(kind: HookEventType, tool: Value, tool_input: Value) -> HookEvent {
    HookEvent {
        event_type: kind,
        session_id: "provider".into(),
        source: SessionSource::Claude,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        machine_id: None,
        cwd: None,
        data: [
            ("tool_name".into(), tool),
            ("tool_input".into(), tool_input),
        ]
        .into_iter()
        .collect(),
        metadata: [("_platform_session_id".into(), json!(FOREIGN))]
            .into_iter()
            .collect(),
        project_id: Some(PROJECT.into()),
        user_id: None,
        task_id: None,
        workflow_id: None,
        lifecycle: Default::default(),
    }
}

fn ready<T>(mut future: BoxFut<'_, T>) -> T {
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("scripted ref owner unexpectedly pending"),
    }
}

#[derive(Default)]
struct Resolver(Mutex<Vec<(String, Option<String>)>>);

impl SessionRefResolver for Resolver {
    fn resolve<'a>(
        &'a self,
        reference: &'a str,
        project_id: Option<&'a str>,
        _usage: RefUsage,
    ) -> BoxFut<'a, Result<String, RefResolutionError>> {
        self.0
            .lock()
            .unwrap()
            .push((reference.into(), project_id.map(str::to_owned)));
        Box::pin(async move {
            match reference {
                "#1" | "1" | OWN => Ok(OWN.into()),
                "#2" | "other#2" | FOREIGN => Ok(FOREIGN.into()),
                "unavailable" => Err(RefResolutionError::Unavailable),
                _ => Err(RefResolutionError::NotResolved),
            }
        })
    }
}

fn refused(repr: &str) -> Option<String> {
    Some(format!(
        "session_id {repr} does not name this session ({OWN}). A session may originate Gobby MCP calls only as itself: pass your own session_id or omit it, and name another session only inside arguments."
    ))
}

#[test]
fn foreign_originator_blocks_before_rules() {
    let canonical_foreign = format!("'{FOREIGN}'");
    let cases = [
        (
            "own alias",
            json!({"session_id":"#1"}),
            Some(OWN),
            json!({"session_id":OWN}),
            None,
            vec!["#1"],
        ),
        (
            "numeric own alias",
            json!({"session_id":"1"}),
            Some(OWN),
            json!({"session_id":OWN}),
            None,
            vec!["1"],
        ),
        (
            "trimmed own alias",
            json!({"session_id":" #1 "}),
            Some(OWN),
            json!({"session_id":" #1 "}),
            None,
            vec!["#1"],
        ),
        (
            "foreign UUID",
            json!({"session_id":FOREIGN}),
            Some(OWN),
            json!({"session_id":FOREIGN}),
            refused(&canonical_foreign),
            vec![FOREIGN],
        ),
        (
            "foreign alias",
            json!({"session_id":"#2"}),
            Some(OWN),
            json!({"session_id":FOREIGN}),
            refused(&canonical_foreign),
            vec!["#2", FOREIGN],
        ),
        (
            "project-qualified foreign",
            json!({"session_id":"other#2"}),
            Some(OWN),
            json!({"session_id":FOREIGN}),
            refused(&canonical_foreign),
            vec!["other#2", FOREIGN],
        ),
        (
            "unresolved alias",
            json!({"session_id":"#9"}),
            Some(OWN),
            json!({"session_id":"#9"}),
            refused("'#9'"),
            vec!["#9", "#9"],
        ),
        (
            "unavailable",
            json!({"session_id":"unavailable"}),
            Some(OWN),
            json!({"session_id":"unavailable"}),
            refused("'unavailable'"),
            vec!["unavailable"],
        ),
        (
            "unresolved quote",
            json!({"session_id":"can't"}),
            Some(OWN),
            json!({"session_id":"can't"}),
            refused("\"can't\""),
            vec!["can't"],
        ),
        (
            "nested target",
            json!({"session_id":"#1","arguments":{"session_id":"#2","other":7}}),
            Some(OWN),
            json!({"session_id":OWN,"arguments":{"session_id":FOREIGN,"other":7}}),
            None,
            vec!["#1", "#2"],
        ),
        (
            "only nested target",
            json!({"arguments":{"session_id":"#2"}}),
            Some(OWN),
            json!({"arguments":{"session_id":FOREIGN}}),
            None,
            vec!["#2"],
        ),
        (
            "no own but normalize",
            json!({"session_id":"#1"}),
            None,
            json!({"session_id":OWN}),
            None,
            vec!["#1"],
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (name, input, own, output, reason, calls) in cases {
        let mut event = event(HookEventType::BeforeTool, json!(CALL), input);
        let resolver = Resolver::default();
        let refusal = ready(prepare_session_refs(&mut event, own, Some(&resolver)));
        actual.push((
            name,
            refusal,
            event.data.remove("tool_input"),
            resolver.0.into_inner().unwrap(),
        ));
        expected.push((
            name,
            reason,
            Some(output),
            calls
                .into_iter()
                .map(|reference| (reference.to_owned(), Some(PROJECT.to_owned())))
                .collect::<Vec<_>>(),
        ));
    }
    assert_eq!(actual, expected);
}

#[test]
fn originator_exemptions_avoid_resolution() {
    let cases = [
        (
            "not before tool",
            HookEventType::AfterTool,
            json!(CALL),
            json!({"session_id":"#2"}),
            Some(OWN),
            true,
        ),
        (
            "other server",
            HookEventType::BeforeTool,
            json!("mcp__other__call_tool"),
            json!({"session_id":"#2"}),
            Some(OWN),
            true,
        ),
        (
            "set variable target",
            HookEventType::BeforeTool,
            json!("mcp__gobby__set_variable"),
            json!({"session_id":"#2"}),
            Some(OWN),
            true,
        ),
        (
            "get variable target",
            HookEventType::BeforeTool,
            json!("mcp__gobby__get_variable"),
            json!({"session_id":"#2"}),
            Some(OWN),
            true,
        ),
        (
            "nonstring tool",
            HookEventType::BeforeTool,
            json!(42),
            json!({"session_id":"#2"}),
            Some(OWN),
            true,
        ),
        (
            "nondict input",
            HookEventType::BeforeTool,
            json!(CALL),
            json!(["#2"]),
            Some(OWN),
            true,
        ),
        (
            "blank",
            HookEventType::BeforeTool,
            json!(CALL),
            json!({"session_id":"  "}),
            Some(OWN),
            true,
        ),
        (
            "absent ref",
            HookEventType::BeforeTool,
            json!(CALL),
            json!({"tool_name":"target"}),
            Some(OWN),
            true,
        ),
        (
            "nonstring ref",
            HookEventType::BeforeTool,
            json!(CALL),
            json!({"session_id":42}),
            Some(OWN),
            true,
        ),
        (
            "own UUID",
            HookEventType::BeforeTool,
            json!(CALL),
            json!({"session_id":OWN}),
            Some(OWN),
            true,
        ),
        (
            "no own",
            HookEventType::BeforeTool,
            json!(CALL),
            json!({"session_id":FOREIGN}),
            None,
            true,
        ),
        (
            "no resolver",
            HookEventType::BeforeTool,
            json!(CALL),
            json!({"session_id":"#2"}),
            Some(OWN),
            false,
        ),
        (
            "nested in non-wrapper",
            HookEventType::BeforeTool,
            json!("mcp__gobby__other"),
            json!({"arguments":{"session_id":"#2"}}),
            Some(OWN),
            true,
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (name, kind, tool, input, own, has_resolver) in cases {
        let mut event = event(kind, tool, input.clone());
        let resolver = Resolver::default();
        let port: Option<&dyn SessionRefResolver> = has_resolver.then_some(&resolver);
        let refusal = ready(prepare_session_refs(&mut event, own, port));
        actual.push((
            name,
            refusal,
            event.data.remove("tool_input"),
            resolver.0.into_inner().unwrap(),
        ));
        expected.push((name, None, Some(input), vec![]));
    }
    assert_eq!(actual, expected);
}

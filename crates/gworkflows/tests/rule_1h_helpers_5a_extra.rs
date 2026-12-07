use std::collections::VecDeque;

use serde_json::{Value, json};

const CALLER: &str = "11111111-1111-4111-8111-111111111111";
const PARENT: &str = "22222222-2222-4222-8222-222222222222";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";
const RUN: &str = "44444444-4444-4444-8444-444444444444";
const TARGET_PROJECT: &str = "55555555-5555-4555-8555-555555555555";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Unavailable,
    Invalid,
    FallbackDepth,
    ReadError,
}

type Outcome = Result<Value, Failure>;
type Read = (&'static str, Value, Outcome);
type Seam<'a> = &'a mut dyn FnMut(&str, Value) -> Outcome;

#[path = "rule_1h_support/helpers_5a_v2.rs"]
mod native;

fn check(helper: &str, input: Value, reads: impl IntoIterator<Item = Read>, expected: bool) {
    let mut remaining: VecDeque<_> = reads.into_iter().collect();
    let mut unexpected = Vec::new();
    let mut seam = |kind: &str, args: Value| match remaining.pop_front() {
        Some((name, expected_args, reply)) if kind == name && args == expected_args => reply,
        other => {
            unexpected.push((kind.to_owned(), args, other));
            Err(Failure::Unavailable)
        }
    };
    let actual = native::run(helper, input.clone(), &mut seam);
    assert_eq!(actual, Ok(json!(expected)), "{helper} {input}");
    assert!(
        unexpected.is_empty(),
        "{helper}: unexpected reads {unexpected:?}"
    );
    assert!(remaining.is_empty(), "{helper}: unused reads {remaining:?}");
}

fn read(kind: &'static str, args: Value, reply: Value) -> Read {
    (kind, args, Ok(reply))
}

fn session(id: &str, project: &str, spawned: bool) -> Read {
    read(
        "session",
        json!({"ref": id, "project_id": null}),
        json!({
            "id": id, "project_id": project, "source": "synthetic",
            "agent_depth": if spawned { 1 } else { 0 },
            "agent_run_id": spawned.then_some(RUN),
            "parent_id": spawned.then_some(PARENT),
        }),
    )
}

fn definition(name: &str, capabilities: Value, scope: Value) -> Value {
    json!({
        "name": name, "enabled": true, "capabilities": capabilities,
        "spawnable_agents": scope, "spawner_capabilities": [], "fallback_agent": null,
    })
}

fn named(name: &str, project: &str, body: Value) -> Read {
    read(
        "named_definition",
        json!({"name": name, "project_id": project}),
        body,
    )
}

fn stored(body: Value) -> Read {
    read("session_definition", json!({"session_id": CALLER}), body)
}

#[test]
fn spawned_session_has_no_operator_exemption() {
    // condition_helpers_sessions.py:518-528; agent_resolver.py:68-70.
    check(
        "operator_session",
        json!({"caller": CALLER}),
        [
            session(CALLER, PROJECT, true),
            read("role", json!({"session_id": CALLER}), Value::Null),
        ],
        false,
    );
}

#[test]
fn spawned_caller_uses_its_registered_agent_scope() {
    // condition_helpers_sessions.py:360-407; normal stored run and finite scope.
    for (target, expected) in [("synthetic-ruby", true), ("synthetic-amber", false)] {
        check(
            "spawn_target_allowed",
            json!({"caller": CALLER, "tool_name": "spawn_agent", "agent": target}),
            [
                session(CALLER, PROJECT, true),
                read(
                    "agent_run",
                    json!({"run_id": RUN}),
                    json!({"agent_name": "synthetic-quartz", "child_session_id": CALLER}),
                ),
                named(
                    "synthetic-quartz",
                    PROJECT,
                    definition("synthetic-quartz", json!([]), json!(["synthetic-ruby"])),
                ),
            ],
            expected,
        );
    }
}

#[test]
fn explicit_project_and_parent_resolve_the_target_catalog() {
    // condition_helpers_spawn.py:24-54,69-173. Only synthetic query records.
    for helper in ["spawner_admitted", "spawn_capabilities_allowed"] {
        for project_context in [json!({"id": TARGET_PROJECT}), Value::Null] {
            let mut reads = vec![
                session(CALLER, PROJECT, false),
                stored(definition(
                    "synthetic-quartz",
                    json!(["quartz.read"]),
                    json!(["*"]),
                )),
                read(
                    "project_context",
                    json!({"path": "/synthetic/catalog"}),
                    project_context.clone(),
                ),
            ];
            if project_context.is_null() {
                reads.push(session(PARENT, TARGET_PROJECT, false));
            }
            let mut target = definition("synthetic-ruby", json!(["quartz.read"]), json!([]));
            target["spawner_capabilities"] = json!(["quartz.read"]);
            reads.push(named("synthetic-ruby", TARGET_PROJECT, target));
            check(
                helper,
                json!({
                    "caller": CALLER, "agent": "synthetic-ruby",
                    "project_path": "/synthetic/catalog", "parent_session_id": PARENT,
                }),
                reads,
                true,
            );
        }
    }
}

#[test]
fn explicit_authority_does_not_remove_target_admission_requirement() {
    // condition_helpers_spawn.py:98-127: every hop must admit the caller.
    let caller = definition("synthetic-quartz", json!(["quartz.launch"]), json!(["*"]));
    let mut target = definition("synthetic-ruby", json!([]), json!([]));
    target["spawner_capabilities"] = json!(["ruby.read"]);
    check(
        "spawn_capabilities_allowed",
        json!({"caller": CALLER, "agent": "synthetic-ruby", "authority_capability": "quartz.launch"}),
        [
            session(CALLER, PROJECT, false),
            stored(caller),
            named("synthetic-ruby", PROJECT, target),
        ],
        false,
    );
}

#[test]
fn disabled_definition_retains_its_admission_requirement() {
    // condition_helpers_spawn.py:57-66,130-173: admission reads stored hop requirements.
    let caller = definition("synthetic-quartz", json!(["quartz.read"]), json!(["*"]));
    let mut target = definition("synthetic-ruby", json!([]), json!([]));
    target["enabled"] = json!(false);
    target["spawner_capabilities"] = json!(["ruby.read"]);
    check(
        "spawner_admitted",
        json!({"caller": CALLER, "agent": "synthetic-ruby"}),
        [
            session(CALLER, PROJECT, false),
            stored(caller),
            named("synthetic-ruby", PROJECT, target),
        ],
        false,
    );
}

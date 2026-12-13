use std::collections::VecDeque;

use gobby_workflows::condition::helpers::call_session_helper;
use gobby_workflows::condition::helpers::sessions::Reads;
use gobby_workflows::condition::value::{Value as Native, call_method};
use gobby_workflows::condition::{Args, HelperError};
use serde_json::{Value, json};

const CALLER: &str = "11111111-1111-4111-8111-111111111111";
const TARGET: &str = "22222222-2222-4222-8222-222222222222";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";
const OTHER: &str = "66666666-6666-4666-8666-666666666666";
const RUN: &str = "44444444-4444-4444-8444-444444444444";
const MESSAGE: &str = "55555555-5555-4555-8555-555555555555";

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

// Green binds to the production helper and typed query adapters. The stub never
// returns a fixture reply as a result and never dispatches a real query.
#[path = "rule_1h_support/helpers_5a_v2.rs"]
mod native;

fn run(helper: &str, input: Value, seam: Seam<'_>) -> Outcome {
    native::run(helper, input, seam)
}

fn check(helper: &str, input: Value, reads: impl IntoIterator<Item = Read>, expected: Outcome) {
    let mut remaining: VecDeque<_> = reads.into_iter().collect();
    let mut unexpected = Vec::new();
    let mut seam = |kind: &str, args: Value| match remaining.pop_front() {
        Some((name, expected_args, reply)) if kind == name && args == expected_args => reply,
        other => {
            unexpected.push((kind.to_owned(), args, other));
            Err(Failure::Unavailable)
        }
    };
    let actual = run(helper, input.clone(), &mut seam);
    assert_eq!(actual, expected, "{helper} {input}");
    assert!(
        unexpected.is_empty(),
        "{helper}: unexpected reads {unexpected:?}"
    );
    assert!(remaining.is_empty(), "{helper}: unused reads {remaining:?}");
}

fn read(kind: &'static str, args: Value, reply: Value) -> Read {
    (kind, args, Ok(reply))
}

fn root(id: &str) -> Value {
    json!({
        "id": id, "project_id": PROJECT, "source": "synthetic",
        "agent_depth": 0, "agent_run_id": null, "parent_id": null,
    })
}

fn spawned() -> Value {
    json!({
        "id": CALLER, "project_id": PROJECT, "source": "synthetic",
        "agent_depth": 1, "agent_run_id": RUN, "parent_id": TARGET,
    })
}

fn session(reference: &str, project: Option<&str>, record: Value) -> Read {
    read(
        "session",
        json!({"ref": reference, "project_id": project}),
        record,
    )
}

fn role(value: Value) -> Read {
    read("role", json!({"session_id": CALLER}), value)
}

fn session_definition(body: Value) -> Read {
    read("session_definition", json!({"session_id": CALLER}), body)
}

fn named_definition(name: &str, body: Value) -> Read {
    read(
        "named_definition",
        json!({"name": name, "project_id": PROJECT}),
        body,
    )
}

fn definition(name: &str, capabilities: Value, scope: Value, fallback: Option<&str>) -> Value {
    json!({
        "name": name, "enabled": true, "capabilities": capabilities,
        "spawnable_agents": scope, "spawner_capabilities": [], "fallback_agent": fallback,
    })
}

fn membership_values() -> [Native; 4] {
    let mapping = Native::from_json(&json!({"capability": "quartz.read"})).expect("test mapping");
    [
        Native::Tuple(vec![Native::List(vec![])]),
        call_method(&mapping, "values", vec![]).expect("dict values view"),
        Native::List(vec![]),
        Native::None,
    ]
}

async fn bound_bool(
    helper: &str,
    positional: Vec<Native>,
    seam: Seam<'_>,
) -> Result<bool, HelperError> {
    let mut queries = native::Scripted { seam };
    let mut reads = Reads::new(&mut queries);
    let result = call_session_helper(
        &mut reads,
        helper,
        &Args {
            positional,
            ..Args::default()
        },
    )
    .await
    .expect("bound session helper");
    result.map(|value| match value {
        Native::Bool(value) => value,
        _ => panic!("{helper} returned a non-boolean value: {value:?}"),
    })
}

#[tokio::test]
async fn delivery_membership_hashes_only_truthy_names() {
    let mut outcomes = Vec::new();
    for name in membership_values() {
        outcomes.push(
            bound_bool("is_message_delivery_tool", vec![name], &mut |kind, _| {
                panic!("delivery membership attempted a {kind} read")
            })
            .await,
        );
    }
    // Tuple containing a list, dict values view, empty list, and None, in that order.
    assert_eq!(
        outcomes,
        [Err(HelperError::Exception), Ok(false), Ok(false), Ok(false)]
    );
}

#[tokio::test]
async fn launch_authority_membership_hashes_every_value_except_none() {
    let fixture = [
        session(CALLER, None, root(CALLER)),
        session_definition(definition(
            "quartz-caller",
            json!(["quartz.read"]),
            json!(["*"]),
            None,
        )),
        named_definition(
            "quartz",
            definition("quartz", json!(["quartz.read"]), json!([]), None),
        ),
    ];
    let mut outcomes = Vec::new();
    for authority in membership_values() {
        let mut pending = fixture.iter();
        let mut seam = |kind: &str, input: Value| {
            let (expected_kind, expected_input, answer) = pending.next().expect("scripted read");
            assert_eq!(kind, *expected_kind);
            assert_eq!(&input, expected_input);
            answer.clone()
        };
        outcomes.push(
            bound_bool(
                "spawn_capabilities_allowed",
                vec![
                    Native::Str(CALLER.into()),
                    Native::Str("quartz".into()),
                    Native::None,
                    Native::None,
                    authority,
                ],
                &mut seam,
            )
            .await,
        );
    }
    // The empty list is unhashable even though it is falsy. A miss uses containment.
    assert_eq!(
        outcomes,
        [
            Err(HelperError::Exception),
            Ok(true),
            Err(HelperError::Exception),
            Ok(true)
        ]
    );
}

#[test]
fn message_target_modes_follow_the_stored_definition() {
    // condition_helpers_sessions.py:131-156; omitted mode is parent.
    check(
        "send_message_target_allowed",
        json!({"caller": CALLER, "agent_type": null, "target": "project"}),
        [session(CALLER, None, root(CALLER))],
        Ok(json!(true)),
    );
    let body = json!({"name": "quartz", "enabled": true, "send_message_targets": ["parent"]});
    for (target, permitted) in [
        (None, true),
        (Some("parent"), true),
        (Some("session"), false),
    ] {
        check(
            "send_message_target_allowed",
            json!({"caller": CALLER, "agent_type": "quartz", "target": target}),
            [
                session(CALLER, None, spawned()),
                named_definition("quartz", body.clone()),
            ],
            Ok(json!(permitted)),
        );
    }
    check(
        "send_message_target_allowed",
        json!({"caller": CALLER, "agent_type": "quartz", "target": "parent"}),
        [
            session(CALLER, None, spawned()),
            named_definition("quartz", Value::Null),
        ],
        Err(Failure::Invalid),
    );
}

#[test]
fn reference_equality_resolves_in_the_callers_project() {
    // condition_helpers_sessions.py:42-59.
    for (right, same) in [(TARGET, true), (OTHER, false)] {
        let mut reads = vec![
            session(CALLER, None, root(CALLER)),
            session("#42", Some(PROJECT), root(TARGET)),
        ];
        // Alias resolution also memoizes its canonical id for this delivery.
        if right != TARGET {
            reads.push(session(right, Some(PROJECT), root(right)));
        }
        check(
            "session_refs_equal",
            json!({"caller": CALLER, "left": "#42", "right": right}),
            reads,
            Ok(json!(same)),
        );
    }
    check(
        "session_refs_equal",
        json!({"caller": CALLER, "left": "#42", "right": TARGET}),
        [
            session(CALLER, None, root(CALLER)),
            session("#42", Some(PROJECT), Value::Null),
        ],
        Ok(json!(false)),
    );
}

#[test]
fn composer_state_reports_each_ledger_state_and_no_terminal() {
    // condition_helpers_sessions.py:62-87.
    for state in ["empty", "draft", "held", "unknown"] {
        check(
            "session_composer_state",
            json!({"caller": CALLER, "target": "#42"}),
            [
                session(CALLER, None, root(CALLER)),
                session("#42", Some(PROJECT), root(TARGET)),
                read(
                    "live_terminal",
                    json!({"session_id": TARGET}),
                    json!("synthetic-tty"),
                ),
                read(
                    "composer",
                    json!({"terminal_id": "synthetic-tty"}),
                    json!(state),
                ),
            ],
            Ok(json!(state)),
        );
    }
    check(
        "session_composer_state",
        json!({"caller": CALLER, "target": "#42"}),
        [
            session(CALLER, None, root(CALLER)),
            session("#42", Some(PROJECT), root(TARGET)),
            read("live_terminal", json!({"session_id": TARGET}), Value::Null),
        ],
        Ok(json!("none")),
    );
}

#[test]
fn operator_identity_depends_on_root_and_stored_role() {
    // condition_helpers_sessions.py:518-528; agent_resolver.py:68-70.
    for (record, stored_role, allowed) in [
        (root(CALLER), Value::Null, true),
        (root(CALLER), json!("quartz"), false),
        (spawned(), Value::Null, false),
    ] {
        check(
            "operator_session",
            json!({"caller": CALLER}),
            [session(CALLER, None, record), role(stored_role)],
            Ok(json!(allowed)),
        );
    }
    check(
        "operator_session",
        json!({"caller": "synthetic-invalid"}),
        [],
        Ok(json!(false)),
    );
}

// The host reads the role in scope. A session that left the scope after its own read has no
// role row, which must not pass for a terminal without a role.
fn role_out_of_scope() -> Read {
    role(json!({"unavailable": true}))
}

#[test]
fn operator_identity_is_refused_when_the_role_read_finds_no_session() {
    check(
        "operator_session",
        json!({"caller": CALLER}),
        [session(CALLER, None, root(CALLER)), role_out_of_scope()],
        Ok(json!(false)),
    );
}

#[test]
fn network_override_is_refused_when_the_role_read_finds_no_session() {
    check(
        "network_override_allowed",
        json!({"caller": CALLER}),
        [session(CALLER, None, root(CALLER)), role_out_of_scope()],
        Ok(json!(false)),
    );
}

#[test]
fn spawn_target_is_refused_when_the_role_read_finds_no_session() {
    check(
        "spawn_target_allowed",
        json!({"caller": CALLER, "tool_name": "spawn_agent", "agent": "quartz"}),
        [
            session(CALLER, None, root(CALLER)),
            role_out_of_scope(),
            session_definition(Value::Null),
        ],
        Ok(json!(false)),
    );
}

#[test]
fn spawn_target_uses_finite_named_scope() {
    // condition_helpers_sessions.py:360-407; agent_models.py:420-422.
    let caller_definition = definition("quartz-caller", json!([]), json!(["quartz"]), None);
    for (target, allowed) in [("quartz", true), ("synthetic-ruby", false)] {
        check(
            "spawn_target_allowed",
            json!({"caller": CALLER, "tool_name": "spawn_agent", "agent": target}),
            [
                session(CALLER, None, root(CALLER)),
                role(json!("quartz-caller")),
                session_definition(caller_definition.clone()),
            ],
            Ok(json!(allowed)),
        );
    }
}

fn fallback_reads(hops: usize) -> impl Iterator<Item = Read> {
    // Each of the six permitted definitions is queried, never a seventh one.
    (0..=5).map(move |index| {
        let name = format!("quartz-{index}");
        let next = (index < hops).then(|| format!("quartz-{}", index + 1));
        named_definition(
            &name,
            definition(&name, json!([]), json!([]), next.as_deref()),
        )
    })
}

#[test]
fn fallback_walk_allows_five_hops_and_refuses_six() {
    // condition_helpers_sessions.py:160-184; condition_helpers_spawn.py:110-127,160-173.
    let caller_definition = definition("quartz-caller", json!([]), json!(["*"]), None);
    for hops in [5, 6] {
        let mut scope_reads = vec![
            session(CALLER, None, root(CALLER)),
            role(json!("quartz-caller")),
            session_definition(caller_definition.clone()),
        ];
        scope_reads.extend(fallback_reads(hops));
        check(
            "spawn_target_allowed",
            json!({
                "caller": CALLER, "tool_name": "spawn_agent", "agent": "quartz-0",
                "target_project_id": PROJECT,
            }),
            scope_reads,
            if hops == 5 {
                Ok(json!(true))
            } else {
                Err(Failure::FallbackDepth)
            },
        );
        for helper in ["spawner_admitted", "spawn_capabilities_allowed"] {
            let mut reads = vec![
                session(CALLER, None, root(CALLER)),
                session_definition(caller_definition.clone()),
            ];
            reads.extend(fallback_reads(hops));
            check(
                helper,
                json!({"caller": CALLER, "agent": "quartz-0"}),
                reads,
                Ok(json!(hops == 5)),
            );
        }
    }
}

#[test]
fn capability_comparison_requires_containment_for_unbounded_scope() {
    // condition_helpers_spawn.py:69-127; agent_models.py:37-51,424-433.
    let caller = definition("quartz-caller", json!(["quartz.read"]), json!(["*"]), None);
    for (caps, enabled, allowed) in [
        (json!(["quartz.read"]), true, true),
        (json!(["quartz.write"]), true, false),
        (json!(["quartz.read"]), false, false),
    ] {
        // Installed disabled definitions are absent at the query boundary.
        let target = if enabled {
            definition("quartz", caps, json!([]), None)
        } else {
            Value::Null
        };
        check(
            "spawn_capabilities_allowed",
            json!({"caller": CALLER, "agent": "quartz"}),
            [
                session(CALLER, None, root(CALLER)),
                session_definition(caller.clone()),
                named_definition("quartz", target),
            ],
            Ok(json!(allowed)),
        );
    }
}

#[test]
fn spawner_admission_uses_the_targets_declared_capabilities() {
    // condition_helpers_spawn.py:130-173; agent_models.py:424-429.
    let caller = definition(
        "quartz-caller",
        json!(["quartz.read"]),
        json!(["quartz"]),
        None,
    );
    for (required, allowed) in [
        (json!(["quartz.read"]), true),
        (json!(["quartz.write"]), false),
    ] {
        let mut target = definition("quartz", json!([]), json!([]), None);
        target["spawner_capabilities"] = required;
        check(
            "spawner_admitted",
            json!({"caller": CALLER, "agent": "quartz"}),
            [
                session(CALLER, None, root(CALLER)),
                session_definition(caller.clone()),
                named_definition("quartz", target),
            ],
            Ok(json!(allowed)),
        );
    }
    // No resolved target means no declared admission restriction.
    check(
        "spawner_admitted",
        json!({"caller": CALLER, "agent": "quartz"}),
        [
            session(CALLER, None, root(CALLER)),
            session_definition(caller),
            named_definition("quartz", Value::Null),
        ],
        Ok(json!(true)),
    );
}

#[test]
fn network_override_uses_operator_or_stored_capability() {
    // condition_helpers_sessions.py:410-428; agent_resolver.py:73-82.
    check(
        "network_override_allowed",
        json!({"caller": CALLER}),
        [session(CALLER, None, root(CALLER)), role(Value::Null)],
        Ok(json!(true)),
    );
    for (caps, allowed) in [
        (json!(["override_spawn_network"]), true),
        (json!([]), false),
    ] {
        let caller = definition("quartz-caller", caps, json!([]), None);
        check(
            "network_override_allowed",
            json!({"caller": CALLER}),
            [
                session(CALLER, None, root(CALLER)),
                role(json!("quartz-caller")),
                session_definition(caller),
            ],
            Ok(json!(allowed)),
        );
    }
}

#[test]
fn workspace_reads_include_own_epic_and_project_readme_only() {
    // condition_helpers_sessions.py:435-515; workspace_read_targets.py:626-683.
    let root = "/synthetic/workspaces";
    let own = "/synthetic/workspaces/synthetic-project/quartz/session-one";
    let epic = "/synthetic/workspaces/synthetic-project/quartz/epic-one";
    for (path, violation) in [
        (
            "/synthetic/workspaces/synthetic-project/quartz/session-one/note.md",
            false,
        ),
        (
            "/synthetic/workspaces/synthetic-project/quartz/epic-one/note.md",
            false,
        ),
        ("/synthetic/workspaces/synthetic-project/README.md", false),
        (
            "/synthetic/workspaces/synthetic-other/quartz/session-two/note.md",
            true,
        ),
        ("/synthetic/project/note.md", false),
    ] {
        check(
            "agent_workspace_read_violation",
            json!({
                "caller": CALLER, "root": root, "event_data": {"tool_name": "Read"},
                "tool_input": {"file_path": path},
                "variables": {"_agent_workspace_dir": own, "_agent_workspace_epic_dir": epic},
            }),
            [read(
                "assigned_checkout",
                json!({"session_id": CALLER}),
                Value::Null,
            )],
            Ok(json!(violation)),
        );
    }
}

#[test]
fn workspace_predecessor_reads_follow_the_stored_permission() {
    // condition_helpers_sessions.py:435-466; agent_workspaces.py:103.
    let root = "/synthetic/workspaces";
    let own = "/synthetic/workspaces/synthetic-project/quartz/session-2";
    let epic = "/synthetic/workspaces/synthetic-project/quartz/epic-one";
    let predecessor = "/synthetic/workspaces/synthetic-project/quartz/session-1";
    for readable in [true, false] {
        check(
            "agent_workspace_read_violation",
            json!({
                "caller": CALLER, "root": root, "event_data": {"tool_name": "Read"},
                "tool_input": {"file_path": format!("{predecessor}/note.md")},
                "variables": {"_agent_workspace_dir": own, "_agent_workspace_epic_dir": epic},
            }),
            [
                read(
                    "assigned_checkout",
                    json!({"session_id": CALLER}),
                    Value::Null,
                ),
                read(
                    "predecessor_folder",
                    json!({"session_id": CALLER, "folder": predecessor}),
                    json!(readable),
                ),
            ],
            Ok(json!(!readable)),
        );
    }
}

#[test]
fn workspace_predecessor_lookup_uses_verified_canonical_folder() {
    // condition_helpers_sessions.py:454-466. The hub's trusted synthetic
    // device/inode facts identify the two spellings of the predecessor folder.
    let root = "/synthetic/workspaces";
    let own = "/synthetic/workspaces/synthetic-project/quartz/session-2";
    let epic = "/synthetic/workspaces/synthetic-project/quartz/epic-one";
    let canonical = "/synthetic/workspaces/synthetic-project/quartz/session-1";
    let alias = "/synthetic/workspaces/synthetic-project/quartz/Session-1";
    check(
        "agent_workspace_read_violation",
        json!({
            "caller": CALLER, "root": root, "origin": "hub", "event_data": {"tool_name": "Read"},
            "tool_input": {"file_path": format!("{alias}/note.md")},
            "variables": {"_agent_workspace_dir": own, "_agent_workspace_epic_dir": epic},
            "identities": [
                {"path": canonical, "device": 7, "inode": 19},
                {"path": alias, "device": 7, "inode": 19},
            ],
        }),
        [
            read(
                "assigned_checkout",
                json!({"session_id": CALLER}),
                Value::Null,
            ),
            read(
                "predecessor_folder",
                json!({"session_id": CALLER, "folder": canonical}),
                json!(false),
            ),
        ],
        Ok(json!(true)),
    );
}

#[test]
fn workspace_globs_judge_the_literal_prefix_boundary() {
    // condition_helpers_sessions.py:469-514; workspace_read_targets.py:688-724.
    let root = "/synthetic/workspaces";
    let own = "/synthetic/workspaces/synthetic-project/quartz/session-2";
    for (command, violation) in [
        (
            "cat /synthetic/workspaces/synthetic-project/quartz/session-2/*.md",
            false,
        ),
        (
            "cat /synthetic/work*/synthetic-project/quartz/session-2/note.md",
            true,
        ),
    ] {
        check(
            "agent_workspace_read_violation",
            json!({
                "caller": CALLER, "root": root, "event_data": {"tool_name": "Bash", "cwd": "/synthetic"},
                "tool_input": {"command": command},
                "variables": {"_agent_workspace_dir": own},
            }),
            [read(
                "assigned_checkout",
                json!({"session_id": CALLER}),
                Value::Null,
            )],
            Ok(json!(violation)),
        );
    }
}

#[test]
fn workspace_placeholder_and_assigned_checkout_have_separate_admission() {
    // condition_helpers_sessions.py:495-504; workspace_read_targets.py:725-732.
    let root = "/synthetic/workspaces";
    let own = "/synthetic/workspaces/synthetic-project/quartz/session-2";
    let checkout = "/synthetic/workspaces/synthetic-project/quartz/task-one/checkout";
    for (path, assigned) in [
        (format!("{root}/<synthetic>/note.md"), Value::Null),
        (format!("{checkout}/note.md"), json!(checkout)),
    ] {
        check(
            "agent_workspace_read_violation",
            json!({
                "caller": CALLER, "root": root, "event_data": {"tool_name": "Read"},
                "tool_input": {"file_path": path}, "variables": {"_agent_workspace_dir": own},
            }),
            [read(
                "assigned_checkout",
                json!({"session_id": CALLER}),
                assigned,
            )],
            Ok(json!(false)),
        );
    }
}

#[test]
fn workspace_read_node_refuses_unverified_root_alias() {
    // condition_helpers_sessions.py:495-504; coordinator same-file ruling.
    check(
        "agent_workspace_read_violation",
        json!({
            "caller": CALLER, "root": "/synthetic/workspaces", "origin": "node",
            "event_data": {"tool_name": "Read"},
            "tool_input": {"file_path": "/synthetic/Workspaces/synthetic-project/quartz/session-2/note.md"},
            "variables": {"_agent_workspace_dir": "/synthetic/workspaces/synthetic-project/quartz/session-2"},
        }),
        [read(
            "assigned_checkout",
            json!({"session_id": CALLER}),
            Value::Null,
        )],
        Ok(json!(true)),
    );
}

#[test]
fn workspace_epic_only_predecessor_lookup_preserves_the_folder_spelling() {
    // condition_helpers_sessions.py:435-466,487-492. Without own, no casefold.
    let root = "/synthetic/workspaces";
    let epic = "/synthetic/workspaces/synthetic-project/quartz/epic-one";
    let predecessor = "/synthetic/workspaces/synthetic-project/quartz/Session-1";
    check(
        "agent_workspace_read_violation",
        json!({
            "caller": CALLER, "root": root, "event_data": {"tool_name": "Read"},
            "tool_input": {"file_path": format!("{predecessor}/note.md")},
            "variables": {"_agent_workspace_epic_dir": epic},
        }),
        [
            read(
                "assigned_checkout",
                json!({"session_id": CALLER}),
                Value::Null,
            ),
            read(
                "predecessor_folder",
                json!({"session_id": CALLER, "folder": predecessor}),
                json!(false),
            ),
        ],
        Ok(json!(true)),
    );
}

#[test]
fn workspace_bound_folder_requires_a_two_parent_anchor() {
    // condition_helpers_sessions.py:487-492. parents[1] fails before any query.
    check(
        "agent_workspace_read_violation",
        json!({
            "caller": CALLER, "root": "/synthetic/workspaces", "event_data": {"tool_name": "Read"},
            "tool_input": {"file_path": "/synthetic/workspaces/synthetic-project/note.md"},
            "variables": {"_agent_workspace_dir": "/synthetic"},
        }),
        [],
        Err(Failure::Invalid),
    );
}

#[test]
fn seat_readiness_requires_a_persisted_send_from_the_caller() {
    // engine/idle_declaration.py:118-132; engine/seat_messages.py:19-46.
    for (from, to, content, ready) in [
        (CALLER, TARGET, "EVENT=SEAT_READY NOTE=idle", true),
        (
            CALLER,
            TARGET,
            "LANE=quartz EVENT=SEAT_READY RUN=synthetic NOTE=idle\nDetails",
            true,
        ),
        (CALLER, TARGET, "EVENT=SEAT_READY NOTE=busy", false),
        (TARGET, CALLER, "EVENT=SEAT_READY NOTE=idle", false),
        (CALLER, CALLER, "EVENT=SEAT_READY NOTE=idle", false),
    ] {
        check(
            "seat_readiness_completed",
            json!({"caller": CALLER, "tool_output": {"result": {"message_ids": [MESSAGE]}}}),
            [read(
                "message",
                json!({"message_id": MESSAGE}),
                json!({"from_session": from, "to_session": to, "content": content}),
            )],
            Ok(json!(ready)),
        );
    }
    check(
        "seat_readiness_completed",
        json!({"caller": CALLER, "tool_output": {"result": {"message_ids": []}}}),
        [],
        Ok(json!(false)),
    );
}

#[test]
fn authority_helpers_propagate_read_failures() {
    // condition_helpers_sessions.py:131-156,217-238,360-428,518-528;
    // condition_helpers_spawn.py:69-173. A failed read must not become a grant.
    for (helper, input) in [
        (
            "send_message_target_allowed",
            json!({"caller": CALLER, "agent_type": "quartz", "target": "parent"}),
        ),
        (
            "spawn_target_allowed",
            json!({"caller": CALLER, "tool_name": "spawn_agent", "agent": "quartz"}),
        ),
        (
            "spawner_admitted",
            json!({"caller": CALLER, "agent": "quartz"}),
        ),
        (
            "spawn_capabilities_allowed",
            json!({"caller": CALLER, "agent": "quartz"}),
        ),
        ("network_override_allowed", json!({"caller": CALLER})),
        ("operator_session", json!({"caller": CALLER})),
    ] {
        check(
            helper,
            input,
            [(
                "session",
                json!({"ref": CALLER, "project_id": null}),
                Err(Failure::ReadError),
            )],
            Err(Failure::ReadError),
        );
    }
}

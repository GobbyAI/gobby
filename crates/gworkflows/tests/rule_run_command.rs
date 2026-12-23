//! The `run_command` effect through the real rule pass, against scripted runner and host ports.

#[path = "support/run_command_host.rs"]
mod run_command_host;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::json::{Json, PYTHON, dumps};
use gobby_workflows::definitions::{RuleTriggerEvent, StoredRule};
use gobby_workflows::engine::external_commands::{
    BackgroundCommands, CommandRequest, CommandRunnerError, MaterializeFailed, RunCommandAudit,
    RunCommandHost, RunCommandPhase, RunCommandStatus, STDERR_LIMIT_BYTES, STDOUT_LIMIT_BYTES,
    ScriptTarget, Stream,
};
use gobby_workflows::engine::pass::PassOutcome;
use run_command_host::{
    CHECKOUT, Event, Materialize, Origin, PROJECT_ID, ScriptedHost, command_rule, evaluate, exited,
    materialized, normalized, row, scope,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const PLATFORM_SESSION: Uuid = Uuid::from_u128(0x5e55);
const SESSION: &str = "external-session-1";

fn fresh() -> (Arc<ScriptedHost>, Arc<BackgroundCommands>) {
    (ScriptedHost::new(), Arc::new(BackgroundCommands::default()))
}

fn stop_event() -> Event {
    Event::new(RuleTriggerEvent::Stop, json!({"note": "synthetic"}))
}

/// The metadata-only audit of a foreground run of `rule` with no skill.
fn audit(rule: &StoredRule, status: RunCommandStatus) -> RunCommandAudit {
    RunCommandAudit {
        platform_session_id: PLATFORM_SESSION,
        rule_name: rule.name.clone(),
        rule_id: rule.id,
        status,
        phase: RunCommandPhase::Execution,
        skill: None,
        script: None,
        duration: Duration::ZERO,
        exit_code: None,
        stdout_bytes: 0,
        stderr_bytes: 0,
        timeout: Duration::from_secs(5),
        overflow_stream: None,
        background: false,
    }
}

fn payload(request: &CommandRequest) -> Map<String, Value> {
    serde_json::from_slice(&request.stdin).expect("stdin is a JSON object")
}

fn only_request(host: &ScriptedHost) -> CommandRequest {
    let requests = host.runner.requests();
    assert_eq!(requests.len(), 1, "exactly one runner call");
    requests.into_iter().next().expect("one request")
}

#[tokio::test]
async fn foreground_request_carries_the_exact_payload_and_bounds() {
    let (host, background) = fresh();
    let rule = command_rule(1, "alpha-check", "after_tool", json!({}));
    let event = Event::new(
        RuleTriggerEvent::AfterTool,
        json!({
            "tool_name": "Bash",
            "tool_input": {"command": "ls"},
            "note": "caf\u{e9} \u{2615}"
        }),
    );

    let outcome = evaluate(
        std::slice::from_ref(&rule),
        &event,
        Some(scope(
            &host,
            &background,
            SESSION,
            Some(PLATFORM_SESSION),
            None,
        )),
    )
    .await;

    // Python's path: the adapter's pass, then the payload's own.
    let mut expected = normalized(&normalized(&event.data, false), false);
    expected.insert("cwd".to_owned(), json!(CHECKOUT));
    expected.insert("hook_event_name".to_owned(), json!("PostToolUse"));
    let stdin = dumps(&Json::from(&Value::Object(expected)), PYTHON)
        .expect("payload encodes")
        .into_bytes();
    let request = only_request(&host);
    assert_eq!(
        request,
        CommandRequest {
            argv: vec!["synthetic-scanner".to_owned(), "--scan".to_owned()],
            cwd: PathBuf::from(CHECKOUT),
            env: BTreeMap::new(),
            stdin,
            timeout: Duration::from_secs(5),
            stdout_limit: STDOUT_LIMIT_BYTES,
            stderr_limit: STDERR_LIMIT_BYTES,
            script: None,
        }
    );
    let text = String::from_utf8(request.stdin).expect("ASCII stdin");
    // ensure_ascii: the non-ASCII characters travel as `\u` escapes.
    let escaped = format!("\"note\": \"caf{0}u00e9 {0}u2615\"", '\\');
    assert!(text.contains(&escaped), "{text}");
    assert_eq!((STDOUT_LIMIT_BYTES, STDERR_LIMIT_BYTES), (262_144, 65_536));
    assert_eq!(outcome.matched, vec![rule.id]);
    assert_eq!(
        host.audits(),
        vec![RunCommandAudit {
            exit_code: Some(0),
            ..audit(&rule, RunCommandStatus::Success)
        }]
    );
}

#[tokio::test]
async fn payload_cwd_is_scanner_data_and_the_process_runs_in_the_verified_checkout() {
    let (host, background) = fresh();
    let rule = command_rule(1, "alpha-check", "stop", json!({}));
    let provided = Event::new(
        RuleTriggerEvent::Stop,
        json!({"cwd": "/provider/reported", "hook_event_name": "ProviderStop"}),
    );
    evaluate(
        std::slice::from_ref(&rule),
        &provided,
        Some(scope(&host, &background, SESSION, None, None)),
    )
    .await;
    let request = only_request(&host);
    assert_eq!(request.cwd, PathBuf::from(CHECKOUT));
    assert_eq!(payload(&request)["cwd"], json!("/provider/reported"));
    assert_eq!(payload(&request)["hook_event_name"], json!("ProviderStop"));

    let (host, background) = fresh();
    let rule = command_rule(1, "alpha-check", "before_tool", json!({}));
    let empty = Event::new(
        RuleTriggerEvent::BeforeTool,
        json!({"tool_name": "Read", "cwd": ""}),
    );
    evaluate(
        std::slice::from_ref(&rule),
        &empty,
        Some(scope(&host, &background, SESSION, None, None)),
    )
    .await;
    let request = only_request(&host);
    assert_eq!(request.cwd, PathBuf::from(CHECKOUT));
    assert_eq!(payload(&request)["cwd"], json!(CHECKOUT));
    assert_eq!(payload(&request)["hook_event_name"], json!("Stop"));
}

#[tokio::test]
async fn foreground_timeout_follows_the_cap_the_shared_deadline_and_the_floor() {
    let cases = [
        (json!({}), None, Duration::from_secs(5)),
        (
            json!({"timeout_seconds": 60}),
            None,
            Duration::from_secs(20),
        ),
        (
            json!({}),
            Some(Duration::from_secs(3)),
            Duration::from_secs(3),
        ),
        (json!({}), Some(Duration::ZERO), Duration::from_secs(1)),
        (
            json!({"timeout_seconds": 0.5}),
            Some(Duration::ZERO),
            Duration::from_millis(500),
        ),
    ];
    for (fields, remaining, expected) in cases {
        let (host, background) = fresh();
        let rule = command_rule(1, "alpha-check", "stop", fields.clone());
        let deadline = remaining.map(|remaining| host.now() + remaining);
        evaluate(
            std::slice::from_ref(&rule),
            &stop_event(),
            Some(scope(&host, &background, SESSION, None, deadline)),
        )
        .await;
        assert_eq!(
            only_request(&host).timeout,
            expected,
            "{fields} with {remaining:?} left"
        );
    }
}

#[tokio::test]
async fn foreground_execution_timeout_excludes_skill_preparation_time() {
    let scripts = Scripts::new();
    let (host, background) = fresh();
    host.script_materialize(Materialize::Ready {
        result: Ok(materialized(scripts.dir(), &[])),
        advance: Duration::from_millis(500),
    });
    let rule = command_rule(
        1,
        "alpha-check",
        "stop",
        json!({"skill": "synthetic-skill", "script": "ok.sh"}),
    );
    let deadline = host.now() + Duration::from_secs(3);
    evaluate(
        std::slice::from_ref(&rule),
        &stop_event(),
        Some(scope(&host, &background, SESSION, None, Some(deadline))),
    )
    .await;
    assert_eq!(only_request(&host).timeout, Duration::from_millis(2500));
}

#[tokio::test]
async fn inject_result_adds_the_scanner_context_under_the_rule_name() {
    let cases: [(&[u8], Option<&str>); 4] = [
        (
            br#"{"hookSpecificOutput": {"additionalContext": "from hook"}, "additionalContext": "top"}"#,
            Some("from hook"),
        ),
        (
            br#"{"hookSpecificOutput": {"additionalContext": "  "}, "additionalContext": "top"}"#,
            Some("top"),
        ),
        (br#"{"additionalContext": "   "}"#, None),
        (b"  \n", None),
    ];
    for (stdout, expected) in cases {
        let (host, background) = fresh();
        host.runner.reply(Ok(exited(0, stdout)));
        let rule = command_rule(1, "alpha-check", "stop", json!({"inject_result": true}));
        let outcome = evaluate(
            std::slice::from_ref(&rule),
            &stop_event(),
            Some(scope(&host, &background, SESSION, None, None)),
        )
        .await;
        let parts: Vec<(String, String)> = expected
            .map(|text| ("rule:alpha-check".to_owned(), text.to_owned()))
            .into_iter()
            .collect();
        assert_eq!(outcome.response.context_parts, parts, "{stdout:?}");
        assert_eq!(outcome.matched, vec![rule.id]);
    }

    let (host, background) = fresh();
    host.runner
        .reply(Ok(exited(0, br#"{"additionalContext": "kept out"}"#)));
    let rule = command_rule(1, "alpha-check", "stop", json!({"inject_result": false}));
    let outcome = evaluate(
        std::slice::from_ref(&rule),
        &stop_event(),
        Some(scope(&host, &background, SESSION, None, None)),
    )
    .await;
    assert_eq!(host.runner.requests().len(), 1);
    assert!(outcome.response.context_parts.is_empty());
    assert_eq!(outcome.response.context, None);
}

#[tokio::test]
async fn invalid_scanner_output_injects_nothing_and_audits_invalid_output() {
    for stdout in [&b"not json"[..], b"[1, 2]", b"\"text\"", b"\xff\xfe"] {
        let (host, background) = fresh();
        host.runner.reply(Ok(exited(0, stdout)));
        let rule = command_rule(1, "alpha-check", "stop", json!({"inject_result": true}));
        let outcome = evaluate(
            std::slice::from_ref(&rule),
            &stop_event(),
            Some(scope(
                &host,
                &background,
                SESSION,
                Some(PLATFORM_SESSION),
                None,
            )),
        )
        .await;
        assert!(outcome.response.context_parts.is_empty(), "{stdout:?}");
        assert_eq!(
            host.audits(),
            vec![RunCommandAudit {
                exit_code: Some(0),
                stdout_bytes: stdout.len(),
                ..audit(&rule, RunCommandStatus::InvalidOutput)
            }]
        );
    }
}

/// The declared difference: a reply Python's lenient reader would accept for its context is
/// refused whole when it holds a non-finite constant, an out-of-range float, a lone surrogate
/// escape or deep nesting.
#[tokio::test]
async fn non_strict_json_refuses_the_whole_reply_as_invalid_output() {
    let deep = format!(
        r#"{{"additionalContext": "kept", "x": {}{}}}"#,
        "[".repeat(200),
        "]".repeat(200)
    );
    let replies = [
        br#"{"additionalContext": "kept", "x": NaN}"#.to_vec(),
        br#"{"additionalContext": "kept", "x": Infinity}"#.to_vec(),
        br#"{"additionalContext": "kept", "x": -Infinity}"#.to_vec(),
        br#"{"additionalContext": "kept", "x": 1e999}"#.to_vec(),
        br#"{"additionalContext": "kept", "x": "\ud800"}"#.to_vec(),
        deep.into_bytes(),
    ];
    for stdout in replies {
        let (host, background) = fresh();
        host.runner.reply(Ok(exited(0, &stdout)));
        let rule = command_rule(1, "alpha-check", "stop", json!({"inject_result": true}));
        let outcome = evaluate(
            std::slice::from_ref(&rule),
            &stop_event(),
            Some(scope(
                &host,
                &background,
                SESSION,
                Some(PLATFORM_SESSION),
                None,
            )),
        )
        .await;
        let text = String::from_utf8_lossy(&stdout);
        assert!(outcome.response.context_parts.is_empty(), "{text}");
        assert_eq!(outcome.matched, vec![rule.id], "{text}");
        assert_eq!(
            host.audits(),
            vec![RunCommandAudit {
                exit_code: Some(0),
                stdout_bytes: stdout.len(),
                ..audit(&rule, RunCommandStatus::InvalidOutput)
            }],
            "{text}"
        );
    }
}

/// A rule that sets a variable and runs a command, then a sibling rule that injects context.
fn sibling_rows() -> (StoredRule, Vec<StoredRule>) {
    let checked = row(
        1,
        "alpha-check",
        10,
        json!({"event": "stop", "effects": [
            {"type": "set_variable", "variable": "seen", "value": true},
            {"type": "run_command", "command": ["synthetic-scanner"], "inject_result": true}
        ]}),
    );
    let sibling = row(
        2,
        "sibling",
        20,
        json!({"event": "stop", "effects": [
            {"type": "inject_context", "template": "sibling note"}
        ]}),
    );
    (checked.clone(), vec![checked, sibling])
}

#[tokio::test]
async fn every_runner_failure_fails_open_with_one_metadata_audit() {
    let (checked, rows) = sibling_rows();
    let baseline = evaluate(&rows, &stop_event(), None).await;
    assert_eq!(
        baseline.response.context_parts,
        vec![("rule:sibling".to_owned(), "sibling note".to_owned())],
        "the sibling rule runs"
    );
    assert_eq!(baseline.eager_changes.get("seen"), Some(&json!(true)));
    let context = br#"{"additionalContext": "must not reach the agent"}"#;
    let cases = [
        (
            Err(CommandRunnerError::Failed {
                stdout_bytes: 3,
                stderr_bytes: 4,
            }),
            RunCommandAudit {
                stdout_bytes: 3,
                stderr_bytes: 4,
                ..audit(&checked, RunCommandStatus::SpawnError)
            },
        ),
        (
            Err(CommandRunnerError::SeamUnavailable),
            audit(&checked, RunCommandStatus::SpawnError),
        ),
        (
            Err(CommandRunnerError::TimedOut {
                stdout_bytes: 1,
                stderr_bytes: 2,
            }),
            RunCommandAudit {
                stdout_bytes: 1,
                stderr_bytes: 2,
                ..audit(&checked, RunCommandStatus::Timeout)
            },
        ),
        (
            Err(CommandRunnerError::OutputLimit {
                stream: Stream::Stderr,
                stdout_bytes: 10,
                stderr_bytes: STDERR_LIMIT_BYTES + 1,
            }),
            RunCommandAudit {
                stdout_bytes: 10,
                stderr_bytes: STDERR_LIMIT_BYTES + 1,
                overflow_stream: Some(Stream::Stderr),
                ..audit(&checked, RunCommandStatus::OutputLimit)
            },
        ),
        (
            Ok(exited(2, context)),
            RunCommandAudit {
                exit_code: Some(2),
                stdout_bytes: context.len(),
                ..audit(&checked, RunCommandStatus::NonzeroExit)
            },
        ),
    ];
    for (reply, expected) in cases {
        for platform_session in [Some(PLATFORM_SESSION), None] {
            let (host, background) = fresh();
            host.runner.reply(reply.clone());
            let outcome = evaluate(
                &rows,
                &stop_event(),
                Some(scope(&host, &background, SESSION, platform_session, None)),
            )
            .await;
            assert_eq!(host.runner.requests().len(), 1, "{:?}", expected.status);
            assert_same_effects(&outcome, &baseline);
            let audits = if platform_session.is_some() {
                vec![expected.clone()]
            } else {
                Vec::new()
            };
            assert_eq!(host.audits(), audits, "{:?}", expected.status);
        }
    }
}

#[tokio::test]
async fn an_admitted_failed_command_is_applied_and_an_unavailable_runner_is_not() {
    let applied = [
        Err(CommandRunnerError::Failed {
            stdout_bytes: 0,
            stderr_bytes: 0,
        }),
        Err(CommandRunnerError::TimedOut {
            stdout_bytes: 0,
            stderr_bytes: 0,
        }),
        Err(CommandRunnerError::OutputLimit {
            stream: Stream::Stdout,
            stdout_bytes: STDOUT_LIMIT_BYTES + 1,
            stderr_bytes: 0,
        }),
        Ok(exited(2, b"")),
    ];
    let rule = command_rule(1, "alpha-check", "stop", json!({}));
    let lent = |host: &Arc<ScriptedHost>, background: &Arc<BackgroundCommands>| {
        Some(scope(
            host,
            background,
            SESSION,
            Some(PLATFORM_SESSION),
            None,
        ))
    };
    for reply in applied {
        let (host, background) = fresh();
        host.runner.reply(reply.clone());
        let outcome = evaluate(
            std::slice::from_ref(&rule),
            &stop_event(),
            lent(&host, &background),
        )
        .await;
        assert_eq!(host.runner.requests().len(), 1, "{reply:?}");
        assert_eq!(outcome.matched, vec![rule.id], "{reply:?}");
    }

    let (host, background) = fresh();
    host.runner.reply(Err(CommandRunnerError::SeamUnavailable));
    let outcome = evaluate(
        std::slice::from_ref(&rule),
        &stop_event(),
        lent(&host, &background),
    )
    .await;
    assert_eq!(host.runner.requests().len(), 1);
    assert!(outcome.matched.is_empty(), "nothing was dispatched");
}

/// A literal `git apply` of a patch inside a checkout, which a provider that runs rewritten
/// input sees with a validated rewrite.
struct ApplyCheckout(tempfile::TempDir);

impl ApplyCheckout {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("temporary directory");
        std::fs::create_dir(temp.path().join(".git")).expect("git directory");
        std::fs::write(
            temp.path().join("change.patch"),
            "diff --git a/note.txt b/note.txt\n--- a/note.txt\n+++ b/note.txt\n@@ -1 +1 @@\n-old\n+new\n",
        )
        .expect("patch");
        Self(temp)
    }

    fn root(&self) -> String {
        std::fs::canonicalize(self.0.path())
            .expect("canonical root")
            .to_string_lossy()
            .into_owned()
    }

    fn event(&self) -> Event {
        let root = self.root();
        let mut event = Event::new(
            RuleTriggerEvent::BeforeTool,
            json!({
                "tool_name": "Bash",
                "tool_input": {"command": "git apply change.patch"},
                "cwd": root
            }),
        );
        event.project_path = Some(root);
        event.can_rewrite_input = true;
        event
    }
}

const REWRITE_KEY: &str = "_validated_apply_command";

#[tokio::test]
async fn the_payload_is_the_event_data_normalized_without_input_rewriting() {
    let checkout = ApplyCheckout::new();
    let event = checkout.event();
    let rewritten = normalized(&event.data, true);
    assert!(
        rewritten.contains_key(REWRITE_KEY),
        "the fixture yields a rewrite: {rewritten:?}"
    );
    let (host, background) = fresh();
    let rule = command_rule(1, "alpha-check", "before_tool", json!({}));
    evaluate(
        std::slice::from_ref(&rule),
        &event,
        Some(scope(&host, &background, SESSION, None, None)),
    )
    .await;

    // Python's double pass, as parsed values.
    let mut expected = normalized(&rewritten, false);
    expected.insert("cwd".to_owned(), json!(checkout.root()));
    expected.insert("hook_event_name".to_owned(), json!("Stop"));
    // Python's keys for this fixture (`build_run_command_payload` over the adapter's pass), in
    // Python's order. Declared residual: the Rust shell metadata places
    // `canonical_code_navigation_segments` after `canonical_repo_mutation`, so the keys are
    // compared as a set and the values as parsed JSON.
    let python_keys = [
        "tool_name",
        "tool_input",
        "cwd",
        "_raw_tool_input",
        "command",
        "canonical_tool_kind",
        "canonical_tool_confidence",
        "canonical_file_paths",
        "canonical_file_path",
        "canonical_repo_mutation",
        "canonical_read_file_paths",
        "canonical_git_mutation",
        "canonical_git_mutation_cwds",
        "canonical_read_only",
        "canonical_code_navigation_segments",
        "tool_outcome",
        "canonical_repo_mutation_scope_unknown",
        "hook_event_name",
    ];
    let sent = payload(&only_request(&host));
    let mut keys: Vec<&str> = sent.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut python_keys = python_keys.to_vec();
    python_keys.sort_unstable();
    assert_eq!(keys, python_keys);
    assert_eq!(sent, expected);
}

#[tokio::test]
async fn rules_still_see_the_rewritten_event_data() {
    let checkout = ApplyCheckout::new();
    let rows = [
        command_rule(1, "alpha-check", "before_tool", json!({})),
        row(
            2,
            "rewrite-view",
            20,
            json!({
                "event": "before_tool",
                "when": format!("event.data.get('{REWRITE_KEY}')"),
                "effects": [{"type": "inject_context", "template": "rewrite seen"}]
            }),
        ),
    ];
    let (host, background) = fresh();
    let outcome = evaluate(
        &rows,
        &checkout.event(),
        Some(scope(&host, &background, SESSION, None, None)),
    )
    .await;
    assert_eq!(
        outcome.response.context_parts,
        vec![("rule:rewrite-view".to_owned(), "rewrite seen".to_owned())]
    );
}

fn assert_same_effects(outcome: &PassOutcome, baseline: &PassOutcome) {
    assert_eq!(outcome.outcome, baseline.outcome);
    assert_eq!(outcome.response, baseline.response);
    assert_eq!(
        outcome.response.context_parts,
        baseline.response.context_parts
    );
    assert_eq!(outcome.eager_changes, baseline.eager_changes);
    assert_eq!(outcome.gates, baseline.gates);
}

#[tokio::test]
async fn guarded_events_make_no_runner_call_and_apply_nothing() {
    let foreground = command_rule(1, "alpha-check", "stop", json!({}));
    let backgrounded = command_rule(2, "delta-check", "stop", json!({"background": true}));
    for rule in [&foreground, &backgrounded] {
        let mut node = stop_event();
        node.origin = Origin::Node;
        let mut unverified = stop_event();
        unverified.project_path = None;
        for (label, event, bound) in [
            ("node origin", node, true),
            ("no scope", stop_event(), false),
            ("no verified checkout", unverified, true),
        ] {
            let (host, background) = fresh();
            let lent =
                bound.then(|| scope(&host, &background, SESSION, Some(PLATFORM_SESSION), None));
            let outcome = evaluate(std::slice::from_ref(rule), &event, lent).await;
            assert!(host.runner.requests().is_empty(), "{label}: {}", rule.name);
            assert_eq!(host.spawned(), 0, "{label}: {}", rule.name);
            assert!(outcome.matched.is_empty(), "{label}: {}", rule.name);
        }
    }

    let (host, background) = fresh();
    let outcome = evaluate(
        std::slice::from_ref(&foreground),
        &stop_event(),
        Some(scope(
            &host,
            &background,
            SESSION,
            Some(PLATFORM_SESSION),
            None,
        )),
    )
    .await;
    assert_eq!(host.runner.requests().len(), 1);
    assert_eq!(outcome.matched, vec![foreground.id]);
}

#[tokio::test]
async fn background_launches_once_per_live_key_and_delivers_only_to_a_verified_session() {
    let (host, background) = fresh();
    let watch_a = command_rule(
        1,
        "beta-check",
        "stop",
        json!({"background": true, "inject_result": true}),
    );
    let watch_b = command_rule(2, "gamma-check", "stop", json!({"background": true}));
    let verified = || {
        Some(scope(
            &host,
            &background,
            SESSION,
            Some(PLATFORM_SESSION),
            None,
        ))
    };
    let unverified = || Some(scope(&host, &background, SESSION, None, None));

    let first = evaluate(std::slice::from_ref(&watch_a), &stop_event(), verified()).await;
    assert_eq!(first.matched, vec![watch_a.id]);
    assert!(first.response.context_parts.is_empty());
    assert_eq!(host.spawned(), 1);
    assert!(
        host.runner.requests().is_empty(),
        "launch runs nothing inline"
    );

    let repeat = evaluate(std::slice::from_ref(&watch_a), &stop_event(), verified()).await;
    assert!(repeat.matched.is_empty(), "a live duplicate is not applied");
    assert_eq!(host.spawned(), 1);

    let other_rule = evaluate(std::slice::from_ref(&watch_b), &stop_event(), verified()).await;
    assert_eq!(other_rule.matched, vec![watch_b.id]);
    assert_eq!(host.spawned(), 2);

    let unverified_first =
        evaluate(std::slice::from_ref(&watch_a), &stop_event(), unverified()).await;
    assert_eq!(
        unverified_first.matched,
        vec![watch_a.id],
        "separate namespaces"
    );
    assert_eq!(host.spawned(), 3);
    let unverified_repeat =
        evaluate(std::slice::from_ref(&watch_a), &stop_event(), unverified()).await;
    assert!(unverified_repeat.matched.is_empty());
    assert_eq!(host.spawned(), 3);
    let other_session = Some(scope(&host, &background, "external-session-2", None, None));
    let other_session =
        evaluate(std::slice::from_ref(&watch_a), &stop_event(), other_session).await;
    assert_eq!(
        other_session.matched,
        vec![watch_a.id],
        "the session is in the key"
    );
    assert_eq!(host.spawned(), 4);
    let mut other_project = stop_event();
    other_project.project_id = Some(Uuid::from_u128(0x0e12));
    let other_project =
        evaluate(std::slice::from_ref(&watch_a), &other_project, unverified()).await;
    assert_eq!(
        other_project.matched,
        vec![watch_a.id],
        "the project is in the key"
    );
    assert_eq!(host.spawned(), 5);

    host.runner.reply(Ok(exited(
        0,
        br#"{"additionalContext": "background finding"}"#,
    )));
    host.take_spawned().await;
    let request = only_request(&host);
    assert_eq!(request.timeout, Duration::from_secs(30));
    assert_eq!(request.cwd, PathBuf::from(CHECKOUT));
    assert_eq!(payload(&request)["hook_event_name"], json!("Stop"));
    assert_eq!(
        host.deliveries(),
        vec![(PLATFORM_SESSION, "background finding".to_owned())]
    );
    assert_eq!(
        host.audits(),
        vec![RunCommandAudit {
            timeout: Duration::from_secs(30),
            exit_code: Some(0),
            stdout_bytes: br#"{"additionalContext": "background finding"}"#.len(),
            background: true,
            ..audit(&watch_a, RunCommandStatus::Success)
        }]
    );

    let relaunch = evaluate(std::slice::from_ref(&watch_a), &stop_event(), verified()).await;
    assert_eq!(
        relaunch.matched,
        vec![watch_a.id],
        "a finished key relaunches"
    );
    assert_eq!(host.spawned(), 5);

    host.take_spawned().await;
    host.runner.reply(Ok(exited(
        0,
        br#"{"additionalContext": "unverified finding"}"#,
    )));
    host.take_spawned().await;
    assert_eq!(host.runner.requests().len(), 3);
    assert_eq!(
        host.deliveries().len(),
        1,
        "no delivery without a verified session"
    );
}

#[tokio::test]
async fn background_timeout_excludes_preparation_and_an_exhausted_budget_runs_nothing() {
    let scripts = Scripts::new();
    let fields = json!({"background": true, "skill": "synthetic-skill", "script": "ok.sh"});
    let rule = command_rule(1, "delta-check", "stop", fields);

    let (host, background) = fresh();
    host.script_materialize(Materialize::Ready {
        result: Ok(materialized(scripts.dir(), &[])),
        advance: Duration::from_secs(2),
    });
    evaluate(
        std::slice::from_ref(&rule),
        &stop_event(),
        Some(scope(
            &host,
            &background,
            SESSION,
            Some(PLATFORM_SESSION),
            None,
        )),
    )
    .await;
    host.take_spawned().await;
    assert_eq!(only_request(&host).timeout, Duration::from_secs(28));

    let (host, background) = fresh();
    host.script_materialize(Materialize::Ready {
        result: Ok(materialized(scripts.dir(), &[])),
        advance: Duration::from_secs(31),
    });
    evaluate(
        std::slice::from_ref(&rule),
        &stop_event(),
        Some(scope(
            &host,
            &background,
            SESSION,
            Some(PLATFORM_SESSION),
            None,
        )),
    )
    .await;
    host.take_spawned().await;
    assert!(host.runner.requests().is_empty());
    assert_eq!(
        host.audits(),
        vec![RunCommandAudit {
            timeout: Duration::ZERO,
            skill: Some("synthetic-skill".to_owned()),
            script: Some("ok.sh".to_owned()),
            background: true,
            ..audit(&rule, RunCommandStatus::DeadlineExhausted)
        }]
    );
}

#[tokio::test]
async fn a_refused_background_spawn_is_not_applied_and_releases_its_key() {
    let (host, background) = fresh();
    let rule = command_rule(1, "delta-check", "stop", json!({"background": true}));
    let lent = || {
        Some(scope(
            &host,
            &background,
            SESSION,
            Some(PLATFORM_SESSION),
            None,
        ))
    };

    host.refuse_spawns(true);
    let refused = evaluate(std::slice::from_ref(&rule), &stop_event(), lent()).await;
    assert!(refused.matched.is_empty());
    assert_eq!(host.spawned(), 0);

    host.refuse_spawns(false);
    let retried = evaluate(std::slice::from_ref(&rule), &stop_event(), lent()).await;
    assert_eq!(retried.matched, vec![rule.id]);
    assert_eq!(host.spawned(), 1);
}

/// A materialized scripts root with a file, a directory and a symlink that escapes it.
struct Scripts(tempfile::TempDir);

impl Scripts {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("temporary directory");
        let scripts = root.path().join("scripts");
        std::fs::create_dir_all(scripts.join("folder")).expect("scripts tree");
        std::fs::write(scripts.join("ok.sh"), "#!/bin/sh\n").expect("script");
        #[cfg(unix)]
        {
            std::fs::write(root.path().join("outside.sh"), "#!/bin/sh\n").expect("outside file");
            std::os::unix::fs::symlink(root.path().join("outside.sh"), scripts.join("escape.sh"))
                .expect("escaping symlink");
        }
        Self(root)
    }

    fn dir(&self) -> PathBuf {
        self.0.path().join("scripts")
    }
}

#[tokio::test]
async fn a_contained_skill_script_reaches_the_runner_with_its_environment() {
    let scripts = Scripts::new();
    let (host, background) = fresh();
    host.script_materialize(Materialize::Ready {
        result: Ok(materialized(scripts.dir(), &[("SKILL_MODE", "scan")])),
        advance: Duration::ZERO,
    });
    let rule = command_rule(
        1,
        "alpha-check",
        "stop",
        json!({"skill": "synthetic-skill", "script": "ok.sh"}),
    );
    let outcome = evaluate(
        std::slice::from_ref(&rule),
        &stop_event(),
        Some(scope(
            &host,
            &background,
            SESSION,
            Some(PLATFORM_SESSION),
            None,
        )),
    )
    .await;
    let request = only_request(&host);
    assert_eq!(
        request.argv,
        vec!["synthetic-scanner".to_owned(), "--scan".to_owned()]
    );
    assert_eq!(
        request.env,
        BTreeMap::from([("SKILL_MODE".to_owned(), "scan".to_owned())])
    );
    assert_eq!(
        request.script,
        Some(ScriptTarget {
            scripts_dir: scripts.dir(),
            script: "ok.sh".to_owned(),
        })
    );
    assert_eq!(
        host.materialize_calls(),
        vec![("synthetic-skill".to_owned(), Some(PROJECT_ID))]
    );
    assert_eq!(outcome.matched, vec![rule.id]);
    assert_eq!(
        host.audits(),
        vec![RunCommandAudit {
            skill: Some("synthetic-skill".to_owned()),
            script: Some("ok.sh".to_owned()),
            exit_code: Some(0),
            ..audit(&rule, RunCommandStatus::Success)
        }]
    );
}

#[tokio::test]
async fn an_unresolvable_skill_script_runs_nothing_and_audits_skill_resolution_error() {
    let scripts = Scripts::new();
    let cases = [
        ("missing.sh", Ok(materialized(scripts.dir(), &[]))),
        ("folder", Ok(materialized(scripts.dir(), &[]))),
        #[cfg(unix)]
        ("escape.sh", Ok(materialized(scripts.dir(), &[]))),
        ("ok.sh", Ok(materialized(scripts.dir().join("absent"), &[]))),
        ("ok.sh", Err(MaterializeFailed)),
    ];
    for (script, result) in cases {
        let (host, background) = fresh();
        host.script_materialize(Materialize::Ready {
            result,
            advance: Duration::from_millis(250),
        });
        let rule = command_rule(
            1,
            "alpha-check",
            "stop",
            json!({"skill": "synthetic-skill", "script": script}),
        );
        let outcome = evaluate(
            std::slice::from_ref(&rule),
            &stop_event(),
            Some(scope(
                &host,
                &background,
                SESSION,
                Some(PLATFORM_SESSION),
                None,
            )),
        )
        .await;
        assert!(host.runner.requests().is_empty(), "{script}");
        assert!(outcome.matched.is_empty(), "{script}");
        assert_eq!(
            host.audits(),
            vec![RunCommandAudit {
                phase: RunCommandPhase::SkillResolution,
                skill: Some("synthetic-skill".to_owned()),
                script: Some(script.to_owned()),
                duration: Duration::from_millis(250),
                ..audit(&rule, RunCommandStatus::SkillResolutionError)
            }],
            "{script}"
        );
    }
}

#[tokio::test]
async fn a_hanging_skill_materialization_times_out_within_the_effect_budget() {
    let (host, background) = fresh();
    host.script_materialize(Materialize::Hang);
    let rule = command_rule(
        1,
        "alpha-check",
        "stop",
        json!({"skill": "synthetic-skill", "script": "ok.sh", "timeout_seconds": 0.05}),
    );
    let outcome = evaluate(
        std::slice::from_ref(&rule),
        &stop_event(),
        Some(scope(
            &host,
            &background,
            SESSION,
            Some(PLATFORM_SESSION),
            None,
        )),
    )
    .await;
    assert!(host.runner.requests().is_empty());
    assert!(outcome.matched.is_empty());
    assert_eq!(
        host.audits(),
        vec![RunCommandAudit {
            phase: RunCommandPhase::SkillResolution,
            skill: Some("synthetic-skill".to_owned()),
            script: Some("ok.sh".to_owned()),
            timeout: Duration::from_millis(50),
            ..audit(&rule, RunCommandStatus::SkillResolutionTimeout)
        }]
    );
}

/// A request's capture after one of its guarded transactions was refused. The pool is never
/// connected; a revoked pool refuses before its checkout.
async fn refused_capture() -> gobby_core::postgres_pool::FenceCapture {
    use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
    let pool = Pool::build(
        "postgresql://gobby_test:gobby_test@127.0.0.1:1/gobby_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-workflows-refused-command".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("an unconnected pool")
    .with_fence(gobby_core::write_fence::WriteFence::new(
        "fenceflag0000002",
        1,
    ));
    pool.revoke_fence();
    let capture = pool.capture_fence();
    let refused: Result<(), TransactionError> = capture
        .clone()
        .scope(pool.transaction(None, async |_| Ok(())))
        .await;
    assert!(refused.is_err(), "the revoked pool refuses");
    capture
}

/// RED 5163 F15: once a guarded write of the hook was refused, the pass starts no command: the
/// fence cannot stop a process, and a replay runs the hook again. FAILS at RED: the runner is
/// called.
#[tokio::test]
async fn a_refused_hook_starts_no_command() {
    let (host, background) = fresh();
    let rule = command_rule(1, "refused-check", "stop", json!({}));
    let event = stop_event();

    refused_capture()
        .await
        .scope(evaluate(
            std::slice::from_ref(&rule),
            &event,
            Some(scope(
                &host,
                &background,
                SESSION,
                Some(PLATFORM_SESSION),
                None,
            )),
        ))
        .await;

    assert!(host.runner.requests().is_empty(), "no command starts");
    assert_eq!(host.spawned(), 0, "no background command starts");
}

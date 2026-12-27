//! A nested `capture_output` runs as the receipt's caller and raises no `before_tool` event,
//! so its handler decides the caller's scope (#27055). The receipt's caller is the session
//! bearer for `SESSION` in `PROJECT`; a target in another project outside its agent tree is
//! refused before the pane or the transcript is read, and one in its project is read.

use std::path::Path;

use gobby_sessions::transcript_service::{HubTranscripts, HubTranscriptsSource};
use gobby_sessions::transcripts::paths::TranscriptFolders;
use tokio::sync::watch;

use super::*;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::lifecycle::worker_ops::tests::{Answer, rig};
use crate::terminal_tools::{TerminalTranscripts, family};

const NESTED_USER: &str = "27055000-0000-4000-8000-000000000001";
const NESTED_MACHINE: &str = "27055000-0000-4000-8000-000000000002";
const TARGET: &str = "27055000-0000-4000-8000-000000000003";
const TERMINAL: &str = "27055000-0000-4000-8000-000000000004";

/// Seeds `SESSION` in `PROJECT` and `TARGET` in `target_project`, both on one machine.
async fn seed(hub: &Hub, target_project: &str) {
    hub.client
        .batch_execute(&format!(
            "INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'nested-capture')
               ON CONFLICT (id) DO NOTHING;
             INSERT INTO users (id, email, name, password_hash)
             VALUES ('{NESTED_USER}', 'nested-capture@example.test', 'Fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id)
             VALUES ('{NESTED_MACHINE}', 'nested-capture', '{NESTED_USER}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ('{SESSION}', 'nested-caller', '{NESTED_MACHINE}', 'codex', '{PROJECT}',
                       'active'),
                    ('{TARGET}', 'nested-target', '{NESTED_MACHINE}', 'codex',
                       '{target_project}', 'active');"
        ))
        .await
        .expect("the nested capture fixture rows");
}

/// A live terminal of `project` bound to `session`.
async fn live_terminal(hub: &Hub, project: &str, session: &str) {
    hub.client
        .batch_execute(&format!(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
               locator, locator_key, host_epoch, rows, cols, project_id, session_id)
             VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'nested-terminal',
               '{NESTED_MACHINE}', '{{\"host_terminal_id\":\"nested-host-terminal\"}}',
               'nested-host-terminal', 'nested-host-epoch', 24, 80, '{project}',
               '{session}');"
        ))
        .await
        .expect("the live terminal row");
}

/// The nested answer for `capture_output` of `target` and the worker ops it ran.
async fn nested_capture(
    hub: &Hub,
    target: &str,
    transcripts: Option<HubTranscripts>,
) -> (Result<Value, InProcessDispatchError>, Vec<String>) {
    nested_call(
        hub_pool(hub.url()),
        "capture_output",
        json!({"session_id": target, "lines": 6}),
        transcripts,
    )
    .await
}

/// The nested answer for the real terminal family's `tool` over `pool`, called with `args`
/// under the session bearer's receipt, and the worker ops it ran.
async fn nested_call(
    pool: Pool,
    tool: &str,
    args: Value,
    transcripts: Option<HubTranscripts>,
) -> (Result<Value, InProcessDispatchError>, Vec<String>) {
    let script = rig([Answer::Reply(
        json!({"_type": "SnapshotResult", "text": "captured",
        "truncated": false, "dropped_bytes": null, "total_bytes": null}),
    )]);
    let ops = WorkerOps::new(watch::channel(Some(script.ops.clone())).1);
    let bound_transcripts = TerminalTranscripts::default();
    let source: HubTranscriptsSource = Arc::new(move || transcripts.clone());
    bound_transcripts.bind(source);
    let registry = ToolRegistry::new(vec![family(Arc::new(pool), ops, bound_transcripts, None)])
        .expect("the terminal family registers");
    // Production gives every Native entry the gateway's rule pass (serve.rs `backend_table`);
    // a nested call never consults it, which `policy.runs()` below pins.
    let policy = Arc::new(Counting::default());
    let table = BackendTable::new(
        ["capture_output", "send_keys", "send_wake"].map(|name| {
            (
                ToolKey::new(gobby_sessions::mcp::SERVER, name),
                Backend::Native,
            )
        }),
        Some(Arc::clone(&policy) as Arc<dyn PreDispatch>),
    )
    .expect("the terminal table");
    let tools = Arc::new(NativeTools::new(
        registry,
        table,
        Arc::new(CountingSessions::default()) as Arc<dyn CallerSessions>,
    ));
    let parts = admitted(&session_bearer());
    let scope = scope_for(&parts, &failing_pool()).await;
    let bound = match bind_verified_dispatch(&parts, &scope) {
        Ok(bound) => bound,
        Err(error) => panic!("a verified session bearer must mint a receipt, got {error:?}"),
    };
    let Value::Object(args) = args else {
        panic!("nested fixture arguments are an object")
    };
    let answer = NativeDispatch::new(Arc::downgrade(&tools))
        .call(gobby_sessions::mcp::SERVER, tool, args, bound.authority())
        .await;
    assert_eq!(policy.runs(), 0, "a nested {tool} raises no rule pass");
    let ops = script
        .worker
        .frames()
        .into_iter()
        .map(|(op, _)| op)
        .collect();
    (answer, ops)
}

fn outside_scope() -> Result<Value, InProcessDispatchError> {
    Ok(json!({"success": false, "error_code": "forbidden",
        "error": format!("Session {TARGET} is outside the caller's project and agent tree")}))
}

#[tokio::test]
async fn a_nested_capture_of_a_live_pane_outside_the_callers_scope_is_refused() {
    let Some(hub) = Hub::open().await else {
        return;
    };
    let other = hub.other_project.to_string();
    seed(&hub, &other).await;
    live_terminal(&hub, &other, TARGET).await;

    let (answer, ops) = nested_capture(&hub, TARGET, None).await;

    assert_eq!(answer, outside_scope());
    assert!(ops.is_empty(), "no pane read: {ops:?}");
}

#[tokio::test]
async fn a_nested_capture_of_a_transcript_outside_the_callers_scope_is_refused() {
    let Some(hub) = Hub::open().await else {
        return;
    };
    let other = hub.other_project.to_string();
    seed(&hub, &other).await;
    let home = tempfile::tempdir().expect("a transcript home");
    let path = transcript(home.path());
    hub.client
        .execute(
            "UPDATE sessions SET transcript_path = $1 WHERE id = $2::text::uuid",
            &[&path.to_str().expect("a UTF-8 transcript path"), &TARGET],
        )
        .await
        .expect("the stored transcript path");
    let transcripts = HubTranscripts {
        hub: Uuid::parse_str(NESTED_MACHINE).expect("the machine id"),
        folders: TranscriptFolders::new(home.path(), None),
    };

    let (answer, ops) = nested_capture(&hub, TARGET, Some(transcripts)).await;

    assert_eq!(answer, outside_scope());
    assert!(ops.is_empty(), "no pane read: {ops:?}");
}

#[tokio::test]
async fn a_nested_capture_reads_the_callers_own_session_project_and_agent_tree() {
    let mut outcomes = Vec::new();
    for case in ["own session", "same project", "ancestor", "descendant"] {
        let Some(hub) = Hub::open().await else {
            return;
        };
        let other = hub.other_project.to_string();
        let (target_project, target, link) = match case {
            "own session" => (other.as_str(), SESSION, String::new()),
            "same project" => (PROJECT, TARGET, String::new()),
            "ancestor" => (
                other.as_str(),
                TARGET,
                format!(
                    "UPDATE sessions SET parent_session_id = '{TARGET}' WHERE id = '{SESSION}'"
                ),
            ),
            _ => (
                other.as_str(),
                TARGET,
                format!(
                    "UPDATE sessions SET parent_session_id = '{SESSION}' WHERE id = '{TARGET}'"
                ),
            ),
        };
        seed(&hub, target_project).await;
        hub.client
            .batch_execute(&link)
            .await
            .expect("the agent tree link");
        live_terminal(&hub, target_project, target).await;

        let (answer, ops) = nested_capture(&hub, target, None).await;
        outcomes.push((case, answer, ops));
    }
    // The in-process gateway strips `success: true` from a nested answer
    // (route_tests.rs:1264-1268, intercept.rs:851-857).
    let read = json!({"output": "captured", "via": "native",
        "truncated": false, "dropped_bytes": null, "total_bytes": null});
    let expected: Vec<_> = outcomes
        .iter()
        .map(|(case, _, _)| (*case, Ok(read.clone()), vec!["capture_terminal".to_owned()]))
        .collect();
    assert_eq!(outcomes, expected);
}

/// Guard: the terminal family registers send_keys and send_wake as writing tools, so the
/// read-only gate refuses them nested before any handler, scope check or worker op runs. A
/// later read-only flip would open a nested path past the scope rule, and this row fails. The
/// pool never connects, so no hub is needed.
#[tokio::test]
async fn a_nested_send_keys_or_send_wake_is_refused_by_the_read_only_gate() {
    let mut answers = Vec::new();
    for (tool, args) in [
        (
            "send_keys",
            json!({"session_id": TARGET, "keys": "example", "idempotency_key": "nested-key"}),
        ),
        ("send_wake", json!({"session_id": TARGET})),
    ] {
        let (answer, ops) = nested_call(failing_pool(), tool, args, None).await;
        answers.push((tool, answer, ops));
    }
    assert_eq!(
        answers,
        [
            (
                "send_keys",
                Err(InProcessDispatchError::Unauthorized),
                Vec::new()
            ),
            (
                "send_wake",
                Err(InProcessDispatchError::Unauthorized),
                Vec::new()
            ),
        ]
    );
}

/// A readable codex transcript under `home`.
fn transcript(home: &Path) -> std::path::PathBuf {
    let day = home.join(".codex/sessions/2026/12/17");
    std::fs::create_dir_all(&day).expect("the transcript folder");
    let path = day.join("transcript.jsonl");
    std::fs::write(&path, "private text\n").expect("the transcript file");
    path
}

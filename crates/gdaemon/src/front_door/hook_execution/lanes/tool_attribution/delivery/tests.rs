use std::io;
use std::sync::Mutex;
use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::engine::FactReads;
use gobby_workflows::engine::observers::Read;
use gobby_workflows::event::SessionSource;
use serde_json::json;
use time::OffsetDateTime;

use super::*;
use crate::front_door::hook_runtime::git_operation_ownership::{
    GitOperationError, GitOperationHost,
};

const HUB: Uuid = Uuid::from_u128(0x5124_0000_0000_4000_8000_0000_0000_0001);
const NODE: Uuid = Uuid::from_u128(0x5124_0000_0000_4000_8000_0000_0000_0002);
const PROJECT: Uuid = Uuid::from_u128(0x5124_0000_0000_4000_8000_0000_0000_0004);
const SESSION: Uuid = Uuid::from_u128(0x5124_0000_0000_4000_8000_0000_0000_0005);
const FOREIGN: Uuid = Uuid::from_u128(0x5124_0000_0000_4000_8000_0000_0000_0006);
const EXTERNAL: &str = "tool-delivery-external";

/// A log writer that keeps every line.
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("poisoned"))?
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Logs {
    fn text(&self) -> String {
        self.0
            .lock()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    }
}

fn logged<T>(case: impl FnOnce() -> T) -> (T, String) {
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let result = tracing::subscriber::with_default(subscriber, case);
    (result, logs.text())
}

fn binding() -> WakeBinding<'static> {
    WakeBinding {
        session: SESSION,
        scope: HookMutationScope {
            machine_id: HUB,
            project_id: PROJECT,
        },
        source: "claude",
        external_id: EXTERNAL,
    }
}

fn delivery(scope: EpochScope, deadline: Instant) -> ToolDelivery<'static> {
    ToolDelivery {
        edit_trigger: None,
        binding: Some(binding()),
        project: PROJECT,
        scope,
        deadline,
    }
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

fn event(data: Value, metadata: Value) -> HookEvent {
    HookEvent {
        event_type: HookEventType::BeforeTool,
        source: SessionSource::Claude,
        session_id: EXTERNAL.into(),
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data: data.as_object().cloned().unwrap_or_default(),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: metadata.as_object().cloned().unwrap_or_default(),
        lifecycle: Default::default(),
    }
}

/// 23402 condition (a): a catalog that cannot be loaded logs one fixed line, naming no file and
/// quoting no content, and routes nothing.
#[test]
fn a_broken_catalog_logs_its_fixed_text_and_routes_nothing() {
    let key = format!("skills/{ROUTER}/catalog.json");
    let broken: &[u8] = b"{\"capabilities\": [\"payload-secret\"";

    let (catalog, logs) = logged(|| bundled_catalog([(key.as_str(), broken)]));

    assert_eq!(catalog, "");
    let lines: Vec<&str> = logs.lines().collect();
    assert_eq!(lines.len(), 1, "{logs}");
    assert!(
        lines[0].contains("WARN") && lines[0].ends_with(CATALOG_UNAVAILABLE),
        "{logs}"
    );
    assert!(
        !logs.contains("catalog.json") && !logs.contains("payload-secret"),
        "{logs}"
    );
}

/// The bundled router catalog loads, quietly.
#[test]
fn the_bundled_catalog_loads() {
    let (catalog, logs) = logged(|| bundled_catalog(bundled_skill_files()));

    assert!(
        serde_json::from_str::<Value>(catalog).is_ok_and(|value| value.is_object()),
        "{catalog}"
    );
    assert_eq!(logs, "");
}

/// 23402 R1 conditions 5 and 6: the project is the door's and the execution id is the adapter's
/// typed request id; a payload's own project, verification id or session changes neither.
#[test]
fn the_admission_takes_the_project_and_execution_id_from_the_door() {
    let mut call = event(
        json!({
            "tool_name": "Read",
            "project_id": FOREIGN.to_string(),
            "verification_execution_id": "forged-call",
        }),
        json!({}),
    );
    call.project_id = Some(FOREIGN.to_string());
    call.lifecycle.request_id = Some("typed-call".into());

    let admitted = admission(&call, delivery(EpochScope::Local, soon()));

    assert_eq!(admitted.project_id, Some(PROJECT.to_string()));
    assert_eq!(admitted.session_id, Some(SESSION));
    assert_eq!(admitted.execution_id.as_deref(), Some("typed-call"));
    assert!(!admitted.node_origin);

    call.lifecycle.request_id = None;
    let unbound = ToolDelivery {
        binding: None,
        ..delivery(EpochScope::Remote(NODE), soon())
    };
    let admitted = admission(&call, unbound);
    assert_eq!(admitted.execution_id, None);
    assert_eq!(admitted.session_id, None);
    assert!(admitted.node_origin);
}

/// A list of Git roots, even an empty one, asks for Git ownership; no list, or a value that is
/// not a list, asks for none.
#[test]
fn the_admission_keeps_an_empty_root_list_apart_from_none() {
    for (roots, expected) in [
        (Some(json!(["/repo", 7])), Some(vec!["/repo".to_owned()])),
        (Some(json!([])), Some(Vec::new())),
        (Some(json!("/repo")), None),
        (None, None),
    ] {
        let mut data = json!({"tool_name": "Bash"});
        if let Some(roots) = &roots {
            data["canonical_git_operation_roots"] = roots.clone();
        }

        let admitted = admission(&event(data, json!({})), delivery(EpochScope::Local, soon()));

        assert_eq!(admitted.git_operation_roots, expected, "{roots:?}");
    }
}

/// The translator's facts reach the admission as it set them.
#[test]
fn the_admission_reads_the_translator_facts() {
    let call = event(
        json!({"tool_name": "Bash", "canonical_read_only": true}),
        json!({
            "_native_shell_cwd_unproven": true,
            "_native_shell_read_only": true,
            "_native_shell_cwd_refusal": "detail",
            "_native_hook_type": "PreToolUse",
            "_native_subagent_binding": true,
        }),
    );

    let admitted = admission(&call, delivery(EpochScope::Local, soon()));

    assert!(matches!(
        admitted.shell_cwd,
        ShellCwdProof::Unproven { read_only: true, detail: Some(ref detail) } if detail == "detail"
    ));
    assert!(admitted.native_pre_tool_use);
    assert!(admitted.grok_subagent_bound);
    assert!(admitted.canonical_read_only);
    assert!(admitted.has_progress_tracker && admitted.has_ownership_store);

    let plain = admission(
        &event(
            json!({"tool_name": "Bash"}),
            json!({"_native_hook_type": "PostToolUse"}),
        ),
        delivery(EpochScope::Local, soon()),
    );
    assert!(matches!(
        plain.shell_cwd,
        ShellCwdProof::ProvenOrNotApplicable
    ));
    assert!(!plain.native_pre_tool_use && !plain.grok_subagent_bound);
    assert!(!plain.canonical_read_only);
}

/// Only a node's shell call or named edit is a write the node cannot attribute.
#[test]
fn only_a_shell_call_or_named_edit_writes() {
    for (tool, expected) in [
        ("Bash", true),
        ("Edit", true),
        ("Read", false),
        ("Skill", false),
    ] {
        assert_eq!(
            writes(&event(json!({"tool_name": tool}), json!({}))),
            expected,
            "{tool}"
        );
    }
}

fn database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES
            ('51240000-0000-4000-8000-000000000003', 'tool-delivery@example.invalid', 'Fixture',
             'unused');
         INSERT INTO machines (id, owner_user_id) VALUES
            ('51240000-0000-4000-8000-000000000001', '51240000-0000-4000-8000-000000000003'),
            ('51240000-0000-4000-8000-000000000002', '51240000-0000-4000-8000-000000000003');
         INSERT INTO projects (id, name) VALUES
            ('51240000-0000-4000-8000-000000000004', 'tool-delivery-fixture');
         INSERT INTO sessions
            (id, external_id, machine_id, source, project_id, status, session_type)
         VALUES ('51240000-0000-4000-8000-000000000005', 'tool-delivery-external',
            '51240000-0000-4000-8000-000000000001', 'claude',
            '51240000-0000-4000-8000-000000000004', 'active', 'terminal');
         INSERT INTO session_variables (session_id, variables)
         VALUES ('51240000-0000-4000-8000-000000000005',
            '{\"git_operation_ownership\": {\"/repo\": {\"call_id\": \"call\", \"pending\": true}}}');",
    )?;
    Ok(database)
}

/// Run one case against a fresh migrated database holding the session on the hub.
fn with_pool<F>(case: F) -> anyhow::Result<()>
where
    F: AsyncFnOnce(&Arc<Pool>) -> anyhow::Result<()>,
{
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-tool-delivery-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            case(&pool).await
        })
}

fn scope(session: Uuid, machine: Uuid) -> GitOperationScope {
    GitOperationScope {
        session_id: session,
        machine_id: machine,
    }
}

/// 23402 condition (b): the Git host reads the delivery's own session on the delivery's own
/// machine; a foreign session or machine reads nothing.
#[test]
fn the_git_host_reads_only_the_delivery_session_and_machine() -> anyhow::Result<()> {
    with_pool(async |pool| {
        let local = delivery(EpochScope::Local, soon());
        let reads = fact_reads(pool, HUB, local);
        let host = git_host(pool, &reads, HUB, local);

        let own = host.read_entries(scope(SESSION, HUB)).await;
        assert!(
            own.as_ref()
                .is_ok_and(|entries| entries.contains_key("/repo")),
            "{own:?}"
        );
        for foreign in [scope(FOREIGN, HUB), scope(SESSION, NODE)] {
            assert_eq!(
                host.read_entries(foreign).await,
                Err(GitOperationError::Unavailable),
                "{foreign:?}"
            );
        }

        // The same session delivered from a node: the host is the node's, so it reads nothing
        // of the session on the hub.
        let remote = delivery(EpochScope::Remote(NODE), soon());
        let reads = fact_reads(pool, HUB, remote);
        let host = git_host(pool, &reads, HUB, remote);
        for asked in [scope(SESSION, NODE), scope(SESSION, HUB)] {
            assert_eq!(
                host.read_entries(asked).await,
                Err(GitOperationError::Unavailable),
                "{asked:?}"
            );
        }
        Ok(())
    })
}

/// 23402 condition (b): the fact reads answer only for the delivery's session and project.
#[test]
fn the_fact_reads_answer_only_the_delivery_session_and_project() -> anyhow::Result<()> {
    with_pool(async |pool| {
        let reads = fact_reads(pool, HUB, delivery(EpochScope::Local, soon()));
        let session = SESSION.to_string();
        let project = PROJECT.to_string();

        assert!(matches!(
            reads.active_coordination_wait_count(&session).await,
            Read::Available(0)
        ));
        assert!(matches!(
            reads
                .active_coordination_wait_count(&FOREIGN.to_string())
                .await,
            Read::Unavailable
        ));
        // No worktree row names the branch: an answer for the own project, unlike a foreign one.
        assert!(matches!(
            reads.worktree_branch_owner(&project, "feature").await,
            Read::Missing
        ));
        assert!(matches!(
            reads
                .worktree_branch_owner(&FOREIGN.to_string(), "feature")
                .await,
            Read::Unavailable
        ));
        Ok(())
    })
}

#[test]
fn after_tool_shell_cutoff_uses_configured_reserve() {
    let now = Instant::now();
    let delivery_deadline = now + Duration::from_secs(3);
    let cutoff = |reserve: f64| {
        let values = Map::from_iter([("hooks.blocking_call_reserve".into(), json!(reserve))]);
        shell_settlement_cutoff(delivery_deadline, &values)
    };
    assert_eq!(cutoff(0.25), delivery_deadline - Duration::from_millis(250));
    assert_eq!(cutoff(0.0), delivery_deadline);
    assert!(cutoff(4.0) <= Instant::now());
    assert_eq!(
        shell_settlement_cutoff(delivery_deadline, &Map::new()),
        delivery_deadline - Duration::from_secs(2),
    );
}

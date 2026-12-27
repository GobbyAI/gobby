//! Native agent tool contracts through the production MCP registry.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::Extensions;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolError, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_terminals::{
    WorkspaceEventScope, WorkspaceOpError, WorkspaceRead, WorkspaceReadPorts,
    WorkspaceReadSelection, WorkspaceReadSnapshot,
};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::fixture_database::migrated_database;

const PROJECT: &str = "a3100000-0000-4000-8000-000000000001";
const OTHER_PROJECT: &str = "a3100000-0000-4000-8000-000000000002";
const SESSION: &str = "a3200000-0000-4000-8000-000000000001";
const MISSING_SESSION: &str = "a3200000-0000-4000-8000-000000000002";
const RECIPIENT: &str = "a3200000-0000-4000-8000-000000000003";
const BYSTANDER: &str = "a3200000-0000-4000-8000-000000000004";
const PROJECT_NAME: &str = "fixture-definition-project";
const DEFINITION: &str = "fixture-mcp-definition";

#[test]
fn send_attachment_persists_one_document_through_native_mcp() {
    const DOCUMENT: &str = "Résumé\n";

    fixture(async |pool, registry| {
        seed_attachment_seat(&pool, RECIPIENT, 2, "idle").await;
        seed_attachment_seat(&pool, BYSTANDER, 3, "idle").await;

        // Invoke only the native registry so a Python fallback cannot satisfy the test.
        let response = registry
            .call(
                "gobby-agents",
                "send_attachment",
                attachment_context(SESSION),
                json!({
                    "target": "session",
                    "target_id": RECIPIENT,
                    "content": "Attached notes",
                    "filename": "notes.md",
                    "document": DOCUMENT,
                    "wake": false
                }),
            )
            .await;
        assert!(
            matches!(&response, Ok(answer) if answer["success"] == true),
            "native send_attachment must succeed: {response:?}"
        );
        let answer = response.expect("successful attachment response");
        assert_eq!(answer["target"], "session");
        assert_eq!(answer["target_id"], RECIPIENT);
        assert_eq!(answer["recipient_count"], 1);
        assert_eq!(answer["delivery_status"], "sent");
        assert_eq!(answer["attachment"]["filename"], "notes.md");
        assert_eq!(answer["attachment"]["media_type"], "text/markdown");
        assert_eq!(answer["attachment"]["size_bytes"], DOCUMENT.len());
        assert!(answer["attachment"].get("content").is_none());

        let ids = answer["message_ids"].as_array().expect("message IDs");
        assert_eq!(ids.len(), 1);
        let id = ids[0].as_str().expect("message ID");
        let rows = pool
            .get()
            .await
            .expect("read committed attachment connection")
            .query(
                "SELECT a.message_id::text, m.from_session::text, m.to_session::text,
                        a.content, m.metadata_json ->> 'wake_requested', a.sha256
                   FROM inter_session_attachments a
                   JOIN inter_session_messages m ON m.id = a.message_id",
                &[],
            )
            .await
            .expect("read committed attachments");
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.get::<_, String>(0), id);
        assert_eq!(row.get::<_, String>(1), SESSION);
        assert_eq!(row.get::<_, String>(2), RECIPIENT);
        assert_eq!(row.get::<_, String>(3), DOCUMENT);
        assert_eq!(row.get::<_, String>(4), "false");
        assert_eq!(answer["attachment"]["sha256"], row.get::<_, String>(5));

        let expected = json!({"success": true, "attachment": {
            "message_id": id, "filename": "notes.md", "media_type": "text/markdown",
            "size_bytes": DOCUMENT.len(), "sha256": answer["attachment"]["sha256"], "content": DOCUMENT,
        }});
        for participant in [SESSION, RECIPIENT] {
            assert_eq!(
                get_attachment(&registry, attachment_context(participant), id).await,
                expected
            );
        }
        let not_found = json!({
            "success": false,
            "error": "No attachment for that message ID is readable by this session.",
            "error_code": "attachment_not_found",
        });
        let mut mismatch = attachment_context(BYSTANDER);
        mismatch.session_id = Some(RECIPIENT.into());
        for (context, message_id) in [
            (mismatch, id),
            (attachment_context(BYSTANDER), id),
            (attachment_context(SESSION), "not-a-uuid"),
            (attachment_context(SESSION), MISSING_SESSION),
        ] {
            assert_eq!(
                get_attachment(&registry, context, message_id).await,
                not_found
            );
        }
        assert_eq!(
            get_attachment(&registry, ToolContext::default(), id).await,
            json!({"success": false, "error": "No calling session is available for attachment retrieval.",
                "error_code": "missing_session_context"}),
        );
    });
}

#[test]
fn send_attachment_reports_a_non_live_recipient_when_wake_is_requested() {
    fixture(async |pool, registry| {
        seed_attachment_seat(&pool, RECIPIENT, 2, "expired").await;
        let answer = registry
            .call(
                "gobby-agents",
                "send_attachment",
                attachment_context(SESSION),
                json!({
                    "target": "session", "target_id": RECIPIENT, "content": "Attached notes",
                    "filename": "notes.md", "document": "notes", "wake": true,
                }),
            )
            .await
            .expect("attachment tool answer");
        assert_eq!(answer["success"], true);
        assert_eq!(answer["delivery_status"], "sent_recipient_not_live");
        assert_eq!(answer["recipient_status"], "expired");
        let id = answer["message_ids"][0]
            .as_str()
            .expect("committed message ID");
        assert_eq!(
            get_attachment(&registry, attachment_context(RECIPIENT), id).await["success"],
            true
        );
    });
}

#[test]
fn send_attachment_project_fanout_has_one_copy_per_message() {
    fixture(async |pool, registry| {
        seed_attachment_seat(&pool, RECIPIENT, 2, "idle").await;
        seed_attachment_seat(&pool, BYSTANDER, 3, "idle").await;
        let result = registry
            .call(
                "gobby-agents",
                "send_attachment",
                attachment_context(SESSION),
                json!({
                    "target": "project", "content": "Attached notes", "filename": "notes.txt",
                    "document": "notes", "media_type": "text/plain", "brief": false,
                }),
            )
            .await
            .expect("attachment tool answer");
        assert_eq!(result["success"], true);
        assert_eq!(
            result["recipient_session_ids"],
            json!([RECIPIENT, BYSTANDER])
        );
        assert_eq!(result["message"], Value::Null);
        assert_eq!(result["wake_results"], json!([]));
        let ids = result["message_ids"]
            .as_array()
            .expect("fanout message IDs");
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        for (id, session) in ids.iter().zip([RECIPIENT, BYSTANDER]) {
            let id = id.as_str().expect("fanout message ID");
            let answer = get_attachment(&registry, attachment_context(session), id).await;
            assert_eq!(answer["attachment"]["message_id"], id);
            assert_eq!(answer["attachment"]["content"], "notes");
        }
    });
}

#[test]
fn send_attachment_refuses_the_default_empty_draft_before_sending() {
    fixture(async |pool, registry| {
        let answer = registry
            .call(
                "gobby-agents",
                "send_attachment",
                attachment_context(SESSION),
                json!({}),
            )
            .await
            .expect("attachment tool answer");
        assert_eq!(answer["success"], false);
        assert_eq!(answer["error_code"], "attachment_invalid_filename");
        let row = pool.get().await.expect("read mailbox connection").query_one(
            "SELECT (SELECT count(*) FROM inter_session_messages), (SELECT count(*) FROM inter_session_attachments)",
            &[],
        ).await.expect("read mailbox counts");
        assert_eq!((row.get::<_, i64>(0), row.get::<_, i64>(1)), (0, 0));
    });
}

fn attachment_context(session: &str) -> ToolContext {
    ToolContext {
        session_id: Some(session.into()),
        project_id: Some(PROJECT.into()),
        caller: Some(ToolCaller::Session {
            session_id: session.into(),
            user_id: None,
            project_id: PROJECT.into(),
        }),
        ..ToolContext::default()
    }
}

#[tokio::test]
async fn native_message_history_refuses_invalid_direction() {
    let registry = registry(super::lazy_pool());
    let answer = registry
        .call(
            "gobby-agents",
            "get_inter_session_messages",
            attachment_context(SESSION),
            json!({"target_session_id": SESSION, "direction": "sideways"}),
        )
        .await
        .expect("native message history tool answer");
    assert_eq!(answer["success"], false);
    assert_eq!(answer["error_code"], "invalid_direction");
}

#[test]
fn native_message_reads_preserve_pending_delivery() {
    fixture(async |pool, registry| {
        seed_attachment_seat(&pool, RECIPIENT, 2, "idle").await;
        seed_attachment_seat(&pool, BYSTANDER, 3, "idle").await;
        let sent = registry
            .call(
                "gobby-agents",
                "send_message",
                attachment_context(SESSION),
                json!({
                    "target": "session", "target_id": RECIPIENT, "content": "  Still pending\n",
                    "wake": false, "metadata": {"signoff_message": "Résumé", "sample": 1.0e-6},
                }),
            )
            .await
            .expect("native send_message tool answer");
        assert_eq!(sent["success"], true);
        assert_eq!(sent["delivery_status"], "sent");
        let id = sent["message_ids"][0]
            .as_str()
            .expect("committed message ID");

        for participant in [SESSION, RECIPIENT] {
            let read = registry
                .call(
                    "gobby-agents",
                    "get_inter_session_message",
                    attachment_context(participant),
                    json!({"message_id": id}),
                )
                .await
                .expect("native single message tool answer");
            assert_eq!(read["success"], true);
            assert_eq!(read["message"]["content"], "  Still pending\n");
            assert_eq!(read["message"].get("delivered_at"), Some(&Value::Null));
            assert_eq!(read["message"]["has_signoff"], true);
            assert_eq!(read["message"]["signoff_message"], "Résumé");
            assert_eq!(
                read["message"]["metadata_json"],
                r#"{"sample":1e-06,"signoff_message":"Résumé","wake_requested":false}"#
            );
        }

        let denied = registry
            .call(
                "gobby-agents",
                "get_inter_session_message",
                attachment_context(BYSTANDER),
                json!({"message_id": id}),
            )
            .await
            .expect("native single message refusal");
        assert_eq!(denied["error_code"], "message_access_denied");

        for _ in 0..2 {
            let history = registry
                .call(
                    "gobby-agents",
                    "get_inter_session_messages",
                    attachment_context(RECIPIENT),
                    json!({"target_session_id": RECIPIENT, "direction": "received", "undelivered_only": true}),
                )
                .await
                .expect("native message history tool answer");
            assert_eq!(history["count"], 1);
            assert_eq!(history["messages"][0]["id"], id);
        }
    });
}

#[test]
fn native_message_send_checks_caller_and_preserves_wake_defaults() {
    const FOREIGN: &str = "a3200000-0000-4000-8000-000000000005";
    fixture(async |pool, registry| {
        seed_attachment_seat(&pool, RECIPIENT, 2, "expired").await;
        seed_attachment_seat(&pool, BYSTANDER, 3, "idle").await;
        seed_attachment_seat(&pool, FOREIGN, 4, "paused").await;
        pool.get()
            .await
            .expect("move foreign fixture connection")
            .execute(
                "UPDATE sessions SET project_id = $2::text::uuid WHERE id = $1::text::uuid",
                &[&FOREIGN, &OTHER_PROJECT],
            )
            .await
            .expect("place foreign fixture in another project");
        let context = attachment_context(SESSION);
        let blank = registry
            .call(
                "gobby-agents",
                "send_message",
                context.clone(),
                json!({"target": "session", "target_id": RECIPIENT, "content": " \t\n"}),
            )
            .await
            .expect("native blank content refusal");
        assert_eq!(
            blank,
            json!({"success": false, "error": "content is required."})
        );
        for (arguments, code) in [
            (json!({"target": "session"}), "target_id_required"),
            (
                json!({"target": "project", "target_id": RECIPIENT}),
                "target_id_forbidden",
            ),
            (
                json!({"target": "global", "project_id": PROJECT}),
                "project_scope_forbidden",
            ),
            (
                json!({"target": "project", "project_id": PROJECT}),
                "project_scope_forbidden",
            ),
        ] {
            let mut arguments = arguments;
            arguments["content"] = json!("Refused request");
            let refused = registry
                .call("gobby-agents", "send_message", context.clone(), arguments)
                .await
                .expect("native selector refusal");
            assert_eq!(refused["success"], false);
            assert_eq!(refused["error_code"], code);
        }
        let spoofed = registry
            .call(
                "gobby-agents",
                "send_message",
                context.clone(),
                json!({"target": "session", "target_id": RECIPIENT, "from_session": BYSTANDER, "content": "Spoofed"}),
            )
            .await
            .expect("native sender refusal");
        assert_eq!(spoofed["success"], false);
        assert_eq!(spoofed["error_code"], "send_message_sender_mismatch");

        let direct = registry
            .call(
                "gobby-agents",
                "send_message",
                context.clone(),
                json!({"target": "session", "target_id": RECIPIENT, "content": "Direct"}),
            )
            .await
            .expect("native direct send");
        assert_eq!(direct["success"], true);
        assert_eq!(direct["delivery_status"], "sent_recipient_not_live");
        assert_eq!(direct["recipient_status"], "expired");

        for (target, recipients, expected_wakes) in [
            ("project", json!([BYSTANDER]), 0),
            ("global", json!([BYSTANDER, FOREIGN]), 2),
        ] {
            let fanout = registry
                .call(
                    "gobby-agents",
                    "send_message",
                    context.clone(),
                    json!({"target": target, "content": target, "brief": false}),
                )
                .await
                .expect("native fanout send");
            assert_eq!(fanout["success"], true);
            assert_eq!(fanout["recipient_session_ids"], recipients);
            assert_eq!(
                fanout["wake_results"]
                    .as_array()
                    .expect("wake outcomes")
                    .len(),
                expected_wakes
            );
        }

        let declined = registry
            .call(
                "gobby-agents",
                "send_message",
                context.clone(),
                json!({"target": "project", "wake": true, "content": "Queue even without a wake worker"}),
            )
            .await
            .expect("native fanout with declined wake");
        assert_eq!(declined["success"], true);
        assert_eq!(declined["delivery_status"], "sent_with_declined_wakes");

        let history = registry
            .call(
                "gobby-agents",
                "get_inter_session_messages",
                context,
                json!({"target_session_id": BYSTANDER, "direction": "sent"}),
            )
            .await
            .expect("native inspection of another session's history");
        assert_eq!(history["success"], true);
        assert_eq!(history["count"], 0);
    });
}

#[test]
fn native_message_child_reports_to_parent_and_agent_target_reaches_child() {
    const RUN: &str = "a3700000-0000-4000-8000-000000000001";
    fixture(async |pool, registry| {
        seed_attachment_seat(&pool, RECIPIENT, 2, "idle").await;
        let client = pool.get().await.expect("seed child run connection");
        client
            .batch_execute(&format!(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                         provider, prompt, status)
                 SELECT '{RUN}', machine_id, id, '{RECIPIENT}', 'claude', 'Fixture', 'running'
                   FROM sessions WHERE id = '{SESSION}';
                 UPDATE sessions SET parent_session_id = '{SESSION}', agent_depth = 1,
                                     agent_run_id = '{RUN}' WHERE id = '{RECIPIENT}';"
            ))
            .await
            .expect("seed child and run");
        drop(client);

        let report = registry
            .call(
                "gobby-agents",
                "send_message",
                attachment_context(RECIPIENT),
                json!({"content": "Child report", "wake": false, "brief": false}),
            )
            .await
            .expect("native implicit parent send");
        assert_eq!(report["success"], true);
        assert_eq!(report["target"], "parent");
        assert_eq!(report["recipient_session_ids"], json!([SESSION]));

        let result: String = pool
            .get()
            .await
            .expect("read child run connection")
            .query_one(
                "SELECT result FROM agent_runs WHERE id = $1::text::uuid",
                &[&RUN],
            )
            .await
            .expect("child run row")
            .get(0);
        assert_eq!(result, "Child report");

        let reply = registry
            .call(
                "gobby-agents",
                "send_message",
                attachment_context(SESSION),
                json!({"target": "agent", "target_id": RUN, "content": "Parent reply", "wake": false, "brief": false}),
            )
            .await
            .expect("native agent run send");
        assert_eq!(reply["success"], true);
        assert_eq!(reply["target"], "agent");
        assert_eq!(reply["recipient_session_ids"], json!([RECIPIENT]));

        let client = pool.get().await.expect("gate recipient connection");
        client
            .execute(
                "UPDATE agent_definitions SET definition_json = definition_json || $2::jsonb
                 WHERE name = $1",
                &[
                    &DEFINITION,
                    &json!({"message_sender_capabilities": ["fixture-report-capability"]}),
                ],
            )
            .await
            .expect("restrict parent recipient");
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
                &[&SESSION, &json!({"_agent_type": DEFINITION})],
            )
            .await
            .expect("bind parent recipient definition");
        drop(client);
        let refused = registry
            .call(
                "gobby-agents",
                "send_message",
                attachment_context(RECIPIENT),
                json!({"target": "parent", "content": "Refused child report", "wake": false}),
            )
            .await
            .expect("native recipient capability refusal");
        assert_eq!(refused["success"], false);
        assert_eq!(refused["error_code"], "message_recipient_not_allowed");
        assert_eq!(refused["message_ids"], json!([]));
    });
}

#[test]
fn native_message_send_refuses_lost_and_replaced_leases() {
    use gobby_core::write_fence::WriteFence;

    const DEPLOYMENT: &str = "message-tool-fixture";
    fixture(async |pool, registry| {
        seed_attachment_seat(&pool, RECIPIENT, 2, "idle").await;
        pool.get()
            .await
            .expect("seed fence connection")
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 2, 'fixture')",
                &[&DEPLOYMENT],
            )
            .await
            .expect("seed current lease epoch");

        pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
        pool.revoke_fence();
        for replaced in [false, true] {
            if replaced {
                pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
            }
            let response = registry
                .call(
                    "gobby-agents",
                    "send_message",
                    attachment_context(SESSION),
                    json!({"target": "session", "target_id": RECIPIENT, "content": "Stale send", "wake": false}),
                )
                .await
                .expect("native stale lease refusal");
            assert_eq!(response["success"], false);
        }

        let count: i64 = pool
            .get()
            .await
            .expect("read mailbox connection")
            .query_one("SELECT count(*) FROM inter_session_messages", &[])
            .await
            .expect("mailbox count")
            .get(0);
        assert_eq!(count, 0);
    });
}

async fn seed_attachment_seat(pool: &Pool, id: &str, seq: i32, status: &str) {
    pool.get()
        .await
        .expect("seed recipient connection")
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             SELECT $1::text::uuid, $1::text, machine_id, source, project_id, $3::int, $4
               FROM sessions WHERE id = $2::text::uuid",
            &[&id, &SESSION, &seq, &status],
        )
        .await
        .expect("seed attachment recipient");
}

async fn get_attachment(registry: &ToolRegistry, context: ToolContext, id: &str) -> Value {
    registry
        .call(
            "gobby-agents",
            "get_attachment",
            context,
            json!({"message_id": id}),
        )
        .await
        .expect("attachment read answer")
}

fn registry(pool: Arc<Pool>) -> ToolRegistry {
    registry_with(pool, &mut Extensions::new())
}

fn registry_with(pool: Arc<Pool>, services: &mut Extensions) -> ToolRegistry {
    production_registry(&mut ServeDeps {
        composer_release: None,
        pool,
        services,
        #[cfg(unix)]
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    })
    .expect("production MCP registry")
}

fn fixture(test: impl AsyncFnOnce(Arc<Pool>, ToolRegistry)) {
    fixture_with(Extensions::new(), test);
}

fn fixture_with(mut services: Extensions, test: impl AsyncFnOnce(Arc<Pool>, ToolRegistry)) {
    let url = database_url_for_tests().expect("isolated hub URL");
    let guard =
        check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None).expect("isolated hub");
    let database = migrated_database(&guard).expect("migrate definition activation fixture");
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-apply-definition".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("definition activation fixture pool"),
    );
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("definition activation fixture runtime")
        .block_on(async {
            seed(&pool).await;
            let registry = registry_with(Arc::clone(&pool), &mut services);
            test(pool, registry).await;
        });
    database
        .teardown()
        .expect("drop definition activation fixture");
}

async fn seed(pool: &Pool) {
    let client = pool.get().await.expect("definition fixture connection");
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
               VALUES ('a3400000-0000-4000-8000-000000000001', 'definition@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id)
               VALUES ('a3500000-0000-4000-8000-000000000001', 'definition-fixture', 'a3400000-0000-4000-8000-000000000001');
             INSERT INTO projects (id, name)
               VALUES ('{PROJECT}', '{PROJECT_NAME}'), ('{OTHER_PROJECT}', 'fixture-other-project');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
               VALUES ('{SESSION}', 'definition-session', 'a3500000-0000-4000-8000-000000000001', 'claude', '{PROJECT}', 1, 'active');
             INSERT INTO tasks (id, project_id, title, seq_num)
               VALUES ('a3300000-0000-4000-8000-000000000001', '{PROJECT}', 'Session project task', 7);"
        ))
        .await
        .expect("seed projects, session and task");
    let body = json!({
        "provider": "inherit",
        "surfaces": ["persona"],
        "prompts": {"persona": "Fixture definition."},
        "persistent_workspace": true,
        "workflows": {"rule_selectors": {}}
    });
    client
        .execute(
            "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
             VALUES ('a3600000-0000-4000-8000-000000000001', $1, true, $2, 'custom')",
            &[&DEFINITION, &body],
        )
        .await
        .expect("seed synthetic definition");
}

async fn apply(registry: &ToolRegistry, ctx: ToolContext, args: Value) -> Value {
    registry
        .call("gobby-agents", "apply_agent_definition", ctx, args)
        .await
        .expect("apply_agent_definition answer")
}

fn isolated_home(test_name: &str) -> Option<PathBuf> {
    const CHILD_HOME: &str = "GOBBY_APPLY_DEFINITION_TEST_CHILD_HOME";
    if let Some(base) = std::env::var_os(CHILD_HOME) {
        let expected = PathBuf::from(base).join(".gobby");
        let actual = gobby_core::gobby_home().expect("resolve isolated Gobby home");
        assert_eq!(actual, expected);
        return Some(actual);
    }
    let temp = tempfile::tempdir().expect("temporary definition activation home");
    let (_, module) = module_path!().split_once("::").expect("test module path");
    let name = format!("{module}::{test_name}");
    let output = Command::new(std::env::current_exe().expect("test binary path"))
        .args(["--exact", &name, "--nocapture"])
        .env(CHILD_HOME, temp.path())
        .env("HOME", temp.path())
        .env("USERPROFILE", temp.path())
        .env("GOBBY_HOME", temp.path().join(".gobby"))
        .env_remove("GOBBY_HUB_REHEARSAL_PROFILE")
        .output()
        .expect("run isolated definition activation case");
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "isolated definition activation {name}:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    None
}

#[tokio::test]
async fn apply_agent_definition_requires_session_context() {
    let registry = registry(super::lazy_pool());
    let answer = apply(
        &registry,
        ToolContext::default(),
        json!({"agent": DEFINITION}),
    )
    .await;
    assert_eq!(
        answer,
        json!({"success": false, "error_code": "session_unavailable", "error": "No session context"})
    );
}

#[test]
fn apply_agent_definition_creates_and_stores_the_workspace() {
    let Some(home) = isolated_home("apply_agent_definition_creates_and_stores_the_workspace")
    else {
        return;
    };
    fixture(async |pool, registry| {
        let answer = apply(
            &registry,
            ToolContext {
                session_id: Some(SESSION.into()),
                project_id: Some(OTHER_PROJECT.into()),
                ..ToolContext::default()
            },
            json!({"agent": DEFINITION, "task_id": "#7", "variables": {"fixture_color": "blue"}}),
        )
        .await;
        assert!(answer.get("success").is_none(), "{answer}");
        assert_eq!(answer["status"], "applied");
        assert_eq!(answer["agent"], DEFINITION);

        let expected = home
            .join("agents_workspaces")
            .join(PROJECT_NAME)
            .join(DEFINITION)
            .join("current");
        let client = pool.get().await.expect("read activation variables");
        let row = client
            .query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
                &[&SESSION],
            )
            .await
            .expect("activated session variables");
        let variables: Value = row.get(0);
        assert_eq!(variables["_agent_type"], DEFINITION);
        assert_eq!(variables["assigned_task_id"], "#7");
        assert_eq!(variables["fixture_color"], "blue");
        assert_eq!(
            variables["_agent_workspace_dir"].as_str(),
            Some(expected.to_str().expect("UTF-8 temporary workspace path"))
        );
        assert!(expected.is_dir(), "persistent workspace must exist on disk");
    });
}

#[test]
fn apply_agent_definition_refuses_a_task_without_a_session_project() {
    fixture(async |_, registry| {
        let answer = apply(
            &registry,
            ToolContext {
                session_id: Some(MISSING_SESSION.into()),
                project_id: Some(PROJECT.into()),
                ..ToolContext::default()
            },
            json!({"agent": DEFINITION, "task_id": "#7"}),
        )
        .await;
        assert_eq!(
            answer,
            json!({"success": false, "error_code": "task_unresolved", "error": "The activation task could not be resolved"})
        );
    });
}

#[test]
fn apply_agent_definition_returns_the_fixed_workspace_refusal() {
    let Some(home) = isolated_home("apply_agent_definition_returns_the_fixed_workspace_refusal")
    else {
        return;
    };
    fs::create_dir_all(&home).expect("create temporary Gobby home");
    let blocked = home.join("agents_workspaces");
    fs::write(&blocked, "existing file").expect("block workspace creation inside temporary home");
    fixture(async |_, registry| {
        let answer = apply(
            &registry,
            ToolContext {
                session_id: Some(SESSION.into()),
                ..ToolContext::default()
            },
            json!({"agent": DEFINITION}),
        )
        .await;
        assert_eq!(
            answer,
            json!({"success": false, "error_code": "workspace_unavailable", "error": "Agent workspace is unavailable"})
        );
    });
    assert_eq!(
        fs::read_to_string(blocked).expect("read blocker"),
        "existing file"
    );
}

#[tokio::test]
async fn apply_agent_definition_hides_the_unavailable_hub_endpoint() {
    let registry = registry(super::lazy_pool());
    let error = registry
        .call(
            "gobby-agents",
            "apply_agent_definition",
            ToolContext {
                session_id: Some(SESSION.into()),
                ..ToolContext::default()
            },
            json!({"agent": DEFINITION}),
        )
        .await
        .expect_err("unavailable hub must fail the call");
    let ToolError::Failed { code, message } = error else {
        panic!("expected ToolError::Failed, got {error:?}");
    };
    assert_eq!(code, "EXECUTION_ERROR");
    assert_eq!(message, "The Gobby PostgreSQL hub is unavailable");
}

const LABELED_PANE: Uuid = Uuid::from_u128(0x45600000_0000_4000_8000_000000000003);

/// Workspace ports that report each pane the tool asks to announce, and know no pane.
struct AnnouncedPanes(mpsc::UnboundedSender<Uuid>);

impl WorkspaceReadPorts for AnnouncedPanes {
    fn publish(&self, _: &str, _: WorkspaceEventScope<'_>, _: Value) {}

    fn read(
        &self,
        _: WorkspaceReadSelection,
        _: bool,
    ) -> BoxFut<'_, Result<WorkspaceReadSnapshot, WorkspaceOpError>> {
        panic!("a label announcement reads no snapshot")
    }

    fn pane(&self, pane: Uuid) -> BoxFut<'_, Result<Option<(String, Value)>, WorkspaceOpError>> {
        self.0
            .send(pane)
            .expect("the test reads every announcement");
        Box::pin(async { Ok(None) })
    }
}

/// A pending terminal bound to the session whose pane carries a label.
async fn seed_labeled_pane(pool: &Pool) {
    let terminal = "a4560000-0000-4000-8000-000000000001";
    let workspace = "a4560000-0000-4000-8000-000000000002";
    let tab = "a4560000-0000-4000-8000-000000000004";
    pool.get()
        .await
        .expect("label fixture connection")
        .batch_execute(&format!(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                 project_id, session_id)
               VALUES ('{terminal}', 'native', 'gobby', 'pending', 'fixture-label',
                 'a3500000-0000-4000-8000-000000000001', '{PROJECT}', '{SESSION}');
             INSERT INTO workspaces (id, machine_id, ref, name)
               VALUES ('{workspace}', 'a3500000-0000-4000-8000-000000000001', 0, 'labels');
             INSERT INTO workspace_tabs (id, workspace_id, ref, project_id, position, layout)
               VALUES ('{tab}', '{workspace}', 0, '{PROJECT}', 0,
                 '{{\"kind\": \"pane\", \"pane_id\": \"{LABELED_PANE}\"}}'::jsonb);
             INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label)
               VALUES ('{LABELED_PANE}', '{tab}', 0, '{terminal}', true, 'before');"
        ))
        .await
        .expect("seed a labeled pane");
}

/// A definition change announces each pane whose label it cleared, once, after its commit.
/// Reapplying the same definition clears nothing and a failed change commits nothing, so
/// neither announces (`apply_agent_definition.py:315-317`, `runner_broadcasting.py:142-163`).
#[test]
fn apply_agent_definition_announces_each_cleared_pane_label() {
    if isolated_home("apply_agent_definition_announces_each_cleared_pane_label").is_none() {
        return;
    }
    let (asked, mut announced) = mpsc::unbounded_channel();
    let mut services = Extensions::new();
    services.insert(WorkspaceRead::new(Arc::new(AnnouncedPanes(asked))));
    fixture_with(services, async |pool, registry| {
        seed_labeled_pane(&pool).await;
        let ctx = || ToolContext {
            session_id: Some(SESSION.into()),
            ..ToolContext::default()
        };

        let answer = apply(&registry, ctx(), json!({"agent": DEFINITION})).await;
        assert_eq!(answer["status"], "applied", "{answer}");
        let first = tokio::time::timeout(Duration::from_secs(5), announced.recv()).await;
        assert_eq!(
            first.ok().flatten(),
            Some(LABELED_PANE),
            "the change announces the pane it cleared"
        );

        pool.get()
            .await
            .expect("relabel connection")
            .execute(
                "UPDATE workspace_panes SET label = 'after' WHERE id = $1",
                &[&LABELED_PANE],
            )
            .await
            .expect("relabel the pane");
        apply(&registry, ctx(), json!({"agent": DEFINITION})).await;
        let _ = registry
            .call(
                "gobby-agents",
                "apply_agent_definition",
                ctx(),
                json!({"agent": "fixture-missing-definition"}),
            )
            .await;
        let duplicate = tokio::time::timeout(Duration::from_millis(200), announced.recv()).await;
        assert!(
            duplicate.ok().flatten().is_none(),
            "only the change that cleared a label announces it, once"
        );
    });
}

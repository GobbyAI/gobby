#[path = "support/handoff_python.rs"]
mod handoff_python;
mod support;

use std::sync::Mutex;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::handoff_stage::{
    HandoffStageHost, HandoffTerminal, WebChatHandoff, set_handoff,
};
use serde_json::{Value, json};
use tracing::instrument::WithSubscriber as _;
use uuid::Uuid;

use support::{MACHINE, SESSION, with_fixture, with_session};

const PENDING: &str = "set_handoff_pending";
const RUN: Uuid = Uuid::from_u128(0x32000000000040008000000000000030);

#[derive(Default)]
struct Hosts {
    closed: bool,
    expected_source: Option<&'static str>,
    agy_compact: bool,
    target_missing: bool,
    target_dead: bool,
    interrupt_error: bool,
    refuse_revive: bool,
    web_queued: Option<bool>,
    web_dispatch_failure: bool,
    web_dispatch_refusal: Option<Value>,
    web_dispatches: Mutex<Vec<(Uuid, Uuid, String, Uuid)>>,
}

impl HandoffStageHost for Hosts {
    fn supports_agy_compact(&self, _: Uuid, _: &HandoffTerminal) -> bool {
        self.agy_compact
    }

    fn terminal_target(&self, session_id: Uuid) -> BoxFut<'_, Result<HandoffTerminal, String>> {
        Box::pin(async move {
            assert_eq!(session_id, SESSION);
            if self.target_missing {
                return Err("fixture has no terminal pane".into());
            }
            Ok(HandoffTerminal {
                backend: "native".into(),
                target: "fixture-pane".into(),
                live: !self.target_dead,
            })
        })
    }

    fn interrupt_observer_error(&self, session_id: Uuid, source: &str) -> Option<String> {
        assert_eq!(session_id, SESSION);
        assert_eq!(source, self.expected_source.unwrap_or("codex"));
        self.interrupt_error
            .then(|| "fixture cannot observe interrupts".into())
    }

    fn revive_expired(&self, session_id: Uuid) -> BoxFut<'_, Result<(), Value>> {
        Box::pin(async move {
            assert_eq!(session_id, SESSION);
            if self.refuse_revive {
                Err(
                    json!({"success": false, "error_code": "session_revival_conflict",
                    "error": "fixture cannot revive"}),
                )
            } else {
                Ok(())
            }
        })
    }

    fn staging_closed(&self, machine_id: Uuid) -> bool {
        assert_eq!(machine_id, MACHINE);
        self.closed
    }

    fn web_chat_target(&self, session_id: Uuid) -> Option<WebChatHandoff> {
        assert_eq!(session_id, SESSION);
        self.web_queued.map(|queued| WebChatHandoff {
            target: SESSION,
            queued,
        })
    }

    fn dispatch_web_chat<'a>(
        &'a self,
        target: Uuid,
        session_id: Uuid,
        attempt_id: &'a str,
        handoff_id: Uuid,
    ) -> BoxFut<'a, Result<Value, String>> {
        Box::pin(async move {
            self.web_dispatches.lock().expect("dispatch calls").push((
                target,
                session_id,
                attempt_id.to_owned(),
                handoff_id,
            ));
            if self.web_dispatch_failure {
                return Err("fixture dispatch failed".into());
            }
            if let Some(refusal) = &self.web_dispatch_refusal {
                return Ok(refusal.clone());
            }
            Ok(json!({"compacted": true, "queued": self.web_queued.expect("registry")}))
        })
    }
}

fn payload() -> Value {
    json!({"current_state": "Fixture progress", "next_steps": ["Continue"]})
}

async fn stage(pool: &Pool, caller: Option<Uuid>, body: Value, host: &Hosts) -> Value {
    match set_handoff(pool, caller, body, host).await {
        Ok(answer) => answer,
        Err(error) => json!({"domain_error": error.message()}),
    }
}

async fn snapshot(pool: &Pool) -> Result<Value> {
    let row = pool.get().await?.query_one(
        "SELECT jsonb_build_object('markdown', s.handoff_markdown, 'status', s.status,
             'variables', v.variables,
             'records', (SELECT count(*) FROM session_handoffs WHERE session_id = s.id),
             'receipts', (SELECT count(*) FROM session_handoff_deliveries WHERE continuation_session_id = s.id))
         FROM sessions s JOIN session_variables v ON v.session_id = s.id WHERE s.id = $1",
        &[&SESSION],
    ).await?;
    Ok(row.get(0))
}

async fn shape(pool: &Pool, session_type: &str, status: &str, source: &str) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "UPDATE sessions SET session_type = $2, status = $3, source = $4 WHERE id = $1",
            &[&SESSION, &session_type, &status, &source],
        )
        .await?;
    Ok(())
}

#[test]
fn stage_gates_match_python_in_order() -> Result<()> {
    with_session("active", async |pool| {
        let ordinary = Hosts::default();
        let mut invalid = payload();
        invalid["found_work"] =
            json!([{"finding": "Missing proof", "disposition": "unclear", "ref": "#1"}]);
        let original = snapshot(&pool).await?;
        let unknown = Uuid::from_u128(0x32000000000040008000000000000031);
        for (caller, expected) in [
            (
                None,
                json!({"success": false, "error_code": "session_context_required",
                "error": "set_handoff requires current MCP SessionContext"}),
            ),
            (
                Some(unknown),
                json!({"success": false, "error_code": "session_not_found",
                "error": format!("Session {unknown} not found: Session '{unknown}' not found")}),
            ),
            (
                Some(SESSION),
                json!({"success": false, "error_code": "invalid_handoff",
                "error": "found_work[0].disposition must be one of fixed, escalated, filed-task: a finding without a ladder disposition belongs in the ladder, not the handoff"}),
            ),
        ] {
            assert_eq!(
                stage(&pool, caller, invalid.clone(), &ordinary).await,
                expected
            );
            assert_eq!(snapshot(&pool).await?, original);
        }
        let unsettled = json!({"delivery_failed": true, "readiness_unconfirmed": true,
            "error_code": "compact_unconfirmed", "attempt_id": "previous"});
        pool.get().await?.execute(
            "UPDATE session_variables
             SET variables = variables || jsonb_build_object('context_compact_handoff_result', $2::jsonb)
             WHERE session_id = $1",
            &[&SESSION, &unsettled],
        ).await?;
        let before = snapshot(&pool).await?;
        assert_eq!(
            stage(&pool, Some(SESSION), invalid.clone(), &ordinary).await,
            json!({"success": false, "compacted": false, "handoff_staged": false,
                "delivery_unconfirmed": true, "attempt_id": "previous",
                "error_code": "compact_unconfirmed",
                "reason": "Call gobby-sessions:get_handoff to settle the unconfirmed compact first"})
        );
        assert_eq!(snapshot(&pool).await?, before);
        pool.get().await?.execute(
            "UPDATE session_variables SET variables = variables - 'context_compact_handoff_result'
             WHERE session_id = $1",
            &[&SESSION],
        ).await?;

        let no_target = Hosts {
            target_missing: true,
            ..Hosts::default()
        };
        let dead_target = Hosts {
            target_dead: true,
            ..Hosts::default()
        };
        let no_observer = Hosts {
            interrupt_error: true,
            ..Hosts::default()
        };
        let no_revive = Hosts {
            refuse_revive: true,
            interrupt_error: true,
            ..Hosts::default()
        };
        for (session_type, status, source, host, expected) in [
            (
                "web_chat",
                "active",
                "codex",
                &ordinary,
                json!({"compacted": false,
                "reason": "web_chat session registry is not available", "error_code": "web_chat_registry_unavailable"}),
            ),
            (
                "headless",
                "deleted",
                "codex",
                &no_target,
                json!({"compacted": false,
                "reason": "unsupported session_type: headless", "error_code": "unsupported_session_type"}),
            ),
            (
                "terminal",
                "deleted",
                "unknown",
                &no_target,
                json!({"compacted": false,
                "reason": format!("Session {SESSION} is deleted"), "error_code": "session_deleted"}),
            ),
            (
                "terminal",
                "active",
                "unknown",
                &no_target,
                json!({"compacted": false,
                "reason": "no compaction command known for cli='unknown'", "error_code": "no_compaction_command"}),
            ),
            (
                "terminal",
                "active",
                "codex",
                &no_target,
                json!({"compacted": false,
                "reason": "fixture has no terminal pane", "error_code": "terminal_target_unavailable"}),
            ),
            (
                "terminal",
                "expired",
                "codex",
                &dead_target,
                json!({"compacted": false,
                "reason": "native target fixture-pane is not live", "error_code": "terminal_target_not_live"}),
            ),
            (
                "terminal",
                "expired",
                "codex",
                &no_revive,
                json!({"compacted": false, "success": false,
                "reason": "session_revival_conflict: fixture cannot revive", "error_code": "session_revival_conflict",
                "error": "fixture cannot revive"}),
            ),
            (
                "terminal",
                "active",
                "codex",
                &no_observer,
                json!({"compacted": false,
                "continuation_pending": false, "reason": "fixture cannot observe interrupts",
                "error_code": "interrupt_observation_unavailable"}),
            ),
        ] {
            shape(&pool, session_type, status, source).await?;
            let before = snapshot(&pool).await?;
            assert_eq!(
                stage(&pool, Some(SESSION), payload(), host).await,
                expected,
                "{session_type}/{source}/{status}"
            );
            assert_eq!(snapshot(&pool).await?, before);
        }
        pool.get().await?.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, prompt)
             VALUES ($1, $2, $3, $3, 'droid', 'Fixture run')",
            &[&RUN, &MACHINE, &SESSION],
        ).await?;
        let before = snapshot(&pool).await?;
        assert_eq!(
            stage(&pool, Some(SESSION), payload(), &no_target).await,
            json!({"compacted": false, "error_code": "headless_agent_run",
                "reason": "This droid agent run is headless: the CLI reads nothing from its terminal, so no compaction command can be delivered",
                "retry_guidance": "Do not call set_handoff again in this run. Continue the task with the remaining context, keep tool results small, and finish with end_agent_run."})
        );
        assert_eq!(snapshot(&pool).await?, before);
        Ok(())
    })
}

#[test]
fn agy_compact_requires_native_interactive_support() -> Result<()> {
    with_session("active", async |pool| {
        let hosted = Hosts {
            expected_source: Some("agy"),
            agy_compact: true,
            ..Hosts::default()
        };
        let unqualified = Hosts {
            expected_source: Some("agy"),
            ..Hosts::default()
        };
        let without_terminal = Hosts {
            expected_source: Some("agy"),
            agy_compact: true,
            target_missing: true,
            ..Hosts::default()
        };
        let without_observer = Hosts {
            expected_source: Some("agy"),
            agy_compact: true,
            interrupt_error: true,
            ..Hosts::default()
        };

        for (session_type, host) in [
            ("terminal", &unqualified),
            ("terminal", &without_terminal),
            ("terminal", &without_observer),
            ("headless", &hosted),
        ] {
            shape(&pool, session_type, "active", "agy").await?;
            let before = snapshot(&pool).await?;
            let result = stage(&pool, Some(SESSION), payload(), host).await;
            assert_eq!(result["compacted"], false, "{session_type}: {result}");
            assert_eq!(snapshot(&pool).await?, before);
        }

        shape(&pool, "terminal", "active", "agy").await?;
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                         provider, prompt, resume_metadata_json)
                 VALUES ($1, $2, $3, $3, 'agy', 'Fixture run', $4)",
                &[
                    &RUN,
                    &MACHINE,
                    &SESSION,
                    &json!({"provider_cli_mode": "agent"}),
                ],
            )
            .await?;
        drop(client);
        let before = snapshot(&pool).await?;
        assert_eq!(
            stage(&pool, Some(SESSION), payload(), &hosted).await,
            json!({
                "compacted": false,
                "error_code": "headless_agent_run",
                "reason": "This agy agent run is headless: the CLI reads nothing from its terminal, so no compaction command can be delivered",
                "retry_guidance": "Do not call set_handoff again in this run. Continue the task with the remaining context, keep tool results small, and finish with end_agent_run."
            }),
        );
        assert_eq!(snapshot(&pool).await?, before);

        pool.get()
            .await?
            .execute(
                "UPDATE agent_runs SET resume_metadata_json = $2 WHERE id = $1",
                &[&RUN, &json!({"provider_cli_mode": "terminal"})],
            )
            .await?;
        let staged = stage(&pool, Some(SESSION), payload(), &hosted).await;
        assert_eq!(staged["command"], "/compact", "{staged}");
        assert_eq!(staged["delivery_pending"], true);
        assert_eq!(staged["cli"], "agy");
        let retry = stage(&pool, Some(SESSION), payload(), &hosted).await;
        assert_eq!(retry["reused_attempt"], true);
        assert_eq!(retry["attempt_id"], staged["attempt_id"]);
        Ok(())
    })
}

#[test]
fn staging_refuses_during_both_stop_guards() -> Result<()> {
    with_session("active", async |pool| {
        let before = snapshot(&pool).await?;
        let refusal = json!({"compacted": false, "error_code": "staging_failed",
            "reason": "failed to stage handoff: Daemon shutdown is in progress; retry set_handoff after restart. Nothing was staged."});
        let mut client = pool.get().await?;
        let stop = client.transaction().await?;
        stop.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&format!("gobby:handoff-shutdown:{MACHINE}")],
        )
        .await?;
        assert_eq!(
            stage(&pool, Some(SESSION), payload(), &Hosts::default()).await,
            refusal
        );
        assert_eq!(snapshot(&pool).await?, before);
        stop.rollback().await?;
        drop(client);

        let closed = Hosts {
            closed: true,
            ..Hosts::default()
        };
        assert_eq!(
            stage(&pool, Some(SESSION), payload(), &closed).await,
            refusal
        );
        assert_eq!(snapshot(&pool).await?, before);
        let staged = stage(&pool, Some(SESSION), payload(), &Hosts::default()).await;
        let attempt = staged["attempt_id"].as_str().expect("attempt ID");
        assert_eq!(Uuid::parse_str(attempt)?.simple().to_string(), attempt);
        assert_eq!(
            staged,
            json!({"success": true, "handoff_staged": true, "delivery_pending": true,
                "attempt_id": attempt, "session_id": SESSION, "clear_session": false,
                "command": "/compact", "cli": "codex", "via": "native"})
        );
        let after = snapshot(&pool).await?;
        assert_eq!(after["records"], 1);
        assert_eq!(after["receipts"], 0);
        assert_eq!(after["variables"][PENDING]["attempt_id"], attempt);
        assert_eq!(after["variables"]["_handoff_turn_end_pending"], true);

        shape(&pool, "terminal", "expired", "codex").await?;
        let before_reuse = snapshot(&pool).await?;
        let no_revive = Hosts {
            refuse_revive: true,
            interrupt_error: true,
            ..Hosts::default()
        };
        let repeated = stage(
            &pool,
            Some(SESSION),
            json!({
                "current_state": "This payload must not replace the in-flight one",
                "next_steps": ["Stop"]
            }),
            &no_revive,
        )
        .await;
        let mut expected = staged;
        expected["reused_attempt"] = json!(true);
        assert_eq!(repeated, expected);
        assert_eq!(snapshot(&pool).await?, before_reuse);

        for (host, code, reason) in [
            (
                Hosts {
                    target_missing: true,
                    ..Hosts::default()
                },
                "terminal_target_unavailable",
                "fixture has no terminal pane",
            ),
            (
                Hosts {
                    target_dead: true,
                    ..Hosts::default()
                },
                "terminal_target_not_live",
                "native target fixture-pane is not live",
            ),
        ] {
            assert_eq!(
                stage(&pool, Some(SESSION), payload(), &host).await,
                json!({"compacted": false, "error_code": code, "reason": reason})
            );
            assert_eq!(snapshot(&pool).await?, before_reuse);
        }
        Ok(())
    })
}

#[test]
fn web_chat_owner_binding_is_cut_scoped() -> Result<()> {
    with_session("active", async |pool| {
        shape(&pool, "web_chat", "active", "codex").await?;
        let before = snapshot(&pool).await?;
        let broken = Hosts {
            web_queued: Some(false),
            web_dispatch_failure: true,
            ..Hosts::default()
        };
        assert_eq!(
            stage(&pool, Some(SESSION), payload(), &broken).await,
            json!({"compacted": false, "error_code": "dispatch_failed", "reason": "fixture dispatch failed"})
        );
        let dispatches = broken.web_dispatches.into_inner().expect("dispatch calls");
        let [(_, _, failed_attempt, failed_record)] = dispatches.as_slice() else {
            anyhow::bail!("expected one failed dispatch: {dispatches:?}");
        };
        let mut expected = before;
        expected["records"] = json!(1);
        expected["variables"]["failed_handoff_attempt"] = json!({
            "attempt_id": failed_attempt, "handoff_record_id": failed_record,
            "delivery_state": "failed_not_deliverable", "found_work": []
        });
        assert_eq!(snapshot(&pool).await?, expected);

        let refusal = json!({"compacted": false, "reason": "fixture compact refused"});
        let refused = Hosts {
            web_queued: Some(false),
            web_dispatch_refusal: Some(refusal.clone()),
            ..Hosts::default()
        };
        assert_eq!(
            stage(&pool, Some(SESSION), payload(), &refused).await,
            refusal
        );
        let dispatches = refused.web_dispatches.into_inner().expect("dispatch calls");
        let [(_, _, failed_attempt, failed_record)] = dispatches.as_slice() else {
            anyhow::bail!("expected one refused dispatch: {dispatches:?}");
        };
        expected["records"] = json!(2);
        expected["variables"]["failed_handoff_attempt"] = json!({
            "attempt_id": failed_attempt, "handoff_record_id": failed_record,
            "delivery_state": "failed_not_deliverable", "found_work": []
        });
        assert_eq!(snapshot(&pool).await?, expected);

        for queued in [false, true] {
            let host = Hosts {
                web_queued: Some(queued),
                ..Hosts::default()
            };
            let answer = stage(&pool, Some(SESSION), payload(), &host).await;
            let after = snapshot(&pool).await?;
            let recorded = host.web_dispatches.into_inner().expect("dispatch calls");
            let [(target, session, attempt, handoff)] = recorded.as_slice() else {
                anyhow::bail!("expected one dispatch: {recorded:?}");
            };
            assert_eq!((*target, *session), (SESSION, SESSION));
            assert_eq!(answer["attempt_id"], attempt.as_str());
            assert_eq!(answer["compacted"], true);
            assert_eq!(answer["queued"], queued);
            assert_eq!(answer["handoff_staged"], true);
            assert_eq!(
                after["variables"][PENDING]["handoff_record_id"],
                handoff.to_string()
            );
            assert_eq!(
                after["variables"]["_handoff_turn_end_pending"].as_bool(),
                queued.then_some(true)
            );
            assert_eq!(after["receipts"], 1);
        }
        Ok(())
    })
}

#[test]
fn failed_web_chat_receipt_omits_postgres_detail() -> Result<()> {
    const MARKER: &str = "synthetic-private-handoff-row-value";
    with_fixture("active", async |pool, url| {
        shape(&pool, "web_chat", "active", "codex").await?;
        let url = url.to_owned();
        tokio::task::spawn_blocking(move || -> Result<()> {
            connect_readwrite_without_grant(&url)?.batch_execute(&format!(
                "CREATE FUNCTION refuse_fixture_receipt() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN
                     RAISE EXCEPTION 'fixture receipt write failed' USING DETAIL = '{MARKER}';
                 END;
                 $$;
                 CREATE TRIGGER refuse_fixture_receipt BEFORE INSERT ON session_handoff_deliveries
                 FOR EACH ROW EXECUTE FUNCTION refuse_fixture_receipt();"
            ))?;
            Ok(())
        })
        .await??;

        let log = tempfile::NamedTempFile::new()?;
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(Mutex::new(log.reopen()?))
            .finish();
        let host = Hosts {
            web_queued: Some(false),
            ..Hosts::default()
        };
        let answer = stage(&pool, Some(SESSION), payload(), &host)
            .with_subscriber(subscriber)
            .await;
        assert_eq!(answer["compacted"], true);
        assert_eq!(answer["handoff_staged"], true);
        assert_eq!(answer["handoff_delivered"], false);
        assert_eq!(snapshot(&pool).await?["receipts"], 0);
        let log = std::fs::read_to_string(log.path())?;
        assert!(log.contains("compact delivery was not recorded"));
        assert!(
            !log.contains(MARKER),
            "handoff warning included PostgreSQL DETAIL"
        );
        Ok(())
    })
}

#[test]
fn python_post_tool_claims_native_staged_result_once() -> Result<()> {
    with_fixture("active", async |pool, database_url| {
        let staged = stage(&pool, Some(SESSION), payload(), &Hosts::default()).await;
        let attempt = staged["attempt_id"].as_str().expect("terminal attempt ID");
        assert_eq!(Uuid::parse_str(attempt)?.simple().to_string(), attempt);
        assert_eq!(
            staged,
            json!({"success": true, "handoff_staged": true, "delivery_pending": true,
                "attempt_id": attempt, "session_id": SESSION, "clear_session": false,
                "command": "/compact", "cli": "codex", "via": "native"})
        );
        let before = snapshot(&pool).await?;
        assert_eq!(before["records"], 1);
        assert_eq!(before["receipts"], 0);
        assert!(before["variables"][PENDING]["dispatch_started_at"].is_null());

        let claimed = handoff_python::run(
            database_url,
            r#"
import json
import os
import sys
from datetime import UTC, datetime
from unittest.mock import patch

from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.hooks.terminal_handoff_delivery import schedule_terminal_handoff_delivery
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.sessions import SessionManager
from gobby.workflows.state_manager import SessionVariableManager

staged = json.loads(sys.argv[1])
session = os.environ["SES2_FIXTURE_SESSION"]
staged.pop("success")
db = PostgresHubDatabase(os.environ["DATABASE_URL"])
try:
    db.open()
    SessionVariableManager(db).set_variable(session, "context_compact_handoff_result", staged)
    event = HookEvent(
        HookEventType.AFTER_TOOL, "fixture-session", SessionSource.CODEX, datetime.now(UTC),
        {"mcp_server": "gobby-sessions", "mcp_tool": "set_handoff", "tool_outcome": {"status": "succeeded"},
         "tool_output": {"success": True, "result": staged}},
        metadata={"_platform_session_id": session},
    )
    sessions = SessionManager(db)
    runs = LocalAgentRunManager(db)
    with patch("gobby.hooks.terminal_handoff_delivery._schedule_claimed_delivery", return_value=True) as schedule:
        first = schedule_terminal_handoff_delivery(event, session_manager=sessions, agent_run_manager=runs, event_loop=None)
        second = schedule_terminal_handoff_delivery(event, session_manager=sessions, agent_run_manager=runs, event_loop=None)
        claim = schedule.call_args.args[0]
        print(json.dumps([first, second, schedule.call_count, claim.session_id,
                          claim.attempt_id, claim.handoff_record_id, claim.clear_session]))
finally:
    db.close()
"#,
            &staged,
        )?;
        assert_eq!(
            claimed,
            json!([
                true,
                false,
                1,
                SESSION,
                attempt,
                before["variables"][PENDING]["handoff_record_id"],
                false
            ])
        );
        let after = snapshot(&pool).await?;
        assert!(after["variables"][PENDING]["dispatch_started_at"].is_string());
        assert!(after["variables"][PENDING]["dispatch_owner"].is_string());
        assert_eq!(after["receipts"], 0);
        Ok(())
    })
}

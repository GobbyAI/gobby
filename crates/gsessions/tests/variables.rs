use anyhow::{Result, ensure};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::merge_variables_in;
use gobby_sessions::ports::DefinitionCapabilities;
use gobby_sessions::variables::{
    VariableScope, VariableWrite, record_memory_review, set_srt_run_socket_root, set_variable,
};
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "support/active_step_read.rs"]
mod active_step_read;
mod support;
use support::{MACHINE, MARKER, PROJECT, SESSION, with_session};

const ROOT: &str = "_agent_srt_socket_root";
const RECORDS: &str = "_memory_task_review_records";
const PENDING: &str = "_memory_pending_task_reviews";
const DELIVERED: &str = "_memory_review_stop_delivered";

struct OwnStepPhase;

struct SessionVariableWriter;

impl DefinitionCapabilities for SessionVariableWriter {
    fn holds<'a>(
        &'a self,
        session_id: Uuid,
        capability: &'a str,
    ) -> BoxFut<'a, Result<bool, DomainError>> {
        Box::pin(
            async move { Ok(session_id == SESSION && capability == "write_session_variables") },
        )
    }
}

#[test]
fn operator_and_variable_writer_cannot_set_or_reset_chat_clear_marker() -> Result<()> {
    const KEY: &str = "_web_chat_cleared";
    with_session("active", async |pool| {
        let write = async |definitions: &dyn DefinitionCapabilities, name: &str, value: Value| {
            set_variable(
                &pool,
                definitions,
                Some(SESSION),
                VariableWrite {
                    name,
                    value,
                    target: SESSION,
                    scope: VariableScope::Session,
                },
            )
            .await
        };
        let callers: [(&str, &dyn DefinitionCapabilities); 2] = [
            ("default", &OwnStepPhase),
            ("fixture-session-variable-writer", &SessionVariableWriter),
        ];
        for (role, definitions) in callers {
            pool.get()
                .await?
                .execute(
                    "UPDATE session_variables
                     SET variables = variables || jsonb_build_object('_agent_type', $2::text)
                     WHERE session_id = $1",
                    &[&SESSION, &role],
                )
                .await?;
            assert_eq!(
                write(definitions, "fixture_writable", json!(true)).await?["success"],
                true
            );
            let before = variables(&pool, SESSION).await?;
            for value in [json!(true), Value::Null] {
                let result = write(definitions, KEY, value).await?;
                assert_eq!(result["success"], false, "{role}");
                assert!(
                    result["error"]
                        .as_str()
                        .unwrap()
                        .contains("reserved variable")
                );
                assert_eq!(variables(&pool, SESSION).await?, before);
            }
        }
        Ok(())
    })
}

#[test]
fn the_codex_wake_record_is_reserved() -> Result<()> {
    const KEY: &str = "_codex_thread_wake";
    with_session("active", async |pool| {
        let record = json!({"message_id": "fixture-message", "thread_id": "fixture-thread"});
        let updates = [(KEY.to_owned(), record.clone())].into_iter().collect();
        pool.transaction(None, async |txn| {
            merge_variables_in(txn, SESSION, &updates).await
        })
        .await?;
        assert_eq!(variables(&pool, SESSION).await?[KEY], record);

        for value in [json!({"message_id": "replacement"}), Value::Null] {
            let result = set_variable(
                &pool,
                &OwnStepPhase,
                Some(SESSION),
                VariableWrite {
                    name: KEY,
                    value,
                    target: SESSION,
                    scope: VariableScope::Session,
                },
            )
            .await?;
            assert_eq!(result["success"], false);
            assert!(
                result["error"]
                    .as_str()
                    .unwrap()
                    .contains("reserved variable")
            );
            assert_eq!(variables(&pool, SESSION).await?[KEY], record);
        }
        Ok(())
    })
}

impl DefinitionCapabilities for OwnStepPhase {
    fn holds<'a>(
        &'a self,
        session_id: Uuid,
        capability: &'a str,
    ) -> BoxFut<'a, Result<bool, DomainError>> {
        Box::pin(async move { Ok(session_id == SESSION && capability == "write_own_step_phase") })
    }
}

#[test]
fn variable_gate_checks_caller_row_and_owns_the_step_target() -> Result<()> {
    const TARGET: Uuid = Uuid::from_u128(0x32000000000040008000000000000021);
    const MISSING: Uuid = Uuid::from_u128(0x32000000000040008000000000000022);
    const PREFIX: &str = "Rule enforced by Gobby: [native-variable-authority]\n";
    with_session("active", async |pool| {
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             VALUES ('{TARGET}', 'step-target', '{MACHINE}', 'codex', '{PROJECT}', 10);
             UPDATE session_variables SET variables = variables ||
                '{{\"_agent_type\":\"fixture-phase-seat\"}}' WHERE session_id = '{SESSION}';
             INSERT INTO agent_step_instances (id, session_id, agent_name, current_step,
                                               variables, snapshot_json)
             VALUES (gen_random_uuid(), '{SESSION}', 'fixture-phase-seat', 'wait',
                     '{{\"phase\":\"wait\"}}', '{{\"steps\":[{{\"name\":\"wait\"}}]}}'),
                    (gen_random_uuid(), '{TARGET}', 'fixture-phase-seat', 'wait',
                     '{{\"phase\":\"wait\"}}', '{{\"steps\":[{{\"name\":\"wait\"}}]}}');"
            ))
            .await?;
        let snapshot = "SELECT (SELECT jsonb_agg(to_jsonb(v) ORDER BY session_id)
                                 FROM session_variables v),
                                (SELECT jsonb_agg(to_jsonb(s) ORDER BY session_id)
                                 FROM agent_step_instances s)";
        let rows = client.query_one(snapshot, &[]).await?;
        let original = (rows.get::<_, Value>(0), rows.get::<_, Value>(1));
        let missing = format!("{PREFIX}Native set_variable requires a resolved calling session.");
        let mut mismatches = Vec::new();
        for (caller, expected) in [
            (None, missing.clone()),
            (Some(MISSING), missing),
            (
                Some(SESSION),
                format!(
                    "{PREFIX}The calling definition for session {SESSION} may write only its own step variable 'phase', at scope 'step'."
                ),
            ),
        ] {
            let result = set_variable(
                &pool,
                &OwnStepPhase,
                caller,
                VariableWrite {
                    name: "phase",
                    value: json!("next"),
                    target: TARGET,
                    scope: VariableScope::Step,
                },
            )
            .await;
            let expected = json!({"success": false, "error": expected});
            if result.as_ref().ok() != Some(&expected) {
                mismatches.push(format!(
                    "caller {caller:?}: observed {result:?}, expected {expected}"
                ));
            }
            let rows = client.query_one(snapshot, &[]).await?;
            assert_eq!((rows.get(0), rows.get(1)), original);
        }
        ensure!(mismatches.is_empty(), "{}", mismatches.join("\n"));
        Ok(())
    })
}

async fn variables(pool: &Pool, session_id: Uuid) -> Result<Value> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&session_id],
        )
        .await?
        .get(0))
}

#[test]
fn reserved_writers_are_narrow() -> Result<()> {
    with_session("active", async |pool| {
        let original = variables(&pool, SESSION).await?;
        let client = pool.get().await?;
        let row_before: String = client
            .query_one(
                "SELECT to_jsonb(v)::text FROM session_variables v WHERE session_id = $1",
                &[&SESSION],
            )
            .await?
            .get(0);
        set_srt_run_socket_root(&pool, SESSION, None).await?;
        let row_after: String = client
            .query_one(
                "SELECT to_jsonb(v)::text FROM session_variables v WHERE session_id = $1",
                &[&SESSION],
            )
            .await?
            .get(0);
        assert_eq!(row_after, row_before, "an absent key needs no write");
        drop(client);

        for withdrawal in [None, Some("")] {
            let root = "/synthetic/srt-run";
            set_srt_run_socket_root(&pool, SESSION, Some(root)).await?;
            let mut expected = original.clone();
            expected[ROOT] = json!(root);
            assert_eq!(variables(&pool, SESSION).await?, expected);
            set_srt_run_socket_root(&pool, SESSION, withdrawal).await?;
            assert_eq!(variables(&pool, SESSION).await?, original);
        }
        let client = pool.get().await?;
        client
            .execute(
                "DELETE FROM session_variables WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        set_srt_run_socket_root(&pool, SESSION, None).await?;
        assert!(
            client
                .query_opt(
                    "SELECT 1 FROM session_variables WHERE session_id = $1",
                    &[&SESSION]
                )
                .await?
                .is_none()
        );
        Ok(())
    })
}

#[test]
fn set_variable_cannot_change_what_tool_checks_trust() -> Result<()> {
    with_session("active", async |pool| {
        let write = async |name: &str, value: Value, scope: VariableScope| {
            set_variable(
                &pool,
                &OwnStepPhase,
                Some(SESSION),
                VariableWrite {
                    name,
                    value,
                    target: SESSION,
                    scope,
                },
            )
            .await
        };
        // The caller may write variables, so a refusal below comes from the name.
        let sample = write("sample", json!(1), VariableScope::Session).await?;
        assert_eq!(sample["success"], json!(true));
        let original = variables(&pool, SESSION).await?;

        let mut mismatches = Vec::new();
        for (name, value) in [
            ("_agent_blocked_tools", json!([])),
            ("_agent_blocked_mcp_tools", json!([])),
            ("is_subagent", json!(false)),
            ("subagent_count", json!(0)),
            ("is_spawned_agent", json!(false)),
            ("_enforcement_denial_counts", json!({})),
            ("enforce_pending_step_transition_notice", json!("fixture")),
            ("_current_user_prompt", json!("fixture prompt")),
            ("_found_work_deferred_tasks", json!(["#1"])),
            ("_found_work_gate_armed_at", json!("fixture time")),
        ] {
            let expected = json!({"success": false, "error": format!(
                "Rule enforced by Gobby: [native-variable-authority]\n\
                 Native set_variable may not change the reserved variable '{name}'. \
                 set_variable remains available for other permitted variables."
            )});
            for scope in [VariableScope::Session, VariableScope::Step] {
                let result = write(name, value.clone(), scope).await?;
                if result != expected {
                    mismatches.push(format!(
                        "{name} at {scope:?}: observed {result}, expected {expected}"
                    ));
                }
            }
        }
        ensure!(mismatches.is_empty(), "{}", mismatches.join("\n"));
        assert_eq!(variables(&pool, SESSION).await?, original);
        Ok(())
    })
}

/// `src/gobby/workflows/step_instances.py:287-315`: the write validates the snapshot of the row it
/// changed, enabled or not, and a refused one rolls it back.
#[test]
fn step_write_under_a_refused_snapshot_stores_nothing() -> Result<()> {
    with_session("active", async |pool| {
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                r#"UPDATE session_variables SET variables = variables ||
                       '{{"_agent_type":"fixture-phase-seat"}}' WHERE session_id = '{SESSION}';
                   INSERT INTO agent_step_instances (id, session_id, agent_name, current_step,
                                                     snapshot_json)
                   VALUES (gen_random_uuid(), '{SESSION}', 'fixture-phase-seat', 'wait', '{{}}');"#
            ))
            .await?;
        let valid = json!({"steps": [{"name": "wait"}]});
        let text = json!(valid.to_string());
        let refused = json!({"steps": [{"name": "wait", "allowed_tools": 7}]});
        let rows = [
            ("valid", true, &valid, true),
            ("valid as text", true, &text, true),
            ("disabled, valid", false, &valid, true),
            ("refused", true, &refused, false),
            ("disabled, refused", false, &refused, false),
        ];
        let stored = "SELECT to_jsonb(i) FROM agent_step_instances i";
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for (name, enabled, snapshot, accepted) in rows {
            client
                .execute(
                    r#"UPDATE agent_step_instances
                       SET enabled = $1, snapshot_json = $2, variables = '{"phase":"wait"}'"#,
                    &[&enabled, snapshot],
                )
                .await?;
            let before: Value = client.query_one(stored, &[]).await?.get(0);
            let answer = set_variable(
                &pool,
                &OwnStepPhase,
                Some(SESSION),
                VariableWrite {
                    name: "phase",
                    value: json!("next"),
                    target: SESSION,
                    scope: VariableScope::Step,
                },
            )
            .await
            .map_err(|error| error.class());
            let after: Value = client.query_one(stored, &[]).await?.get(0);
            answers.push((name, answer, after["variables"].clone(), after == before));
            expected.push(if accepted {
                let written = json!({"success": true, "value": "next", "scope": "step"});
                (name, Ok(written), json!({"phase": "next"}), false)
            } else {
                let error = Err(DomainErrorClass::Internal);
                (name, error, json!({"phase": "wait"}), true)
            });
        }
        assert_eq!(answers, expected);
        Ok(())
    })
}

#[test]
fn memory_review_replaces_and_preserves_pending_history() -> Result<()> {
    const QUEUED: Uuid = Uuid::from_u128(0x32000000000040008000000000000021);
    const STALE: Uuid = Uuid::from_u128(0x32000000000040008000000000000022);
    const ALSO_QUEUED: Uuid = Uuid::from_u128(0x32000000000040008000000000000023);
    const CLOSURE: &str = "fixture-task:2026-01-01T00:00:00+00:00";
    const PREVIOUS: &str = "previous-task:2026-01-01T00:00:00+00:00";
    with_session("active", async |pool| {
        let original = variables(&pool, SESSION).await?;
        let record = json!({"closure_id": CLOSURE, "summary": "current review"});
        let prior_required = json!({"closure_id": PREVIOUS, "summary": "earlier required review"});
        let pending = json!([{"closure_id": CLOSURE}, {"closure_id": PREVIOUS}]);
        let history: Vec<_> = (0..52)
            .map(|id| json!({"closure_id": format!("history-{id}")}))
            .collect();
        let mut stored = history.clone();
        stored.insert(0, prior_required.clone());
        stored.push(json!({"closure_id": CLOSURE, "summary": "superseded review"}));
        stored.push(json!(false));
        let mut actor = original.clone();
        actor[PENDING] = pending.clone();
        actor[RECORDS] = json!(stored);
        actor[DELIVERED] = json!(false);
        let candidate = json!({
            (PENDING): [{"closure_id": CLOSURE}],
            (RECORDS): [{"closure_id": CLOSURE, "summary": "pre-scan record"}],
            (DELIVERED): false,
            "keep": "recipient state",
        });
        let mut holder = pool.get().await?;
        holder
            .batch_execute(&format!(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             VALUES ('{QUEUED}', 'queued-review', '{MACHINE}', 'codex', '{PROJECT}', 10),
                    ('{STALE}', 'stale-review', '{MACHINE}', 'codex', '{PROJECT}', 11),
                    ('{ALSO_QUEUED}', 'second-queued-review', '{MACHINE}', 'codex', '{PROJECT}', 12);"
            ))
            .await?;
        holder
            .execute(
                "UPDATE session_variables SET variables = $1 WHERE session_id = $2",
                &[&actor, &SESSION],
            )
            .await?;
        for id in [QUEUED, STALE, ALSO_QUEUED] {
            holder
                .execute(
                    "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                    &[&id, &candidate],
                )
                .await?;
        }

        let lock_key = format!("session_variable:{STALE}");
        let txn = holder.transaction().await?;
        txn.execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&lock_key])
            .await?;
        let native = record_memory_review(&pool, SESSION, record.clone());
        tokio::pin!(native);
        let recipient_waiting = async {
            loop {
                let waiting: bool = txn
                    .query_one(
                        "SELECT EXISTS (
                        SELECT 1 FROM pg_locks held JOIN pg_locks waiting
                           ON (held.database, held.classid, held.objid, held.objsubid) =
                              (waiting.database, waiting.classid, waiting.objid, waiting.objsubid)
                        WHERE held.pid = pg_backend_pid() AND held.locktype = 'advisory'
                          AND held.granted AND waiting.locktype = 'advisory' AND NOT waiting.granted
                    )",
                        &[],
                    )
                    .await?
                    .get(0);
                if waiting {
                    return Ok::<(), anyhow::Error>(());
                }
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            result = &mut native => {
                let result = result?;
                anyhow::bail!("memory review completed before the recipient lock was released: {result}");
            }
            actual = recipient_waiting => actual?,
        }
        let mut expected_records = history[2..].to_vec();
        expected_records.extend([prior_required, record.clone()]);
        let committed: Value = txn
            .query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1",
                &[&SESSION],
            )
            .await?
            .get(0);
        assert_eq!(committed[RECORDS], json!(expected_records));
        assert_eq!(committed[DELIVERED], true);
        assert_eq!(committed[MARKER], original[MARKER]);
        let mut withdrawn = candidate.clone();
        withdrawn[PENDING] = json!([]);
        txn.execute(
            "UPDATE session_variables SET variables = $1 WHERE session_id = $2",
            &[&withdrawn, &STALE],
        )
        .await?;
        txn.commit().await?;
        let response = native.await?;
        drop(holder);
        assert_eq!(
            response,
            json!({(PENDING): pending, (RECORDS): expected_records})
        );
        assert_eq!(variables(&pool, STALE).await?, withdrawn);
        let mut acknowledged = candidate;
        acknowledged[RECORDS] = json!([record]);
        acknowledged[DELIVERED] = json!(true);
        assert_eq!(variables(&pool, QUEUED).await?, acknowledged);
        assert_eq!(variables(&pool, ALSO_QUEUED).await?, acknowledged);
        ensure!(
            variables(&pool, SESSION).await? == committed,
            "recipient updates changed the caller"
        );
        let direct = json!({"closure_id": "unqueued-closure", "summary": "direct review"});
        let response = record_memory_review(&pool, SESSION, direct.clone()).await?;
        expected_records.remove(0);
        expected_records.insert(49, direct);
        assert_eq!(
            response,
            json!({(PENDING): pending, (RECORDS): expected_records})
        );
        assert_eq!(variables(&pool, QUEUED).await?, acknowledged);
        assert_eq!(variables(&pool, ALSO_QUEUED).await?, acknowledged);
        assert_eq!(variables(&pool, STALE).await?, withdrawn);
        Ok(())
    })
}

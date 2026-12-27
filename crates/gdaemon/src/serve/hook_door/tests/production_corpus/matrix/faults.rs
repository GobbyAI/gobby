use super::*;
use crate::hook_handlers::test_support::with_hook_database_on;
use gobby_agents::attention::AttentionStore;
use gobby_core::postgres_pool::PoolSettings;
use std::sync::Mutex;
use std::time::{Duration, Instant};

fn recorded_case(id: &str) -> Result<Value> {
    corpus()?
        .into_iter()
        .find(|row| row["id"] == id)
        .with_context(|| format!("recorded case {id}"))
}

async fn active_session_id(pool: &Pool, replay: &RouteReplay, row: &Value) -> Result<Uuid> {
    let payload = &row["payload"];
    let external = payload["session_id"]
        .as_str()
        .or_else(|| payload["sessionId"].as_str())
        .context("external ID")?;
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT id FROM sessions
             WHERE machine_id = $1 AND project_id = $2 AND external_id = $3 AND status = 'active'",
            &[&replay.hub, &PROJECT, &external],
        )
        .await?
        .try_get(0)?)
}

#[test]
fn production_hook_corpus_missing_project_marker_degrades_startup() {
    let result = with_hook_database(async |pool| {
        let row = recorded_case("failing-resolve-project-id")?;
        let (epoch, _) = webhook_epoch(None).await?;
        let mut replay = RouteReplay::for_case(Arc::clone(&pool), &row, epoch).await?;
        let hub = replay.hub;
        let marker = replay.checkout.join(".gobby/project.json");
        let bytes = fs::read(&marker)?;
        fs::remove_file(&marker)?;

        let (status, body) = replay.deliver(&row, hub).await?;
        let context = body["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default();
        ensure!(
            status == StatusCode::OK
                && body["continue"] == true
                && context
                    .starts_with("Gobby hook error (non-fatal): No .gobby/project.json found "),
            "missing project marker did not produce the Claude startup fallback"
        );
        let startup_marks: bool = pool
            .get()
            .await?
            .query_one("SELECT EXISTS (SELECT 1 FROM session_startup_marks)", &[])
            .await?
            .try_get(0)?;
        ensure!(
            session_evidence(&pool, hub).await?.is_empty()
                && replay.observation.take().is_empty()
                && !startup_marks,
            "unresolved project left session startup effects"
        );

        fs::write(marker, bytes)?;
        let (status, body) = replay.deliver(&row, hub).await?;
        let captured = replay.observation.take();
        shutdown(Some(replay.served)).await;
        ensure!(
            status == StatusCode::OK
                && body["continue"] == true
                && !body["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .is_some_and(|text| text.contains("Gobby hook error (non-fatal)")),
            "restoring the project marker did not recover startup"
        );
        let [(event, _)] = captured.as_slice() else {
            anyhow::bail!("recovered startup should broadcast once");
        };
        ensure!(
            event.event_type.as_str() == "session_start"
                && event.project_id.as_deref() == Some(PROJECT.to_string().as_str()),
            "recovered startup did not resolve the registered project"
        );
        Ok(())
    });
    assert!(result.is_ok(), "{result:?}");
}

fn pre_compact_with_attention_store(outage: bool) -> Result<Value> {
    let test = async |pool: Arc<Pool>| {
        let dir = tempfile::tempdir()?;
        let attention_pool = if outage {
            let socket = dir.path().join("absent-db-socket");
            Arc::new(Pool::build(
                &format!(
                    "host='{}' user=synthetic dbname=synthetic sslmode=disable",
                    socket.display()
                ),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-corpus-attention".into(),
                    acquire_timeout: Duration::from_millis(250),
                },
            )?)
        } else {
            Arc::clone(&pool)
        };
        let attention = Arc::new(AttentionStore::new(
            attention_pool,
            || (chrono::Utc::now(), Instant::now()),
            |_| Box::pin(async {}),
        ));
        let row = recorded_case("failing-attention-metadata-store")?;
        let (epoch, _) = webhook_epoch(None).await?;
        let mut replay = RouteReplay::for_case_with_attention(
            Arc::clone(&pool),
            &row,
            epoch,
            Some(Arc::clone(&attention)),
        )
        .await?;
        deliver_setups(&mut replay, &row).await?;
        let hub = replay.hub;
        let session = active_session_id(&pool, &replay, &row).await?;
        let entry = format!("session:{session}");
        ensure!(
            attention.get_metadata(&entry).await.is_none(),
            "setup set attention"
        );
        let mut pending = replay
            .observation
            .observe_before_broadcast(Arc::clone(&pool), BroadcastProbe::AwaitingHandoff(session));
        let log = dir.path().join("pre-compact.log");
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(Mutex::new(fs::File::create_new(&log)?))
            .finish();
        let (status, mut body) = {
            let _trace = tracing::subscriber::set_default(subscriber);
            replay.deliver(&row, hub).await?
        };
        let traces = fs::read_to_string(log)?;
        let captured = replay.observation.take();
        let metadata = attention.get_metadata(&entry).await;
        shutdown(Some(replay.served)).await;
        ensure!(
            traces.contains("PreCompact could not publish its attention") == outage,
            "served delivery did not observe the expected attention store result"
        );
        ensure!(
            metadata.as_ref().map(|value| value.text.as_str()) == (!outage).then_some("compacting"),
            "attention metadata did not reflect the store result"
        );
        ensure!(
            traces.contains("PreCompact could not schedule a session summary"),
            "PreCompact did not request a summary from the fixture's unbound services"
        );
        let committed = pending
            .try_recv()
            .context("pre-broadcast handoff probe")??;
        ensure!(
            status == StatusCode::OK
                && committed == 1
                && matches!(captured.as_slice(), [(event, _)] if event.event_type.as_str() == "pre_compact"),
            "PreCompact did not commit awaiting_handoff and broadcast normally"
        );
        canonicalize(&mut body);
        ensure!(
            body == row["expect"]["native_output"],
            "PreCompact provider output changed"
        );
        Ok(body)
    };
    with_hook_database_on(&mut tokio::runtime::Builder::new_current_thread(), test)
}

#[test]
fn production_hook_corpus_pre_compact_survives_attention_store_outage() -> Result<()> {
    let with_attention = pre_compact_with_attention_store(false)?;
    let without_attention = pre_compact_with_attention_store(true)?;
    assert_eq!(with_attention, without_attention);
    Ok(())
}

const FOUND_WORK_ARM: &str = "_found_work_gate_armed_at";
const DEFERRED_ACTIVATION: &str = "_help_deferred_activation";

async fn install_link_read_fault(pool: &Pool, prefix: &str, outage: bool) -> Result<()> {
    let mut client = pool.get().await?;
    let txn = client.transaction().await?;
    txn.batch_execute(
        "SET LOCAL ROLE NONE;
         CREATE SEQUENCE hook_corpus_hits;
         GRANT SELECT, USAGE ON SEQUENCE hook_corpus_hits TO gobby_daemon_runtime;
         CREATE TABLE hook_corpus_link_fault (prefix text NOT NULL, outage boolean NOT NULL);
         GRANT SELECT, UPDATE ON hook_corpus_link_fault TO gobby_daemon_runtime;
         CREATE FUNCTION hook_corpus_link_read() RETURNS bigint LANGUAGE plpgsql AS $$
         BEGIN
             IF EXISTS (
                 SELECT 1 FROM hook_corpus_link_fault WHERE starts_with(current_query(), prefix)
             ) THEN
                 PERFORM nextval('hook_corpus_hits');
                 IF (SELECT outage FROM hook_corpus_link_fault) THEN
                     RAISE EXCEPTION 'synthetic session task link read failure';
                 END IF;
             END IF;
             RETURN 0;
         END $$;
         ALTER TABLE session_tasks RENAME TO hook_corpus_session_tasks;
         CREATE VIEW session_tasks AS SELECT * FROM hook_corpus_session_tasks
             OFFSET hook_corpus_link_read();
         GRANT SELECT ON session_tasks TO gobby_daemon_runtime;",
    )
    .await?;
    txn.execute(
        "INSERT INTO hook_corpus_link_fault VALUES ($1, $2)",
        &[&prefix, &outage],
    )
    .await?;
    txn.commit().await?;
    Ok(())
}

async fn mark_deferred_without_arm(pool: &Pool, session: Uuid) -> Result<()> {
    let patch = json!({(DEFERRED_ACTIVATION): true});
    pool.get()
        .await?
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)
             ON CONFLICT (session_id) DO UPDATE
             SET variables = (session_variables.variables - $3::text) || EXCLUDED.variables",
            &[&session, &patch, &FOUND_WORK_ARM],
        )
        .await?;
    Ok(())
}

async fn session_variables(pool: &Pool, session: Uuid) -> Result<Value> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&session],
        )
        .await?
        .try_get(0)?)
}

#[test]
fn production_hook_corpus_deferred_start_survives_link_read_outage() {
    let result = with_hook_database(async |pool| {
        let row = recorded_case("failing-session-task-manager")?;
        let (epoch, _) = webhook_epoch(None).await?;
        let mut replay = RouteReplay::for_case(Arc::clone(&pool), &row, epoch).await?;
        deliver_setups(&mut replay, &row).await?;
        let hub = replay.hub;
        let (status, _) = replay.deliver(&row, hub).await?;
        ensure!(status == StatusCode::OK, "prompt setup did not materialize");
        replay.observation.take();
        let session = active_session_id(&pool, &replay, &row).await?;
        let task = Uuid::new_v4().to_string();
        let client = pool.get().await?;
        client.execute(
            "INSERT INTO tasks (id, project_id, title, seq_num) VALUES ($1, $2, 'Synthetic claim', 1)",
            &[&task, &PROJECT],
        ).await?;
        client.execute(
            "INSERT INTO session_tasks (session_id, task_id, action) VALUES ($1, $2, 'claimed')",
            &[&session, &task],
        ).await?;
        drop(client);
        mark_deferred_without_arm(&pool, session).await?;
        install_link_read_fault(
            &pool,
            "SELECT t.created_in_session_id, t.closed_in_session_id",
            true,
        )
        .await?;
        ensure!(fault_hits(&pool).await? == 0, "setup reached the fault");

        let mut before_broadcast = replay
            .observation
            .observe_before_broadcast(Arc::clone(&pool), BroadcastProbe::FaultHits);
        let (status, mut failure) = replay.deliver(&row, hub).await?;
        let failure_observation = replay.observation.take();
        let failure_variables = session_variables(&pool, session).await?;
        let failure_hits = fault_hits(&pool).await?;
        let broadcast_hits = before_broadcast
            .try_recv()
            .context("deferred startup broadcast")??;
        ensure!(
            status == StatusCode::OK
                && failure_hits > 0
                && broadcast_hits == failure_hits
                && failure_variables[DEFERRED_ACTIVATION] == false
                && failure_variables[FOUND_WORK_ARM].is_null()
                && active_session_id(&pool, &replay, &row).await? == session,
            "deferred startup did not complete softly with the claim arm unset"
        );

        pool.get()
            .await?
            .execute("UPDATE hook_corpus_link_fault SET outage = false", &[])
            .await?;
        mark_deferred_without_arm(&pool, session).await?;
        let (status, mut healthy) = replay.deliver(&row, hub).await?;
        let healthy_observation = replay.observation.take();
        let healthy_variables = session_variables(&pool, session).await?;
        let healthy_hits = fault_hits(&pool).await?;
        ensure!(
            active_session_id(&pool, &replay, &row).await? == session,
            "startup changed session"
        );
        shutdown(Some(replay.served)).await;
        ensure!(
            status == StatusCode::OK
                && healthy_hits > failure_hits
                && healthy_variables[DEFERRED_ACTIVATION] == false
                && healthy_variables[FOUND_WORK_ARM].as_str().is_some(),
            "healthy deferred startup did not restore the claim arm"
        );
        for observation in [failure_observation, healthy_observation] {
            ensure!(
                matches!(observation.as_slice(), [(event, response)]
                    if event.event_type.as_str() == "before_agent"
                        && response.metadata["session_id"] == json!(session)),
                "deferred startup did not broadcast the prompt for the original session"
            );
        }
        canonicalize(&mut failure);
        canonicalize(&mut healthy);
        ensure!(
            failure == healthy,
            "link read outage changed the provider response"
        );
        Ok(())
    });
    assert!(result.is_ok(), "{result:?}");
}

fn explicit_start_with_link_reads(outage: bool) -> Result<Value> {
    let test = async |pool: Arc<Pool>| {
        let row = recorded_case("claude-session-start-resumed")?;
        let (epoch, _) = webhook_epoch(None).await?;
        let mut replay = RouteReplay::for_case(Arc::clone(&pool), &row, epoch).await?;
        deliver_setups(&mut replay, &row).await?;
        let session = active_session_id(&pool, &replay, &row).await?;
        install_link_read_fault(&pool, "SELECT MIN(created_at) FROM session_tasks", outage).await?;
        ensure!(
            fault_hits(&pool).await? == 0,
            "setup reached the explicit start read"
        );

        let (status, mut body) = replay.deliver(&row, replay.hub).await?;
        let observations = replay.observation.take();
        ensure!(
            fault_hits(&pool).await? > 0
                && active_session_id(&pool, &replay, &row).await? == session,
            "explicit start did not reach its own link read and retain the row"
        );
        shutdown(Some(replay.served)).await;
        ensure!(
            status == StatusCode::OK
                && matches!(observations.as_slice(), [(event, response)]
                    if event.event_type.as_str() == "session_start"
                        && response.metadata["session_id"] == json!(session)),
            "explicit start did not continue and broadcast"
        );
        canonicalize(&mut body);
        Ok(body)
    };
    with_hook_database_on(&mut tokio::runtime::Builder::new_current_thread(), test)
}

#[test]
fn production_hook_corpus_explicit_start_survives_link_read_outage() -> Result<()> {
    let healthy = explicit_start_with_link_reads(false)?;
    let outage = explicit_start_with_link_reads(true)?;
    assert_eq!(outage, healthy);
    Ok(())
}

async fn install_late_session_read_fault(pool: &Pool, outage: bool) -> Result<()> {
    let mut client = pool.get().await?;
    let txn = client.transaction().await?;
    txn.batch_execute(
        "SET LOCAL ROLE NONE;
         CREATE SEQUENCE hook_corpus_hits;
         CREATE SEQUENCE hook_corpus_scoped_reads;
         GRANT SELECT, USAGE ON SEQUENCE hook_corpus_hits, hook_corpus_scoped_reads
             TO gobby_daemon_runtime;
         CREATE TABLE hook_corpus_late_read_fault (outage boolean NOT NULL);
         GRANT SELECT ON hook_corpus_late_read_fault TO gobby_daemon_runtime;
         CREATE FUNCTION hook_corpus_late_session_read() RETURNS boolean LANGUAGE plpgsql AS $$
         BEGIN
             IF regexp_replace(btrim(current_query()), '[[:space:]]+', ' ', 'g') =
                'SELECT id FROM sessions WHERE id = $1 AND machine_id = $2 AND project_id = $3 AND source = $4 AND external_id = $5'
             THEN
                 IF nextval('hook_corpus_scoped_reads') = 1
                    AND (SELECT outage FROM hook_corpus_late_read_fault)
                 THEN
                     PERFORM nextval('hook_corpus_hits');
                     RAISE EXCEPTION 'synthetic late session transition read failure';
                 END IF;
             END IF;
             RETURN true;
         END $$;
         ALTER TABLE sessions RENAME TO hook_corpus_sessions;
         CREATE VIEW sessions AS SELECT * FROM hook_corpus_sessions
             WHERE hook_corpus_late_session_read();
         GRANT SELECT, UPDATE ON sessions TO gobby_daemon_runtime;",
    )
    .await?;
    txn.execute(
        "INSERT INTO hook_corpus_late_read_fault VALUES ($1)",
        &[&outage],
    )
    .await?;
    txn.commit().await?;
    Ok(())
}

async fn turn_state(pool: &Pool, session: Uuid) -> Result<Value> {
    let entry_id = format!("session:{session}");
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT payload -> 'turn_lifecycle' FROM attention_states WHERE entry_id = $1",
            &[&entry_id],
        )
        .await?
        .try_get(0)?)
}

fn before_tool_with_late_session_read(outage: bool) -> Result<(Value, Value)> {
    let test = async |pool: Arc<Pool>| {
        let row = recorded_case("failing-session-manager")?;
        let (epoch, _) = webhook_epoch(None).await?;
        let mut replay = RouteReplay::for_case(Arc::clone(&pool), &row, epoch).await?;
        deliver_setups(&mut replay, &row).await?;
        let hub = replay.hub;
        let session = active_session_id(&pool, &replay, &row).await?;
        let tool = row["payload"]["tool_name"]
            .as_str()
            .context("recorded tool")?;
        let before = turn_state(&pool, session).await?;
        install_late_session_read_fault(&pool, outage).await?;
        ensure!(
            fault_hits(&pool).await? == 0
                && tool_progress(&pool, session, tool, "tool_started").await? == 0,
            "setup already reached the fault or recorded tool progress"
        );
        let mut progress = replay.observation.observe_before_broadcast(
            Arc::clone(&pool),
            BroadcastProbe::ToolProgress {
                session,
                tool: tool.into(),
                kind: "tool_started",
            },
        );
        let (status, mut body) = replay.deliver(&row, hub).await?;
        let observations = replay.observation.take();
        let after = turn_state(&pool, session).await?;
        let exact_reads: i64 = pool
            .get()
            .await?
            .query_one("SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM hook_corpus_scoped_reads", &[])
            .await?
            .try_get(0)?;
        let failures = fault_hits(&pool).await?;
        shutdown(Some(replay.served)).await;
        ensure!(
            exact_reads >= 2 && failures == i64::from(outage),
            "expected one failing transition read only in the outage and later healthy rechecks"
        );
        if outage {
            ensure!(after == before, "late read failure changed the stored turn");
        } else {
            ensure!(
                after["turn_state"] == "open" && after["open_tools"] != before["open_tools"],
                "healthy late read did not commit the tool transition"
            );
        }
        ensure!(
            status == StatusCode::OK
                && progress
                    .try_recv()
                    .context("pre-broadcast tool progress probe")??
                    == 1,
            "late read outcome changed the response status or suppressed tool progress"
        );
        let [(event, response)] = observations.as_slice() else {
            anyhow::bail!("expected one tool broadcast");
        };
        ensure!(
            event.event_type.as_str() == "before_tool",
            "tool broadcast event changed"
        );
        canonicalize(&mut body);
        ensure!(
            body == row["expect"]["native_output"],
            "tool provider output changed"
        );
        let mut observed_response = response_fields(response.clone());
        canonicalize(&mut observed_response);
        Ok((body, observed_response))
    };
    with_hook_database_on(&mut tokio::runtime::Builder::new_current_thread(), test)
}

#[test]
fn production_hook_corpus_late_session_read_outage_preserves_tool_progress() -> Result<()> {
    let healthy = before_tool_with_late_session_read(false)?;
    let outage = before_tool_with_late_session_read(true)?;
    assert_eq!(outage, healthy);
    Ok(())
}

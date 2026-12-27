use super::*;
use crate::hook_handlers::test_support::with_hook_database_on;
use gobby_agents::attention::AttentionStore;
use gobby_core::postgres_pool::PoolSettings;
use std::sync::Mutex;
use std::time::{Duration, Instant};

fn recorded_fault(id: &str) -> Result<Value> {
    corpus()?
        .into_iter()
        .find(|row| row["id"] == id)
        .with_context(|| format!("recorded fault {id}"))
}

#[test]
fn production_hook_corpus_missing_project_marker_degrades_startup() {
    let result = with_hook_database(async |pool| {
        let row = recorded_fault("failing-resolve-project-id")?;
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
        let row = recorded_fault("failing-attention-metadata-store")?;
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
        let external = row["payload"]["session_id"]
            .as_str()
            .context("external ID")?;
        let session: Uuid = pool
            .get()
            .await?
            .query_one(
                "SELECT id FROM sessions WHERE machine_id = $1 AND external_id = $2",
                &[&hub, &external],
            )
            .await?
            .try_get(0)?;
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

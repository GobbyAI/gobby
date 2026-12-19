use std::io;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_sessions::execution_chain::native_exec_failures::NativeFailureReceipts;
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, oneshot};

use super::tests::{LIVE, MACHINE, database, event, seed};
use crate::front_door::hook_runtime::observer_host::{ComposedObserverReads, ObserverHost};

#[test]
fn native_binding_retirement_preserves_state_after_transcript_rebind() -> anyhow::Result<()> {
    let database = database()?;
    let home = tempfile::tempdir()?;
    let directory = home.path().join(".codex/sessions");
    std::fs::create_dir_all(&directory)?;
    let transcript = directory.join("rollout-original.jsonl");
    let replacement = directory.join("rollout-replacement.jsonl");
    let receipt = json!({
        "timestamp": "2026-07-18T21:00:00Z",
        "type": "response_item",
        "payload": {
            "type": "custom_tool_call_output",
            "call_id": "outer-failed",
            "output": [
                {"type": "input_text", "text": "Script failed\nWall time 0.1 seconds\nOutput:\n"},
                {"type": "input_text", "text": "Script error:\nexec_command failed: CreateProcess"}
            ]
        }
    });
    std::fs::write(&transcript, format!("{receipt}\n"))?;
    std::fs::write(&replacement, "")?;
    let original_path = transcript
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("invalid fixture path"))?;
    let replacement_path = replacement
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("invalid fixture path"))?;
    let original = json!({
        "task_tool_bindings": {"codex:failed": {"pending": true, "native_outer_call_id": "outer-failed"}},
        "claimed_shell_snapshots": {"failed": {"proof": 1}},
        "worktree_shell_calls": {"failed": {"proof": 1}},
        "git_operation_ownership": {"/fixture/failed": {"pending": true, "call_id": "failed"}}
    });
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-binding-rebind-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            pool.transaction(None, async |tx| -> Result<(), TransactionError> {
                tx.execute(
                    "UPDATE sessions SET source = 'codex', status = 'active', transcript_path = $2 WHERE id = $1",
                    &[&LIVE, &original_path],
                ).await?;
                tx.execute(
                    "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                    &[&LIVE, &original],
                ).await?;
                Ok(())
            }).await?;

            let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
            let reads = ComposedObserverReads::new(Arc::clone(&pool), MACHINE, ObserverHost {
                user_home: home.path().to_path_buf(),
                archive_dir: home.path().join("archives"),
                transcript_permits: Arc::new(Semaphore::new(1)),
                config,
                native_failures: Default::default(),
            });
            let mut hook = event(LIVE, HookEventType::BeforeTool);
            hook.source = SessionSource::Codex;
            hook.metadata.insert("_native_hook_type".into(), json!("PreToolUse"));
            hook.data.insert("transcript_path".into(), json!(original_path));

            let (opened, transcript_opened) = oneshot::channel();
            let (rebound, rebind_finished) = oneshot::channel();
            let (scanned, failure_proven) = oneshot::channel();
            let reconcile = reads.reconcile_native_bindings_with(
                LIVE, &hook, move |mut file, candidates| {
                    opened.send(()).map_err(|()| io::Error::other("rebind stopped before open"))?;
                    rebind_finished.blocking_recv().map_err(io::Error::other)?;
                    let failures = NativeFailureReceipts::default()
                        .failed_native_outer_calls(&mut file, candidates);
                    scanned.send(failures.contains("outer-failed"))
                        .map_err(|_| io::Error::other("scan result receiver closed"))?;
                    Ok(failures)
                },
            );
            let rebind = async {
                transcript_opened.await?;
                pool.transaction(None, async |tx| -> Result<(), TransactionError> {
                    let affected = tx.execute(
                        "UPDATE sessions SET transcript_path = $2 WHERE id = $1",
                        &[&LIVE, &replacement_path],
                    ).await?;
                    assert_eq!(affected, 1);
                    Ok(())
                }).await?;
                rebound.send(()).map_err(|()| anyhow::anyhow!("scan stopped before rebind committed"))
            };
            let (completion, rebound) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(reconcile, rebind)
            }).await?;
            rebound?;
            assert!(failure_proven.await?, "the original file must prove the failure");
            assert_eq!(completion, None, "stale transcript proof cannot establish completion");

            let current: Value = pool.get().await?.query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1", &[&LIVE],
            ).await?.get(0);
            assert_eq!(current, original, "stale transcript proof must leave every variable unchanged");
            Ok(())
        })
}

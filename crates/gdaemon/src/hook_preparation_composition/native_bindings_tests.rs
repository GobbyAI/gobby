use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_ingress::pipeline::ordering::SessionPreparation;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_ingress::sessions::preparation::CoordinatedPreparation;
use gobby_sessions::execution_chain::native_exec_failures::NativeFailureCache;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::mutate::StatusSink;
use gobby_workflows::engine::driver::PassProject;
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use super::tests::{GateChecks, LIVE, MACHINE, PROJECT, RemainingEffects, database, event, seed};
use super::{ComposedPreparationOwner, HookPreparationOwner};
use crate::front_door::hook_runtime::observer_host::{ComposedObserverReads, ObserverHost};

fn write_transcript(home: &Path) -> anyhow::Result<std::path::PathBuf> {
    let directory = home.join(".codex/sessions");
    fs::create_dir_all(&directory)?;
    let path = directory.join("rollout-fixture.jsonl");
    let receipt = |call_id, output| {
        json!({
            "timestamp": "2026-07-18T21:00:00Z",
            "type": "response_item",
            "payload": {"type": "custom_tool_call_output", "call_id": call_id, "output": output}
        })
    };
    let failed = receipt(
        "outer-failed",
        json!([
            {"type": "input_text", "text": "Script failed\nWall time 0.1 seconds\nOutput:\n"},
            {"type": "input_text", "text": "Script error:\nexec_command failed: CreateProcess"}
        ]),
    );
    let healthy = receipt(
        "outer-healthy",
        json!([{"type": "input_text", "text": "Script completed"}]),
    );
    fs::write(&path, format!("{failed}\n{healthy}\n"))?;
    Ok(path)
}

async fn variables(pool: &Pool) -> anyhow::Result<Value> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&LIVE],
        )
        .await?;
    Ok(row.try_get(0)?)
}

#[test]
fn native_bindings_retire_only_transcript_proven_local_failures() -> anyhow::Result<()> {
    let database = database()?;
    let home = tempfile::tempdir()?;
    let transcript = write_transcript(home.path())?;
    let path = transcript
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("fixture path is not UTF-8"))?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-native-binding-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            let original = json!({
                "task_tool_bindings": {
                    "codex:failed": {"pending": true, "native_outer_call_id": "outer-failed"},
                    "codex:healthy": {"pending": true, "native_outer_call_id": "outer-healthy"}
                },
                "claimed_shell_snapshots": {"failed": {"proof": 1}, "healthy": {"proof": 2}},
                "worktree_shell_calls": {"failed": {"proof": 1}, "healthy": {"proof": 2}},
                "git_operation_ownership": {
                    "/fixture/failed": {"pending": true, "call_id": "failed"},
                    "/fixture/healthy": {"pending": true, "call_id": "healthy"}
                }
            });
            {
                let client = pool.get().await?;
                client.execute(
                    "UPDATE sessions SET source = 'codex', status = 'active', transcript_path = $2 WHERE id = $1",
                    &[&LIVE, &path],
                ).await?;
                client.execute(
                    "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                    &[&LIVE, &original],
                ).await?;
            }

            let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
            let reads = ComposedObserverReads::new(Arc::clone(&pool), MACHINE, ObserverHost {
                user_home: home.path().to_path_buf(),
                archive_dir: home.path().join("archives"),
                transcript_permits: Arc::new(Semaphore::new(1)),
                config,
                native_failures: Default::default(),
            });
            let sink: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &sink, None, MACHINE);
            let coordinator = SessionCoordinator::default();
            let sessions = HookPreparationOwner::new(
                &pool, &rows, &coordinator, MACHINE, PassProject::Project(PROJECT),
            );
            let mut remaining = RemainingEffects::default();
            remaining.allow = true;
            let owner = ComposedPreparationOwner::new(sessions, &remaining)
                .with_native_binding_reconciliation(&reads);
            let machine = MACHINE.to_string();
            let preparation = CoordinatedPreparation {
                coordinator: &coordinator, hub_machine: &machine, owner: &owner,
                terminal: &GateChecks, managed: &GateChecks, refs: None,
            };
            let mut local = event(LIVE, HookEventType::BeforeTool);
            local.source = SessionSource::Codex;
            local.metadata.insert("_native_hook_type".into(), json!("PreToolUse"));
            local.data.insert("transcript_path".into(), json!(path));

            let mut remote = local.clone();
            assert!(preparation.post_activation(&mut remote, EpochScope::Remote(MACHINE), &mut None).await?.is_none());
            assert_eq!(remote.metadata.get("_platform_session_id"), Some(&json!(LIVE)));
            assert_eq!(variables(&pool).await?, original, "a bound remote delivery cannot retire local state");

            assert!(preparation.post_activation(&mut local, EpochScope::Local, &mut None).await?.is_none());
            assert_eq!(local.metadata.get("_platform_session_id"), Some(&json!(LIVE)));
            let current = variables(&pool).await?;
            assert_eq!(current["task_tool_bindings"]["codex:failed"]["pending"], false,
                "the admitted local hook must retire the transcript-proven failure");
            let mut expected = original;
            expected["task_tool_bindings"]["codex:failed"]["pending"] = json!(false);
            expected["task_tool_bindings"]["codex:failed"]["abandoned"] = json!(true);
            for (key, id) in [
                ("claimed_shell_snapshots", "failed"),
                ("worktree_shell_calls", "failed"),
                ("git_operation_ownership", "/fixture/failed"),
            ] {
                expected[key].as_object_mut().expect("fixture variable object").remove(id);
            }
            assert_eq!(current, expected, "retirement changes only proven pending state");
            Ok(())
        })
}

#[test]
fn a_second_hook_reuses_the_rollout_prefix() -> anyhow::Result<()> {
    let database = database()?;
    let home = tempfile::tempdir()?;
    let transcript = write_transcript(home.path())?;
    let path = transcript
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("fixture path is not UTF-8"))?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-native-prefix-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            let bindings = json!({
                "task_tool_bindings": {
                    "codex:healthy": {"pending": true, "native_outer_call_id": "outer-healthy"}
                }
            });
            {
                let client = pool.get().await?;
                client.execute(
                    "UPDATE sessions SET source = 'codex', status = 'active', transcript_path = $2 WHERE id = $1",
                    &[&LIVE, &path],
                ).await?;
                client.execute(
                    "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                    &[&LIVE, &bindings],
                ).await?;
            }

            let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
            let cache = Arc::new(NativeFailureCache::default());
            let host = ObserverHost {
                user_home: home.path().to_path_buf(),
                archive_dir: home.path().join("archives"),
                transcript_permits: Arc::new(Semaphore::new(1)),
                config,
                native_failures: Arc::clone(&cache),
            };
            let reads = ComposedObserverReads::new(Arc::clone(&pool), MACHINE, host.clone());
            let sink: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &sink, None, MACHINE);
            let coordinator = SessionCoordinator::default();
            let sessions = HookPreparationOwner::new(
                &pool, &rows, &coordinator, MACHINE, PassProject::Project(PROJECT),
            );
            let mut remaining = RemainingEffects::default();
            remaining.allow = true;
            let owner = ComposedPreparationOwner::new(sessions, &remaining)
                .with_native_binding_reconciliation(&reads);
            let machine = MACHINE.to_string();
            let preparation = CoordinatedPreparation {
                coordinator: &coordinator, hub_machine: &machine, owner: &owner,
                terminal: &GateChecks, managed: &GateChecks, refs: None,
            };
            let mut hook = event(LIVE, HookEventType::BeforeTool);
            hook.source = SessionSource::Codex;
            hook.metadata.insert("_native_hook_type".into(), json!("PreToolUse"));
            hook.data.insert("transcript_path".into(), json!(path));

            let mut remote = hook.clone();
            assert!(preparation.post_activation(&mut remote, EpochScope::Remote(MACHINE), &mut None).await?.is_none());
            assert_eq!(cache.verified_len(path), None, "a remote delivery reads no rollout");

            let first_len = fs::metadata(&transcript)?.len();
            assert!(preparation.post_activation(&mut hook.clone(), EpochScope::Local, &mut None).await?.is_none());
            assert_eq!(cache.verified_len(path), Some(first_len),
                "the first local hook keeps the verified rollout prefix");
            assert_eq!(host.native_failures.verified_len(path), Some(first_len),
                "every clone of the host shares one cache");

            let appended = json!({"type": "event_msg", "payload": {"type": "token_count"}});
            let mut rollout = fs::read_to_string(&transcript)?;
            rollout.push_str(&format!("{appended}\n"));
            fs::write(&transcript, &rollout)?;
            assert!(preparation.post_activation(&mut hook.clone(), EpochScope::Local, &mut None).await?.is_none());
            assert_eq!(cache.verified_len(path), Some(rollout.len() as u64),
                "the second hook extends the shared prefix");
            assert_eq!(variables(&pool).await?, bindings, "a healthy call stays pending");
            Ok(())
        })
}

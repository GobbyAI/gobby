use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use gobby_core::acp::SupervisorCommand;
use tokio::time::timeout;

use super::{
    Arc, Client, LIMIT, MACHINE, PROJECT, Pool, Result, SESSION, StatusSink, Uuid, capture,
    fixture, status,
};
use crate::acp_lifecycle::{AcpLifecycleHost, LifecycleError, NativeAcpLifecycle, Operation};
use crate::hosts::{AcpProviderConfig, ConfiguredAcpHost};

const PEER: &str = r#"
set -eu
request_id() {
    printf '%s\n' "$1" | sed -n 's/.*"id":[[:space:]]*\([0-9][0-9]*\).*/\1/p'
}
while IFS= read -r frame; do
    case "$frame" in
        *'"method":"initialize"'*)
            : > initializing
            for attempt in $(seq 1 100); do
                [ ! -f hold-initialize ] || [ -f release-initialize ] || { sleep 0.05; continue; }
                break
            done
            capabilities='{"sessionCapabilities":{"close":{},"delete":{}}}'
            if [ -f unsupported ]; then capabilities='{}'; fi
            printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":%s}}\n' "$(request_id "$frame")" "$capabilities"
            ;;
        *'"method":"session/close"'*|*'"method":"session/delete"'*)
            printf '%s\n' "$frame" > rpc
            if [ -f kill-watchdog ]; then
                kill -KILL "$PPID"
            fi
            if [ -f rpc-error ]; then
                printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"local peer refused"}}\n' "$(request_id "$frame")"
            else
                printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$(request_id "$frame")"
            fi
            ;;
    esac
done
: > stopping
attempts=0
while [ ! -f release ] && [ "$attempts" -lt 50 ]; do
    attempts=$((attempts + 1))
    sleep 0.05
done
"#;

struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn native_fixture(
    pool: Arc<Pool>,
    observer: &Client,
    sink: StatusSink,
) -> Result<(Workspace, NativeAcpLifecycle)> {
    let workspace =
        Workspace(std::env::temp_dir().join(format!("gchat-acp-lifecycle-{}", Uuid::new_v4())));
    fs::create_dir(&workspace.0)?;
    let cwd = workspace.0.canonicalize()?;
    let script = cwd.join("peer.sh");
    fs::write(&script, PEER)?;
    let stored = cwd.to_str().expect("UTF-8 fixture path");
    observer
        .execute(
            "UPDATE sessions SET workspace_path = $2 WHERE id = $1",
            &[&SESSION, &stored],
        )
        .await?;
    observer
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&MACHINE, &PROJECT, &stored],
        )
        .await?;
    let supervisor =
        std::env::var_os("GOBBY_TEST_ACP_SUPERVISOR").expect("nextest ACP supervisor fixture");
    let provider = ConfiguredAcpHost::new(AcpProviderConfig {
        name: "grok".into(),
        display_name: "local lifecycle peer".into(),
        executable: PathBuf::from("/bin/sh"),
        args: vec![script.into_os_string()],
        environment: [(OsString::from("PATH"), OsString::from("/bin:/usr/bin"))].into(),
        supervisor: SupervisorCommand {
            executable: supervisor.into(),
            dispatch_arg: "--acp-supervisor".into(),
        },
        sandbox_prepare: None,
        agy_guard: None,
        test_request_timeout: None,
        supports_cached_auth: false,
    })
    .map_err(anyhow::Error::msg)?;
    Ok((
        workspace,
        NativeAcpLifecycle::new(
            pool,
            MACHINE,
            Arc::new(provider),
            sink,
            Arc::new(|_| None),
            0,
            0,
        ),
    ))
}

async fn wait_for_file(root: &Path, name: &str) {
    timeout(LIMIT, async {
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(10));
        while !root.join(name).is_file() {
            tick.tick().await;
        }
    })
    .await
    .expect("the real peer reaches the stop barrier");
}

#[test]
fn close_waits_for_confirmed_stop_before_expiry() -> Result<()> {
    let response = check_wait_for_stop(Operation::Close)?;
    assert_eq!(response["session"]["status"], "expired");
    assert_eq!(response["session"]["id"], SESSION.to_string());
    assert_eq!(
        response["session"]["acp"],
        serde_json::json!({
            "capabilities": {"resume": false, "close": true, "delete": true},
            "additional_directories": [],
        })
    );
    Ok(())
}

#[test]
fn delete_waits_for_confirmed_stop_before_deletion() -> Result<()> {
    let response = check_wait_for_stop(Operation::Delete)?;
    assert_eq!(response["disposition"], "deleted");
    assert_eq!(response["session"]["external_id"], "fixture-session");
    Ok(())
}

fn check_wait_for_stop(operation: Operation) -> Result<serde_json::Value> {
    fixture("", async |pool, observer| {
        let (sink, events) = capture();
        let (workspace, host) = native_fixture(pool, &observer, sink).await?;
        let operation_task =
            tokio::spawn(async move { host.perform(&SESSION.to_string(), operation).await });
        wait_for_file(&workspace.0, "stopping").await;
        let rpc: serde_json::Value = serde_json::from_slice(&fs::read(workspace.0.join("rpc"))?)?;
        assert_eq!(rpc["method"], operation.method());
        assert_eq!(rpc["params"]["sessionId"], "fixture-session");
        assert_eq!(status(&observer).await?.as_deref(), Some("active"));
        assert!(events.lock().unwrap().is_empty());
        fs::write(workspace.0.join("release"), "")?;
        let response = timeout(LIMIT, operation_task)
            .await??
            .expect("native lifecycle success");
        let (expected_status, expected_event) = match operation {
            Operation::Close => (Some("expired"), "session_expired"),
            Operation::Delete => (None, "session_deleted"),
        };
        assert_eq!(status(&observer).await?.as_deref(), expected_status);
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, expected_event);
        Ok(response)
    })
}

#[test]
fn close_and_delete_with_failed_stop_leave_row_and_publish_nothing() -> Result<()> {
    for operation in [Operation::Close, Operation::Delete] {
        fixture("", async |pool, observer| {
            let (sink, events) = capture();
            let (workspace, host) = native_fixture(pool, &observer, sink).await?;
            fs::write(workspace.0.join("kill-watchdog"), "")?;
            fs::write(workspace.0.join("release"), "")?;
            let result = timeout(LIMIT, host.perform(&SESSION.to_string(), operation)).await?;
            let rpc: serde_json::Value =
                serde_json::from_slice(&fs::read(workspace.0.join("rpc"))?)?;
            assert_eq!(rpc["method"], operation.method());
            assert!(matches!(result, Err(LifecycleError::Internal)));
            assert_eq!(status(&observer).await?.as_deref(), Some("active"));
            assert!(events.lock().unwrap().is_empty());
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn unsupported_native_lifecycle_sends_no_rpc_and_leaves_the_row_active() -> Result<()> {
    fixture("", async |pool, observer| {
        let (sink, events) = capture();
        let (workspace, host) = native_fixture(pool, &observer, sink).await?;
        fs::write(workspace.0.join("unsupported"), "")?;
        fs::write(workspace.0.join("release"), "")?;
        let result = host.perform(&SESSION.to_string(), Operation::Close).await;
        assert!(matches!(result, Err(LifecycleError::CapabilityUnsupported)));
        assert!(workspace.0.join("initializing").is_file());
        assert!(!workspace.0.join("rpc").exists());
        assert_eq!(status(&observer).await?.as_deref(), Some("active"));
        assert!(events.lock().unwrap().is_empty());
        Ok(())
    })
}

#[test]
fn native_lifecycle_rpc_error_leaves_the_row_active() -> Result<()> {
    fixture("", async |pool, observer| {
        let (sink, events) = capture();
        let (workspace, host) = native_fixture(pool, &observer, sink).await?;
        fs::write(workspace.0.join("rpc-error"), "")?;
        fs::write(workspace.0.join("release"), "")?;
        let result = host.perform(&SESSION.to_string(), Operation::Delete).await;
        assert!(matches!(result, Err(LifecycleError::Internal)));
        assert!(workspace.0.join("rpc").is_file());
        assert_eq!(status(&observer).await?.as_deref(), Some("active"));
        assert!(events.lock().unwrap().is_empty());
        Ok(())
    })
}

#[test]
fn native_lifecycle_refuses_workspace_generation_changed_during_initialize() -> Result<()> {
    fixture("", async |pool, observer| {
        let (sink, events) = capture();
        let (workspace, host) = native_fixture(pool, &observer, sink).await?;
        fs::write(workspace.0.join("hold-initialize"), "")?;
        fs::write(workspace.0.join("release"), "")?;
        let operation =
            tokio::spawn(async move { host.perform(&SESSION.to_string(), Operation::Close).await });
        wait_for_file(&workspace.0, "initializing").await;
        observer
            .execute(
                "UPDATE sessions SET workspace_generation = workspace_generation + 1 WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        fs::write(workspace.0.join("release-initialize"), "")?;
        assert!(matches!(
            timeout(LIMIT, operation).await??,
            Err(LifecycleError::WorkspaceIdentity(_))
        ));
        assert!(!workspace.0.join("rpc").exists());
        assert_eq!(status(&observer).await?.as_deref(), Some("active"));
        assert!(events.lock().unwrap().is_empty());
        Ok(())
    })
}

#[test]
fn native_delete_refuses_workspace_generation_changed_after_rpc() -> Result<()> {
    fixture("", async |pool, observer| {
        let (sink, events) = capture();
        let (workspace, host) = native_fixture(pool, &observer, sink).await?;
        let operation =
            tokio::spawn(
                async move { host.perform(&SESSION.to_string(), Operation::Delete).await },
            );
        wait_for_file(&workspace.0, "stopping").await;
        assert!(workspace.0.join("rpc").is_file());
        observer
            .execute(
                "UPDATE sessions SET workspace_generation = workspace_generation + 1 WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        fs::write(workspace.0.join("release"), "")?;
        assert!(matches!(
            timeout(LIMIT, operation).await??,
            Err(LifecycleError::WorkspaceIdentity(_))
        ));
        assert_eq!(status(&observer).await?.as_deref(), Some("active"));
        assert!(events.lock().unwrap().is_empty());
        Ok(())
    })
}

#[test]
fn native_lifecycle_refuses_an_unregistered_workspace_before_launch() -> Result<()> {
    fixture("", async |pool, observer| {
        let (sink, events) = capture();
        let (workspace, host) = native_fixture(pool, &observer, sink).await?;
        observer
            .execute(
                "DELETE FROM project_checkouts WHERE project_id = $1 AND machine_id = $2",
                &[&PROJECT, &MACHINE],
            )
            .await?;
        let result = host.perform(&SESSION.to_string(), Operation::Close).await;
        assert!(matches!(result, Err(LifecycleError::WorkspaceIdentity(_))));
        assert!(!workspace.0.join("initializing").exists());
        assert_eq!(status(&observer).await?.as_deref(), Some("active"));
        assert!(events.lock().unwrap().is_empty());
        Ok(())
    })
}

#[test]
fn native_lifecycle_refuses_an_unavailable_saved_sandbox_policy_before_launch() -> Result<()> {
    fixture("", async |pool, observer| {
        let (sink, events) = capture();
        let (workspace, host) = native_fixture(pool, &observer, sink).await?;
        observer.execute(
            "UPDATE sessions SET sandbox_enabled = true, sandbox_policy_hash = 'unavailable-policy' WHERE id = $1",
            &[&SESSION],
        ).await?;
        let result = host.perform(&SESSION.to_string(), Operation::Delete).await;
        assert!(matches!(result, Err(LifecycleError::WorkspaceIdentity(_))));
        assert!(!workspace.0.join("initializing").exists());
        assert_eq!(status(&observer).await?.as_deref(), Some("active"));
        assert!(events.lock().unwrap().is_empty());
        Ok(())
    })
}

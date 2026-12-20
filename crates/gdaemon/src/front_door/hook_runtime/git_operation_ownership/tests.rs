use std::sync::{Arc, Mutex};

use gobby_workflows::engine::read_status_paths;
use serde_json::json;

use super::*;

const SCOPE: GitOperationScope = GitOperationScope {
    session_id: Uuid::from_u128(1),
    machine_id: Uuid::from_u128(2),
};

#[test]
fn operation_status_preserves_literal_paths_and_both_rename_names() {
    let status = b"R  new\\name\0old\\name\0?? padded name \0";
    let paths = read_status_paths(status).expect("valid porcelain status");
    assert_eq!(
        paths.into_iter().collect::<Vec<_>>(),
        [r"new\name", r"old\name", "padded name "]
    );
    assert!(read_status_paths(b"R  missing old name\0").is_none());
}

#[derive(Default)]
struct State {
    entries: Map<String, Value>,
    identities: BTreeMap<String, Option<String>>,
    digests: BTreeMap<String, DirtyHashes>,
    peer: Option<String>,
    stall_peer: bool,
    replace_during_digest: Option<(String, Value)>,
}

#[derive(Default)]
struct Host {
    state: Arc<Mutex<State>>,
    rolled_back: Arc<tokio::sync::Notify>,
    /// Whether each rollback ran with a write-fence capture in force, in run order.
    carried: Arc<Mutex<Vec<bool>>>,
}

impl Host {
    fn with_entries(entries: Value) -> Self {
        let host = Self::default();
        *host.state() = State {
            entries: entries.as_object().expect("fixture entries").clone(),
            ..State::default()
        };
        host
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("lock fixture state")
    }

    fn snapshot(&self, root: &str, identity: Option<&str>, hashes: Value) {
        let mut state = self.state();
        state
            .identities
            .insert(root.into(), identity.map(str::to_owned));
        state.digests.insert(
            root.into(),
            serde_json::from_value(hashes).expect("fixture digests"),
        );
    }
}

impl GitOperationHost for Host {
    fn read_entries(
        &self,
        scope: GitOperationScope,
    ) -> BoxFut<'_, Result<Map<String, Value>, GitOperationError>> {
        Box::pin(async move {
            assert_eq!(scope, SCOPE);
            Ok(self.state().entries.clone())
        })
    }

    fn mutate_entries<'a>(
        &'a self,
        scope: GitOperationScope,
        change: OperationChange<'a>,
    ) -> BoxFut<'a, Result<(), GitOperationError>> {
        Box::pin(async move {
            assert_eq!(scope, SCOPE);
            let mut state = self.state();
            let mut entries = state.entries.clone();
            if change(&mut entries)? {
                state.entries = entries;
            }
            Ok(())
        })
    }

    fn rollback_entries(
        &self,
        scope: GitOperationScope,
        change: OperationChange<'static>,
    ) -> BoxFut<'static, Result<(), GitOperationError>> {
        let state = Arc::clone(&self.state);
        let rolled_back = Arc::clone(&self.rolled_back);
        let carried = Arc::clone(&self.carried);
        Box::pin(async move {
            let capture = gobby_core::postgres_pool::FenceCapture::current();
            carried
                .lock()
                .expect("lock carried")
                .push(capture.is_some());
            assert_eq!(scope, SCOPE);
            change(&mut state.lock().expect("lock fixture state").entries)?;
            rolled_back.notify_one();
            Ok(())
        })
    }

    fn registered<'a>(
        &'a self,
        scope: GitOperationScope,
        _root: &'a str,
    ) -> BoxFut<'a, Result<bool, GitOperationError>> {
        Box::pin(async move {
            assert_eq!(scope, SCOPE);
            Ok(true)
        })
    }

    fn operation_identity<'a>(
        &'a self,
        scope: GitOperationScope,
        root: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, GitOperationError>> {
        Box::pin(async move {
            assert_eq!(scope, SCOPE);
            Ok(self.state().identities.get(root).cloned().flatten())
        })
    }

    fn worktree_digests<'a>(
        &'a self,
        scope: GitOperationScope,
        root: &'a str,
    ) -> BoxFut<'a, Result<Option<DirtyHashes>, GitOperationError>> {
        Box::pin(async move {
            assert_eq!(scope, SCOPE);
            let mut state = self.state();
            if state
                .replace_during_digest
                .as_ref()
                .is_some_and(|(path, _)| path == root)
            {
                let (path, newer) = state.replace_during_digest.take().expect("matching root");
                state.entries.insert(path, newer);
            }
            Ok(state.digests.get(root).cloned())
        })
    }

    fn live_peer_owns<'a>(
        &'a self,
        scope: GitOperationScope,
        root: &'a str,
        identity: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, GitOperationError>> {
        Box::pin(async move {
            assert_eq!(scope, SCOPE);
            let (stall, conflict) = {
                let state = self.state();
                let entry = state
                    .entries
                    .get(root)
                    .expect("publish before checking live peers");
                assert_eq!(entry.get("pending"), Some(&json!(true)));
                assert_eq!(entry.get("before").and_then(Value::as_str), identity);
                (state.stall_peer, state.peer.as_deref() == Some(root))
            };
            if stall {
                std::future::pending::<()>().await;
            }
            Ok(conflict)
        })
    }
}

#[tokio::test]
async fn delivery_expiry_rolls_back_a_published_continuation() -> Result<(), GitOperationError> {
    let previous =
        json!({"call_id": "prior", "identity": "merge-1", "started_at": 42, "hashes": {}});
    let host = Host::with_entries(json!({"/repo": previous.clone()}));
    host.snapshot("/repo", Some("merge-1"), json!({}));
    host.state().stall_peer = true;
    let owner = GitOperationOwnership::new(&host);

    let result = tokio::time::timeout(
        Duration::from_millis(10),
        owner.begin_git_operation_call(SCOPE, "expired", &["/repo"]),
    )
    .await;
    assert!(result.is_err(), "delivery expires during the peer read");
    tokio::time::timeout(Duration::from_secs(1), host.rolled_back.notified())
        .await
        .expect("the cleanup owner survives delivery expiry");
    assert_eq!(host.state().entries.get("/repo"), Some(&previous));

    host.state().stall_peer = false;
    owner
        .begin_git_operation_call(SCOPE, "retry", &["/repo"])
        .await?;
    assert_eq!(host.state().entries["/repo"]["call_id"], json!("retry"));
    Ok(())
}

#[tokio::test]
async fn begin_publishes_before_peer_check_and_keeps_an_existing_call()
-> Result<(), GitOperationError> {
    let host = Host::default();
    host.snapshot(
        "/repo",
        None,
        json!({"old.txt": "before", "deleted.txt": null}),
    );
    host.snapshot("/peer", Some("merge-1"), json!({}));
    host.state().peer = Some("/peer".into());
    let owner = GitOperationOwnership::new(&host);

    owner
        .begin_git_operation_call(SCOPE, "execution", &["/repo"])
        .await?;
    let reserved = host.state().entries.get("/repo").cloned();
    assert_eq!(
        reserved.as_ref().and_then(|entry| entry.get("call_id")),
        Some(&json!("execution")),
        "begin reserves the admitted Git operation",
    );
    let reserved = reserved.expect("pending reservation");
    assert_eq!(
        reserved["before_hashes"],
        json!({"old.txt": "before", "deleted.txt": null})
    );
    assert!(reserved["started_at"].is_number());

    host.snapshot("/repo", None, json!({"old.txt": "different snapshot"}));
    owner
        .begin_git_operation_call(SCOPE, "execution", &["/repo"])
        .await?;
    assert_eq!(host.state().entries.get("/repo"), Some(&reserved));

    for (execution, roots) in [
        ("uninspectable", vec!["/repo", "/missing"]),
        ("local contender", vec!["/repo"]),
        ("peer contender", vec!["/peer"]),
    ] {
        let result = owner
            .begin_git_operation_call(SCOPE, execution, &roots)
            .await;
        assert!(
            matches!(result, Err(GitOperationError::Refused(_))),
            "{execution}: {result:?}"
        );
        let state = host.state();
        assert_eq!(state.entries.len(), 1, "{execution}");
        assert_eq!(state.entries.get("/repo"), Some(&reserved), "{execution}");
    }

    let previous =
        json!({"call_id": "prior", "identity": "merge-2", "started_at": 42, "hashes": {}});
    host.state()
        .entries
        .insert("/continued".into(), previous.clone());
    host.snapshot("/continued", Some("merge-2"), json!({}));
    owner
        .begin_git_operation_call(SCOPE, "continuation", &["/continued"])
        .await?;
    assert_eq!(
        host.state().entries.get("/continued"),
        Some(&json!({
            "call_id": "continuation", "pending": true, "started_at": 42, "before": "merge-2",
            "before_hashes": {}, "continuing": true, "previous": previous,
        })),
    );
    owner.begin_git_operation_call(SCOPE, "empty", &[]).await?;
    Ok(())
}

#[tokio::test]
async fn cancel_restores_only_the_rejected_executions_reservations() -> Result<(), GitOperationError>
{
    let previous = json!({"call_id": "previous", "identity": "merge-1", "started_at": 42, "hashes": {"old": "a"}});
    let unrelated = json!({"call_id": "other", "pending": true});
    let terminal = json!({"call_id": "rejected", "identity": "terminal"});
    let host = Host::with_entries(json!({
        "/continued": {"call_id": "rejected", "pending": true, "previous": previous},
        "/new": {"call_id": "rejected", "pending": true, "previous": null},
        "/unrelated": unrelated,
        "/terminal": terminal,
    }));
    let owner = GitOperationOwnership::new(&host);
    owner.cancel_git_operation_call(SCOPE, "rejected").await?;

    assert_eq!(host.state().entries.get("/continued"), Some(&previous));
    assert!(!host.state().entries.contains_key("/new"));
    assert_eq!(host.state().entries.get("/unrelated"), Some(&unrelated));
    assert_eq!(host.state().entries.get("/terminal"), Some(&terminal));
    Ok(())
}

#[tokio::test]
async fn defer_keeps_pending_and_attaches_only_the_matching_receipt()
-> Result<(), GitOperationError> {
    let pending = json!({"call_id": "execution", "pending": true});
    let terminal = json!({"call_id": "execution", "identity": "merge-1"});
    let host = Host::with_entries(json!({"/pending": pending, "/terminal": terminal}));
    let owner = GitOperationOwnership::new(&host);
    let receipt = BackgroundReceipt {
        job_id: Some("job-1".into()),
        output_path: Some("/transcript/jobs/job-1.output".into()),
    };
    let tree = json!({"root_pid": 17, "children": [18, 19]});
    let tree_map = tree.as_object().expect("fixture job tree");
    owner
        .defer_git_operation_call(SCOPE, "wrong", &receipt, Some(tree_map))
        .await?;
    assert_eq!(host.state().entries.get("/pending"), Some(&pending));

    owner
        .defer_git_operation_call(SCOPE, "execution", &receipt, Some(tree_map))
        .await?;
    assert_eq!(
        host.state().entries.get("/pending"),
        Some(&json!({
            "call_id": "execution", "pending": true,
            "job_id": "job-1", "output_path": "/transcript/jobs/job-1.output", "job_tree": tree,
        })),
    );
    assert_eq!(host.state().entries.get("/terminal"), Some(&terminal));

    let unnamed = BackgroundReceipt {
        job_id: None,
        output_path: None,
    };
    owner
        .defer_git_operation_call(SCOPE, "execution", &unnamed, None)
        .await?;
    assert_eq!(
        host.state().entries.get("/pending"),
        Some(
            &json!({"call_id": "execution", "pending": true, "job_id": null, "output_path": null, "job_tree": null})
        ),
    );
    Ok(())
}

#[tokio::test]
async fn finish_binds_conflict_state_without_adopting_existing_dirt()
-> Result<(), GitOperationError> {
    let host = Host::with_entries(json!({
        "/conflict": {
            "call_id": "execution", "pending": true, "before": null, "started_at": 15,
            "before_hashes": {"unproven": "same", "touched": "old"},
        },
        "/continued": {
            "call_id": "execution", "pending": true, "before": "rebase", "started_at": 20,
            "before_hashes": {"known": "kept", "foreign": "newer"}, "continuing": true,
            "previous": {"hashes": {"known": "kept", "foreign": "older"}},
        },
    }));
    host.snapshot(
        "/conflict",
        Some("merge"),
        json!({"unproven": "same", "touched": "new", "removed": null}),
    );
    host.snapshot(
        "/continued",
        Some("rebase"),
        json!({"known": "kept", "foreign": "newer"}),
    );

    GitOperationOwnership::new(&host)
        .finish_git_operation_call(SCOPE, "execution")
        .await?;

    assert_eq!(
        host.state().entries.get("/conflict"),
        Some(
            &json!({"call_id": "execution", "identity": "merge", "started_at": 15, "hashes": {"touched": "new", "removed": null}})
        ),
    );
    assert_eq!(
        host.state().entries.get("/continued"),
        Some(
            &json!({"call_id": "execution", "identity": "rebase", "started_at": 20, "hashes": {"known": "kept"}})
        ),
    );
    Ok(())
}

#[tokio::test]
async fn finish_clears_unproved_entries_and_preserves_a_concurrent_replacement()
-> Result<(), GitOperationError> {
    let replacement = json!({"call_id": "newer", "pending": true, "before": "merge"});
    let host = Host::with_entries(json!({
        "/vanished": {"call_id": "execution", "pending": true, "before": null},
        "/unreadable": {"call_id": "execution", "pending": true, "before": null},
        "/foreign": {"call_id": "execution", "pending": true, "before": "older"},
        "/replacement": {"call_id": "execution", "pending": true, "before": null},
    }));
    host.state()
        .identities
        .insert("/unreadable".into(), Some("merge".into()));
    host.snapshot("/foreign", Some("foreign"), json!({}));
    host.snapshot("/replacement", Some("merge"), json!({"new": "digest"}));
    host.state().replace_during_digest = Some(("/replacement".into(), replacement.clone()));

    GitOperationOwnership::new(&host)
        .finish_git_operation_call(SCOPE, "execution")
        .await?;

    assert_eq!(
        host.state().entries.len(),
        1,
        "unproved entries are removed"
    );
    assert_eq!(host.state().entries.get("/replacement"), Some(&replacement));
    Ok(())
}

/// A capture of a pool that is never connected: what the request's scope carries.
fn request_capture() -> gobby_core::postgres_pool::FenceCapture {
    use gobby_core::postgres_pool::{Pool, PoolSettings};
    Pool::build(
        "postgresql://gobby_test:gobby_test@127.0.0.1:1/gobby_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-rollback-capture".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("an unconnected pool")
    .with_fence(gobby_core::write_fence::WriteFence::new(
        "rollbackfence001",
        1,
    ))
    .capture_fence()
}

/// RED 5163 F17: the reservation rollback writes to the hub, so it keeps the write fence of the
/// request that published the reservation, whether it is awaited after a refusal or started
/// from `Drop` when the delivery expires. FAILS at RED: both run on a bare spawn.
#[tokio::test]
async fn reservation_rollback_keeps_the_requests_write_fence() -> Result<(), GitOperationError> {
    let capture = request_capture();

    // Awaited: a peer owns the root, so begin refuses and rolls its reservation back.
    let refused = Host::default();
    refused.snapshot("/peer", Some("merge-1"), json!({}));
    refused.state().peer = Some("/peer".into());
    let owner = GitOperationOwnership::new(&refused);
    let result = capture
        .clone()
        .scope(owner.begin_git_operation_call(SCOPE, "peer contender", &["/peer"]))
        .await;
    assert!(
        matches!(result, Err(GitOperationError::Refused(_))),
        "{result:?}"
    );

    // From `Drop`: the delivery expires during the peer read.
    let previous =
        json!({"call_id": "prior", "identity": "merge-1", "started_at": 42, "hashes": {}});
    let expired = Host::with_entries(json!({"/repo": previous}));
    expired.snapshot("/repo", Some("merge-1"), json!({}));
    expired.state().stall_peer = true;
    let owner = GitOperationOwnership::new(&expired);
    let result = capture
        .scope(tokio::time::timeout(
            Duration::from_millis(10),
            owner.begin_git_operation_call(SCOPE, "expired", &["/repo"]),
        ))
        .await;
    assert!(result.is_err(), "delivery expires during the peer read");
    tokio::time::timeout(Duration::from_secs(1), expired.rolled_back.notified())
        .await
        .expect("the dropped rollback runs");

    let carried = |host: &Host| host.carried.lock().expect("lock carried").clone();
    assert_eq!(
        carried(&refused),
        [true],
        "the awaited rollback keeps the fence"
    );
    assert_eq!(
        carried(&expired),
        [true],
        "the dropped rollback keeps the fence"
    );
    Ok(())
}

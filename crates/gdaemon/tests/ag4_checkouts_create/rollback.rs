//! A failure after Git created the checkout rolls back only what this call made: the
//! worktree is removed with `--force`, and the branch is deleted only when this call
//! created it and its tip is still the fork commit. A pre-existing branch always survives
//! (a change from Python, whose rollback ran `branch -D` on a reused branch).

use anyhow::Result;
use serde_json::{Value, json};

use super::world::{CALLER_TIP, Call, Effect, Fixture, MarkerChange, PROJECT, Setup, git, refusal};

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_lease_refuses_insert_after_git_creation() -> Result<()> {
    use crate::ag4_checkouts_fence::{arm, rotate};
    use std::{os::unix::fs::PermissionsExt, time::Duration};
    let fixture = Fixture::open_default().await?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    let hook = fixture.repo.join(".git/hooks/post-checkout");
    let checkout = fixture.default_path("seat");
    std::fs::write(
        &hook,
        "#!/bin/sh\ntouch started\nfor i in $(seq 1 300); do test -e release && exit 0; sleep 0.05; done\nexit 1\n",
    )?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
    let arguments = json!({"branch_name": "seat"});
    let _release = crate::ag4_checkouts_fence::Release(checkout.join("release"));
    let (reply, rotated) = tokio::join!(fixture.create(&arguments), async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !checkout.join("started").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        let result = rotate(&owner).await;
        std::fs::write(checkout.join("release"), b"")?;
        result
    });
    rotated?;
    assert_eq!(fixture.created_id().await?, None, "{reply}");
    assert_eq!(
        reply["result"]["error_code"], "storage_create_failed",
        "{reply}"
    );
    assert!(!checkout.exists());
    assert!(fixture.calls().is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_lease_refuses_discard_after_marker_failure() -> Result<()> {
    let fixture = Fixture::open(Setup {
        marker: Effect::Fail("disk full"),
        ..Setup::default()
    })
    .await?;
    let owner = crate::ag4_checkouts_fence::arm(&fixture._database, &fixture.pool).await?;
    fixture.change_at_marker(MarkerChange::Rotate(owner));
    let reply = fixture.create(&json!({"branch_name": "seat"})).await;
    assert_eq!(
        reply,
        refusal(
            "Failed to write isolation marker: disk full",
            "isolation_marker_failed"
        )
    );
    assert_eq!(fixture.calls().len(), 1);
    assert!(fixture.created_id().await?.is_some(), "{reply}");
    assert!(!fixture.default_path("seat").exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_lease_refuses_discard_of_replaced_row() -> Result<()> {
    let fixture = Fixture::open(Setup {
        marker: Effect::Fail("disk full"),
        ..Setup::default()
    })
    .await?;
    fixture.change_at_marker(MarkerChange::Replace(fixture.pool.clone()));
    let reply = fixture.create(&json!({"branch_name": "seat"})).await;
    assert_eq!(reply["result"]["success"], false);
    assert!(fixture.created_id().await?.is_some(), "{reply}");
    assert!(fixture.default_path("seat").exists());
    assert!(fixture.branch_tip("seat")?.is_some());
    Ok(())
}

/// A failing marker or pin on a new branch leaves no branch, checkout or row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_failure_on_a_new_branch_removes_branch_and_checkout() -> Result<()> {
    let marker_fails = Setup {
        marker: Effect::Fail("disk full"),
        ..Setup::default()
    };
    let pin_fails = Setup {
        pin: Effect::Fail("index offline"),
        ..Setup::default()
    };
    for (setup, error, code, pinned) in [
        (
            marker_fails,
            "Failed to write isolation marker: disk full",
            "isolation_marker_failed",
            false,
        ),
        (
            pin_fails,
            "Failed to pin code index: index offline",
            "code_index_pin_failed",
            true,
        ),
    ] {
        let fixture = Fixture::open(setup).await?;
        let before = fixture.snapshot().await?;
        let answer = fixture.create(&json!({"branch_name": "seat"})).await;
        assert_eq!(answer, refusal(error, code));
        let checkout = fixture.default_path("seat");
        let mut expected = vec![Call::Marker {
            project: PROJECT,
            source: fixture.repo.clone(),
            checkout: checkout.clone(),
            base_commit: CALLER_TIP.into(),
        }];
        if pinned {
            expected.push(Call::Pin {
                checkout: checkout.clone(),
            });
        }
        assert_eq!(fixture.calls(), expected, "{code}");
        assert_eq!(fixture.branch_tip("seat")?, None, "{code}");
        assert!(!checkout.exists(), "{code}");
        assert_eq!(fixture.snapshot().await?, before, "{code}");
    }
    Ok(())
}

/// A branch that existed before the call survives a late failure at its tip, whether the
/// call reused it with `create_branch=false` or found it at the fork commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_failure_keeps_a_reused_pre_existing_branch() -> Result<()> {
    for arguments in [
        json!({"branch_name": "reused", "create_branch": false}),
        json!({"branch_name": "reused"}),
    ] {
        let fixture = Fixture::open(Setup {
            marker: Effect::Fail("disk full"),
            ..Setup::default()
        })
        .await?;
        tokio::task::block_in_place(|| git(&fixture.repo, &["branch", "reused", "caller"]))?;
        let before = fixture.snapshot().await?;
        let answer = fixture.create(&arguments).await;
        assert_eq!(
            answer,
            refusal(
                "Failed to write isolation marker: disk full",
                "isolation_marker_failed"
            ),
            "{arguments}"
        );
        assert_eq!(fixture.calls().len(), 1, "{arguments}: the marker ran");
        assert_eq!(
            fixture.branch_tip("reused")?.as_deref(),
            Some(CALLER_TIP),
            "{arguments}"
        );
        assert!(!fixture.default_path("reused").exists(), "{arguments}");
        assert_eq!(fixture.snapshot().await?, before, "{arguments}");
    }
    Ok(())
}

/// A new branch whose tip moved after the fork (the marker committed in the checkout,
/// then failed) is someone's work: the checkout goes, the branch stays at its new tip.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_failure_keeps_a_new_branch_whose_tip_moved() -> Result<()> {
    let fixture = Fixture::open(Setup {
        marker: Effect::CommitThenFail("disk full"),
        ..Setup::default()
    })
    .await?;
    let (_, rows_before) = fixture.snapshot().await?;
    let answer = fixture.create(&json!({"branch_name": "seat"})).await;
    assert_eq!(
        answer,
        refusal(
            "Failed to write isolation marker: disk full",
            "isolation_marker_failed"
        )
    );
    let tip = fixture.branch_tip("seat")?;
    assert!(
        tip.as_deref().is_some_and(|tip| tip != CALLER_TIP),
        "the moved branch survives: {tip:?}"
    );
    let parent = tokio::task::block_in_place(|| git(&fixture.repo, &["rev-parse", "seat^"]))?;
    assert_eq!(parent.trim(), CALLER_TIP);
    assert!(!fixture.default_path("seat").exists());
    let state: Value = tokio::task::block_in_place(|| fixture.git_state())?;
    assert_eq!(
        state["source"]["worktrees"],
        json!([{
            "path": "gobby/worktrees/synthetic-launch-project/existing-worktree",
            "branch": "refs/heads/existing-worktree",
        }]),
        "the checkout is unregistered"
    );
    assert_eq!(fixture.rows().await?, rows_before);
    Ok(())
}

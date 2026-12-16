//! Persistence and history contracts for the private auto-link service.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::daemon_git::{DaemonGit, GitOutcome, SpawnFailure};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use serde_json::{Value, json};
use tokio_postgres::Client;

use super::{
    Ancestry, ancestry, auto_link_authorized, link_authorized, persist_admitted_link,
    persist_admitted_unlink, unlink_authorized,
};
use crate::commits::CommitError;
use crate::commits::authority::task_commit::{AuthorizedTaskCommit, COMMIT_SHA, UNLINK_REASON};
use crate::commits::authority::{
    AuthorizedAutoLink, AuthorizedTask, ClaimActor, TASK_CLAIM_CONFLICT,
};
use crate::commits::test_support::{CHILD, FOREIGN, PROJECT, ROOT, with_database_url};
use crate::diff::net_patch::{NetCommitPaths, collect_net_commit_paths};

const FENCE: &str = "commit-service-fixture";
const UNLINK_ACTOR: &str = "40000000-0000-4000-8000-000000000001";
const MACHINE: &str = "30000000-0000-4000-8000-000000000001";
const OTHER_SESSION: &str = "40000000-0000-4000-8000-000000000002";

fn with_service(test: impl AsyncFnOnce(Client, Pool) -> Result<()>) -> Result<()> {
    with_database_url(async move |client, url| {
        client.execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')", &[&FENCE],
        ).await?;
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-task-commit-service-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(FENCE, 1));
        test(client, pool).await
    })
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "gtasks-commit-service-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir(&path)?;
        Ok(Self(path.canonicalize()?))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Repo {
    scratch: Scratch,
    cwd: PathBuf,
}

impl Repo {
    fn new() -> Result<Self> {
        let scratch = Scratch::new()?;
        let cwd = scratch.0.join("repo");
        std::fs::create_dir(&cwd)?;
        std::fs::write(scratch.0.join("gitconfig"), "")?;
        let repo = Self { scratch, cwd };
        repo.git(&["init", "-q", "-b", "trunk"], None)?;
        repo.git(&["config", "core.abbrev", "7"], None)?;
        Ok(repo)
    }

    fn environment(&self) -> Vec<(String, String)> {
        vec![
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            (
                "GIT_CONFIG_GLOBAL".into(),
                self.scratch.0.join("gitconfig").display().to_string(),
            ),
            ("HOME".into(), self.scratch.0.display().to_string()),
            ("GIT_AUTHOR_NAME".into(), "Fixture".into()),
            ("GIT_AUTHOR_EMAIL".into(), "fixture@example.invalid".into()),
            ("GIT_COMMITTER_NAME".into(), "Fixture".into()),
            (
                "GIT_COMMITTER_EMAIL".into(),
                "fixture@example.invalid".into(),
            ),
        ]
    }

    fn git(&self, args: &[&str], date: Option<&str>) -> Result<String> {
        let mut command = Command::new("/usr/bin/git");
        command
            .args(args)
            .current_dir(&self.cwd)
            .env_clear()
            .envs(self.environment());
        if let Some(date) = date {
            command
                .env("GIT_AUTHOR_DATE", date)
                .env("GIT_COMMITTER_DATE", date);
        }
        let output = command.output().context("fixture git")?;
        ensure!(
            output.status.success(),
            "fixture git failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn commit(&self, subject: &str, date: &str) -> Result<String> {
        self.git(
            &["commit", "-q", "--allow-empty", "-m", subject],
            Some(date),
        )?;
        self.git(&["rev-parse", "--short", "HEAD"], None)
    }

    fn backend(&self) -> DaemonGit {
        DaemonGit::with_environment(self.environment())
    }

    fn admitted(&self) -> AuthorizedAutoLink {
        AuthorizedAutoLink {
            project_id: PROJECT.into(),
            project_name: "seed-primary".into(),
            task: None,
            cwd: self.cwd.clone(),
            claim_actor: ClaimActor::DaemonLane,
        }
    }
}

async fn links(client: &Client, task: &str) -> Result<Value> {
    Ok(client
        .query_one(
            "SELECT COALESCE(commits, '[]'::jsonb) FROM tasks WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?
        .try_get(0)?)
}

#[test]
fn auto_link_scan_matches_python_rows_and_rerun() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        let first = repo.commit("[seed-primary-#1] one", "2026-01-01T00:00:00Z")?;
        let second = repo.commit(
            "[seed-primary-#2] [seed-primary-#99] two",
            "2026-01-02T00:00:00Z",
        )?;
        repo.commit("[seed-other-#1] other project", "2026-01-03T00:00:00Z")?;
        let fourth = repo.commit("[seed-primary-#1] four", "2026-01-04T00:00:00Z")?;
        let admission = repo.admitted();
        let git = repo.backend();
        let result = auto_link_authorized(&pool, &admission, None, &git).await?;
        assert_eq!(
            serde_json::to_value(&result)?,
            json!({
                "linked_tasks": {"#1": [&first, &fourth], "#2": [&second]},
                "total_linked": 3, "skipped": 1, "skipped_refs": {"#99": [&second]},
            })
        );
        assert_eq!(links(&client, ROOT).await?, json!([&first, &fourth]));
        assert_eq!(links(&client, CHILD).await?, json!([&second]));
        assert_eq!(links(&client, FOREIGN).await?, json!([]));

        let repeated = auto_link_authorized(&pool, &admission, None, &git).await?;
        assert_eq!(
            serde_json::to_value(&repeated)?,
            json!({
                "linked_tasks": {}, "total_linked": 0, "skipped": 4,
                "skipped_refs": {"#99": [&second]},
            })
        );
        assert_eq!(links(&client, ROOT).await?, json!([first, fourth]));
        Ok(())
    })
}

#[test]
fn auto_link_filtered_history_keeps_existing_tip() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        let older = repo.commit(
            "[seed-primary-#1] [seed-primary-#2] [seed-primary-#99]",
            "2026-01-01T00:00:00Z",
        )?;
        let tip = repo.commit("[seed-primary-#1] tip", "2026-01-02T00:00:00Z")?;
        let previous = json!([&tip]);
        client
            .execute(
                "UPDATE tasks SET commits=$2 WHERE id=$1::text::uuid",
                &[&ROOT, &previous],
            )
            .await?;
        let mut admission = repo.admitted();
        admission.task = Some(AuthorizedTask {
            id: ROOT.into(),
            display_ref: "#1".into(),
            accepted_refs: BTreeSet::from([ROOT.into(), "#1".into(), "1".into()]),
        });
        admission.claim_actor = ClaimActor::Operator;
        let result = auto_link_authorized(&pool, &admission, None, &repo.backend()).await?;
        assert_eq!(
            serde_json::to_value(&result)?,
            json!({
                "linked_tasks": {"#1": [&older]}, "total_linked": 1, "skipped": 2,
                "skipped_refs": {"#99": [&older]},
            })
        );
        assert_eq!(links(&client, ROOT).await?, json!([older, tip]));
        assert_eq!(links(&client, CHILD).await?, json!([]));
        Ok(())
    })
}

#[test]
fn auto_link_since_restricts_history() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        repo.commit("[seed-primary-#1] before", "2026-01-01T00:00:00Z")?;
        let after = repo.commit("[seed-primary-#2] after", "2026-01-03T00:00:00Z")?;
        let result = auto_link_authorized(
            &pool,
            &repo.admitted(),
            Some("2026-01-02T00:00:00Z"),
            &repo.backend(),
        )
        .await?;
        assert_eq!(result.total_linked, 1);
        assert_eq!(result.skipped, 0);
        assert_eq!(links(&client, ROOT).await?, json!([]));
        assert_eq!(links(&client, CHILD).await?, json!([after]));
        Ok(())
    })
}

#[test]
fn auto_link_resolves_decimal_task_numbers() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        let sha = repo.commit(
            "[seed-primary-#١] [seed-primary-#0] decimal references",
            "2026-01-01T00:00:00Z",
        )?;
        let result = auto_link_authorized(&pool, &repo.admitted(), None, &repo.backend()).await?;
        assert_eq!(
            serde_json::to_value(&result)?,
            json!({
                "linked_tasks": {"#١": [&sha]}, "total_linked": 1,
                "skipped": 1, "skipped_refs": {"#0": [&sha]},
            })
        );
        assert_eq!(links(&client, ROOT).await?, json!([sha]));
        Ok(())
    })
}

#[test]
fn link_storage_inserts_and_coalesces_sha_prefixes() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        let sha = repo.commit("ordinary link", "2026-01-01T00:00:00Z")?;
        let git = repo.backend();
        let result = pool
            .transaction(None, async |tx| {
                persist_admitted_link(tx, ROOT, &sha, false, &repo.cwd, &git).await
            })
            .await?;
        assert_eq!(links(&client, ROOT).await?, json!([&sha]));
        assert_eq!(
            result,
            json!({"task_id": ROOT, "commits": [&sha], "declared_candidate": null})
        );

        let full = repo.git(&["rev-parse", "HEAD"], None)?;
        client
            .execute(
                "UPDATE tasks SET commits = $2, updated_at = '2026-01-01T00:00:00Z'
                 WHERE id = $1::text::uuid",
                &[&ROOT, &json!([&full])],
            )
            .await?;
        let duplicate = pool
            .transaction(None, async |tx| {
                persist_admitted_link(tx, ROOT, &sha, false, &repo.cwd, &git).await
            })
            .await?;
        assert_eq!(
            duplicate,
            json!({"task_id": ROOT, "commits": [&full], "declared_candidate": null})
        );
        let unchanged: bool = client
            .query_one(
                "SELECT updated_at = '2026-01-01T00:00:00Z' FROM tasks WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?
            .try_get(0)?;
        assert!(unchanged);
        Ok(())
    })
}

#[test]
fn link_storage_keeps_the_tip_and_appends_a_descendant_candidate() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        let ancestor = repo.commit("ancestor", "2026-01-01T00:00:00Z")?;
        let tip = repo.commit("tip", "2026-01-02T00:00:00Z")?;
        let candidate = repo.commit("candidate", "2026-01-03T00:00:00Z")?;
        let git = repo.backend();
        client
            .execute(
                "UPDATE tasks SET commits = $2 WHERE id = $1::text::uuid",
                &[&ROOT, &json!([&tip])],
            )
            .await?;
        pool.transaction(None, async |tx| {
            persist_admitted_link(tx, ROOT, &ancestor, false, &repo.cwd, &git).await
        })
        .await?;
        assert_eq!(links(&client, ROOT).await?, json!([&ancestor, &tip]));

        let result = pool
            .transaction(None, async |tx| {
                persist_admitted_link(tx, ROOT, &candidate, true, &repo.cwd, &git).await
            })
            .await?;
        assert_eq!(
            links(&client, ROOT).await?,
            json!([&ancestor, &tip, &candidate])
        );
        assert_eq!(
            result,
            json!({
                "task_id": ROOT, "commits": [&ancestor, &tip, &candidate],
                "declared_candidate": &candidate,
            })
        );
        Ok(())
    })
}

#[test]
fn link_storage_stably_moves_legacy_tip_forms_after_an_existing_ancestor() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        let ancestor = repo.commit("ancestor", "2026-01-01T00:00:00Z")?;
        let tip = repo.commit("tip", "2026-01-02T00:00:00Z")?;
        let full_tip = repo.git(&["rev-parse", "HEAD"], None)?;
        let git = repo.backend();
        client
            .execute(
                "UPDATE tasks SET commits = $2 WHERE id = $1::text::uuid",
                &[&ROOT, &json!([&tip, &ancestor, &full_tip])],
            )
            .await?;

        let expected = json!([&ancestor, &tip, &full_tip]);
        let result = pool
            .transaction(None, async |tx| {
                persist_admitted_link(tx, ROOT, &ancestor, false, &repo.cwd, &git).await
            })
            .await?;
        assert_eq!(links(&client, ROOT).await?, expected);
        assert_eq!(
            result,
            json!({"task_id": ROOT, "commits": expected, "declared_candidate": null})
        );

        client
            .execute(
                "UPDATE tasks SET updated_at = '2026-01-01T00:00:00Z' WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?;
        let rerun = pool
            .transaction(None, async |tx| {
                persist_admitted_link(tx, ROOT, &ancestor, false, &repo.cwd, &git).await
            })
            .await?;
        assert_eq!(rerun, result);
        let unchanged: bool = client
            .query_one(
                "SELECT updated_at = '2026-01-01T00:00:00Z' FROM tasks WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?
            .try_get(0)?;
        assert!(unchanged);
        Ok(())
    })
}

#[test]
fn unlink_storage_preserves_the_order_of_remaining_links() -> Result<()> {
    with_service(async |client, pool| {
        client
            .execute(
                "UPDATE tasks SET commits = $2 WHERE id = $1::text::uuid",
                &[&ROOT, &json!(["1111111", "222222222222", "3333333"])],
            )
            .await?;
        let result = pool
            .transaction(None, async |tx| {
                persist_admitted_unlink(tx, ROOT, "2222222", "superseded", UNLINK_ACTOR).await
            })
            .await?;
        assert_eq!(links(&client, ROOT).await?, json!(["1111111", "3333333"]));
        assert_eq!(
            result,
            json!({"task_id": ROOT, "commits": ["1111111", "3333333"], "unlinked": "2222222"})
        );
        Ok(())
    })
}

#[test]
fn unlink_storage_clears_the_last_link_and_records_its_audit() -> Result<()> {
    with_service(async |client, pool| {
        client
            .execute(
                "UPDATE tasks SET commits = $2 WHERE id = $1::text::uuid",
                &[&ROOT, &json!(["1111111"])],
            )
            .await?;
        let result = pool
            .transaction(None, async |tx| {
                persist_admitted_unlink(tx, ROOT, "1111111", "replaced link", UNLINK_ACTOR).await
            })
            .await?;
        let stored: Option<Value> = client
            .query_one(
                "SELECT commits FROM tasks WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?
            .try_get(0)?;
        assert_eq!(stored, None);
        assert_eq!(
            result,
            json!({"task_id": ROOT, "commits": [], "unlinked": "1111111"})
        );
        let row = client
            .query_one(
                "SELECT from_state, reason, by_actor FROM task_lifecycle_events
                 WHERE task_id = $1::text::uuid AND to_state = 'commit:unlinked'",
                &[&ROOT],
            )
            .await?;
        assert_eq!(row.try_get::<_, &str>(0)?, "commit:linked");
        assert_eq!(
            row.try_get::<_, &str>(1)?,
            "Unlinked 1111111: replaced link"
        );
        assert_eq!(row.try_get::<_, &str>(2)?, UNLINK_ACTOR);
        Ok(())
    })
}

// --- production link/unlink binding: admitted request, one storage transaction ----------

/// The admission authorize_task_commit returns for the session caller on ROOT.
fn admitted_task(repo: &Repo) -> AuthorizedTaskCommit {
    AuthorizedTaskCommit {
        task_id: ROOT.into(),
        display_ref: "#1".into(),
        checkout: repo.cwd.clone(),
        claim_actor: ClaimActor::Caller(Some(UNLINK_ACTOR.into())),
        session: Some(UNLINK_ACTOR.into()),
    }
}

/// A refusal as its code and message; any other error as its display text.
fn outcome(result: Result<Value, CommitError>) -> Result<Value, (&'static str, String)> {
    result.map_err(|error| match error {
        CommitError::Refused { code, message, .. } => (code, message),
        other => ("", other.to_string()),
    })
}

async fn unlink_events(client: &Client) -> Result<i64> {
    Ok(client
        .query_one(
            "SELECT count(*) FROM task_lifecycle_events
             WHERE task_id = $1::text::uuid AND to_state = 'commit:unlinked'",
            &[&ROOT],
        )
        .await?
        .try_get(0)?)
}

#[test]
fn link_binding_stores_the_canonical_short_sha() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        let sha = repo.commit("bound link", "2026-01-01T00:00:00Z")?;
        let full = repo.git(&["rev-parse", "HEAD"], None)?;
        let task = admitted_task(&repo);
        let result = link_authorized(&pool, &task, MACHINE, &full, false, &repo.backend()).await;
        assert_eq!(
            outcome(result),
            Ok(json!({"task_id": ROOT, "commits": [&sha], "declared_candidate": null}))
        );
        assert_eq!(links(&client, ROOT).await?, json!([&sha]));
        Ok(())
    })
}

#[test]
fn link_binding_declares_an_unlanded_candidate_after_its_ancestor() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        let ancestor = repo.commit("ancestor", "2026-01-01T00:00:00Z")?;
        let candidate = repo.commit("candidate", "2026-01-02T00:00:00Z")?;
        client
            .execute(
                "UPDATE tasks SET commits = $2 WHERE id = $1::text::uuid",
                &[&ROOT, &json!([&ancestor])],
            )
            .await?;
        let task = admitted_task(&repo);
        let result =
            link_authorized(&pool, &task, MACHINE, &candidate, true, &repo.backend()).await;
        assert_eq!(
            outcome(result),
            Ok(json!({
                "task_id": ROOT, "commits": [&ancestor, &candidate],
                "declared_candidate": &candidate,
            }))
        );
        assert_eq!(links(&client, ROOT).await?, json!([&ancestor, &candidate]));
        Ok(())
    })
}

#[test]
fn link_binding_stores_an_explicit_merge_after_its_linked_feature() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        repo.commit("base", "2026-01-01T00:00:00Z")?;
        repo.git(&["checkout", "-qb", "feature"], None)?;
        std::fs::write(repo.cwd.join("feature.txt"), "feature\n")?;
        repo.git(&["add", "--", "feature.txt"], None)?;
        let feature = repo.commit("feature", "2026-01-02T00:00:00Z")?;
        repo.git(&["checkout", "-q", "trunk"], None)?;
        repo.git(
            &["merge", "-q", "--no-ff", "-m", "merge feature", "feature"],
            Some("2026-01-03T00:00:00Z"),
        )?;
        let merge = repo.git(&["rev-parse", "--short", "HEAD"], None)?;

        let task = admitted_task(&repo);
        let git = repo.backend();
        link_authorized(&pool, &task, MACHINE, &feature, false, &git).await?;
        let result = link_authorized(&pool, &task, MACHINE, &merge, false, &git).await;
        assert_eq!(
            outcome(result),
            Ok(json!({
                "task_id": ROOT, "commits": [&feature, &merge],
                "declared_candidate": null,
            }))
        );
        assert_eq!(links(&client, ROOT).await?, json!([&feature, &merge]));
        Ok(())
    })
}

#[test]
fn link_binding_refuses_an_unresolved_sha_and_stores_nothing() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        repo.commit("present", "2026-01-01T00:00:00Z")?;
        let task = admitted_task(&repo);
        let result =
            link_authorized(&pool, &task, MACHINE, "deadbeef", false, &repo.backend()).await;
        assert_eq!(
            outcome(result),
            Err((
                COMMIT_SHA,
                "Invalid or unresolved commit SHA: deadbeef".to_owned()
            ))
        );
        assert_eq!(links(&client, ROOT).await?, json!([]));
        Ok(())
    })
}

#[tokio::test]
async fn net_patch_replays_in_topological_order_and_omits_undelivered_links() -> Result<()> {
    let repo = Repo::new()?;
    std::fs::write(repo.cwd.join("restored.txt"), "base\n")?;
    std::fs::write(repo.cwd.join("removed.txt"), "base\n")?;
    repo.git(&["add", "--all"], None)?;
    repo.commit("base", "2026-01-01T00:00:00Z")?;

    repo.git(&["checkout", "-qb", "original"], None)?;
    std::fs::write(repo.cwd.join("undelivered.txt"), "original\n")?;
    repo.git(&["add", "--all"], None)?;
    let original = repo.commit("original", "2026-01-02T00:00:00Z")?;
    repo.git(&["checkout", "-q", "trunk"], None)?;
    std::fs::write(repo.cwd.join("restored.txt"), "temporary\n")?;
    repo.git(&["add", "--all"], None)?;
    let change = repo.commit("change", "2026-01-02T00:00:00Z")?;
    std::fs::write(repo.cwd.join("restored.txt"), "base\n")?;
    std::fs::remove_file(repo.cwd.join("removed.txt"))?;
    repo.git(&["add", "--all"], None)?;
    let candidate = repo.commit("restore and delete", "2026-01-02T00:00:00Z")?;

    let links = [candidate.clone(), original.clone(), change];
    let net = collect_net_commit_paths(&repo.backend(), &repo.cwd, &links, Some(&candidate))
        .await
        .expect("linked commits and candidate are locally available");
    assert_eq!(
        net,
        NetCommitPaths {
            changed: BTreeSet::from(["removed.txt".into()]),
            deleted: BTreeSet::from(["removed.txt".into()]),
            undelivered: vec![original],
        }
    );
    Ok(())
}

#[tokio::test]
async fn net_patch_excludes_clean_sync_changes_against_the_full_linked_set() -> Result<()> {
    let repo = Repo::new()?;
    repo.commit("base", "2026-01-01T00:00:00Z")?;
    repo.git(&["checkout", "-qb", "feature"], None)?;
    std::fs::write(repo.cwd.join("feature.txt"), "feature\n")?;
    repo.git(&["add", "--all"], None)?;
    let feature = repo.commit("feature", "2026-01-02T00:00:00Z")?;
    repo.git(&["checkout", "-q", "trunk"], None)?;
    std::fs::write(repo.cwd.join("foreign.txt"), "integration\n")?;
    repo.git(&["add", "--all"], None)?;
    repo.commit("integration", "2026-01-03T00:00:00Z")?;
    repo.git(&["checkout", "-q", "feature"], None)?;
    repo.git(
        &["merge", "-q", "--no-ff", "-m", "sync trunk", "trunk"],
        Some("2026-01-04T00:00:00Z"),
    )?;
    let sync = repo.git(&["rev-parse", "--short", "HEAD"], None)?;

    let net = collect_net_commit_paths(&repo.backend(), &repo.cwd, &[feature, sync], None)
        .await
        .expect("clean sync merge has an empty authored patch");
    assert_eq!(
        net,
        NetCommitPaths {
            changed: BTreeSet::from(["feature.txt".into()]),
            ..NetCommitPaths::default()
        }
    );
    Ok(())
}

#[tokio::test]
async fn net_patch_landing_merge_includes_its_second_parent_delivery_once() -> Result<()> {
    let repo = Repo::new()?;
    repo.commit("base", "2026-01-01T00:00:00Z")?;
    repo.git(&["checkout", "-qb", "feature"], None)?;
    std::fs::write(repo.cwd.join("feature.txt"), "feature\n")?;
    repo.git(&["add", "--all"], None)?;
    let feature = repo.commit("feature", "2026-01-02T00:00:00Z")?;
    repo.git(&["checkout", "-q", "trunk"], None)?;
    std::fs::write(repo.cwd.join("foreign.txt"), "integration\n")?;
    repo.git(&["add", "--all"], None)?;
    repo.commit("integration", "2026-01-03T00:00:00Z")?;
    repo.git(
        &["merge", "-q", "--no-ff", "-m", "land feature", "feature"],
        Some("2026-01-04T00:00:00Z"),
    )?;
    let landing = repo.git(&["rev-parse", "--short", "HEAD"], None)?;

    let net = collect_net_commit_paths(&repo.backend(), &repo.cwd, &[feature, landing], None)
        .await
        .expect("landing merge delivers the linked feature");
    assert_eq!(
        net,
        NetCommitPaths {
            changed: BTreeSet::from(["feature.txt".into()]),
            ..NetCommitPaths::default()
        }
    );
    Ok(())
}

#[cfg(unix)]
async fn commit_tree_with_raw_paths(repo: &Repo, parent: &str, paths: &[&[u8]]) -> Result<String> {
    use gobby_core::daemon_git::{GitOutcome, GitRequest};

    // The worktree volume need not accept the filenames that a Git object can hold.
    let blob = repo.git(&["hash-object", "-w", "/dev/null"], None)?;
    let header = format!("100644 blob {blob}\t");
    let mut entries = Vec::new();
    for path in paths {
        entries.extend_from_slice(header.as_bytes());
        entries.extend_from_slice(path);
        entries.push(0);
    }
    let request =
        GitRequest::new(&repo.cwd, ["mktree", "-z"], Duration::from_secs(5)).with_stdin(entries);
    let GitOutcome::Exited {
        code: 0, stdout, ..
    } = repo.backend().run(request).await
    else {
        anyhow::bail!("could not create a Git tree with literal fixture paths");
    };
    let tree = String::from_utf8(stdout)?;
    repo.git(
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            parent,
            "-m",
            "literal path fixture",
        ],
        Some("2026-01-02T00:00:00Z"),
    )
}

#[cfg(unix)]
#[tokio::test]
async fn net_patch_unix_distinguishes_a_deleted_path_from_a_raw_tree_entry() -> Result<()> {
    let repo = Repo::new()?;
    let root = repo.commit("root", "2026-01-01T00:00:00Z")?;
    let deleted = "name-\u{fffd}";
    let unrelated = b"name-\xff";
    let base = commit_tree_with_raw_paths(&repo, &root, &[deleted.as_bytes(), unrelated]).await?;
    let candidate = commit_tree_with_raw_paths(&repo, &base, &[unrelated]).await?;

    let net = collect_net_commit_paths(
        &repo.backend(),
        &repo.cwd,
        std::slice::from_ref(&candidate),
        Some(&candidate),
    )
    .await
    .expect("an unrelated non-UTF-8 path does not prevent proving the deletion");
    assert_eq!(
        net,
        NetCommitPaths {
            changed: BTreeSet::from([deleted.into()]),
            deleted: BTreeSet::from([deleted.into()]),
            ..NetCommitPaths::default()
        }
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn net_patch_unix_refuses_an_unrepresentable_changed_path() -> Result<()> {
    let repo = Repo::new()?;
    let base = repo.commit("base", "2026-01-01T00:00:00Z")?;
    let candidate = commit_tree_with_raw_paths(&repo, &base, &[b"raw-\xff"]).await?;

    let net = collect_net_commit_paths(
        &repo.backend(),
        &repo.cwd,
        std::slice::from_ref(&candidate),
        Some(&candidate),
    )
    .await;
    assert!(net.is_err(), "required path must be representable: {net:?}");
    Ok(())
}

#[test]
fn link_binding_rechecks_the_claim_under_the_row_lock() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        let sha = repo.commit("claimed elsewhere", "2026-01-01T00:00:00Z")?;
        // Admitted while unclaimed; another session claims ROOT before storage runs.
        let task = admitted_task(&repo);
        client
            .batch_execute(&format!(
                "WITH owner AS (
                    INSERT INTO users (id, email, name, password_hash)
                    VALUES (gen_random_uuid(), 'commit-service@example.invalid', 'service', 'unused')
                    RETURNING id
                 )
                 INSERT INTO machines (id, owner_user_id) SELECT '{MACHINE}'::uuid, id FROM owner;
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                 VALUES ('{OTHER_SESSION}', 'other', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active');
                 UPDATE tasks SET claimed_by_session_id = '{OTHER_SESSION}' WHERE id = '{ROOT}';"
            ))
            .await?;
        let result = link_authorized(&pool, &task, MACHINE, &sha, false, &repo.backend()).await;
        assert_eq!(
            outcome(result),
            Err((
                TASK_CLAIM_CONFLICT,
                format!("Cannot link_commit: task #1 is claimed by session '{OTHER_SESSION}'.")
            ))
        );
        assert_eq!(links(&client, ROOT).await?, json!([]));
        Ok(())
    })
}

#[test]
fn unlink_binding_trims_the_reason_and_audits_the_session() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        let kept = repo.commit("kept", "2026-01-01T00:00:00Z")?;
        let spare = repo.commit("spare", "2026-01-02T00:00:00Z")?;
        client
            .execute(
                "UPDATE tasks SET commits = $2 WHERE id = $1::text::uuid",
                &[&ROOT, &json!([&kept, &spare])],
            )
            .await?;
        let full = repo.git(&["rev-parse", "HEAD"], None)?;
        let task = admitted_task(&repo);
        let result =
            unlink_authorized(&pool, &task, MACHINE, &full, "  spare  ", &repo.backend()).await;
        assert_eq!(
            outcome(result),
            Ok(json!({"task_id": ROOT, "commits": [&kept], "unlinked": &spare}))
        );
        assert_eq!(links(&client, ROOT).await?, json!([&kept]));
        let row = client
            .query_one(
                "SELECT reason, by_actor FROM task_lifecycle_events
                 WHERE task_id = $1::text::uuid AND to_state = 'commit:unlinked'",
                &[&ROOT],
            )
            .await?;
        assert_eq!(
            row.try_get::<_, String>(0)?,
            format!("Unlinked {spare}: spare")
        );
        assert_eq!(row.try_get::<_, &str>(1)?, UNLINK_ACTOR);
        Ok(())
    })
}

#[test]
fn unlink_binding_refuses_a_blank_reason_and_records_nothing() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        let sha = repo.commit("linked", "2026-01-01T00:00:00Z")?;
        client
            .execute(
                "UPDATE tasks SET commits = $2 WHERE id = $1::text::uuid",
                &[&ROOT, &json!([&sha])],
            )
            .await?;
        let task = admitted_task(&repo);
        let result = unlink_authorized(&pool, &task, MACHINE, &sha, "   ", &repo.backend()).await;
        assert_eq!(
            outcome(result),
            Err((
                UNLINK_REASON,
                "A reason is required to unlink a commit.".to_owned()
            ))
        );
        assert_eq!(links(&client, ROOT).await?, json!([&sha]));
        assert_eq!(unlink_events(&client).await?, 0);
        Ok(())
    })
}

/// A commit git cannot resolve in the fixture checkout.
const UNRESOLVABLE: &str = "0123456789abcdef0123456789abcdef01234567";

#[test]
fn ancestry_separates_a_git_answer_from_no_answer() {
    let exited = |code: i32, stderr: &str| GitOutcome::Exited {
        code,
        stdout: Vec::new(),
        stderr: stderr.as_bytes().to_vec(),
    };
    assert_eq!(ancestry(exited(0, "")), Ancestry::Ancestor);
    assert_eq!(ancestry(exited(1, "")), Ancestry::NotAncestor);
    assert_eq!(
        ancestry(exited(128, "fatal: Not a valid commit name abc\n")),
        Ancestry::Unresolved("git merge-base exit 128: fatal: Not a valid commit name abc".into())
    );
    assert_eq!(
        ancestry(exited(2, "")),
        Ancestry::Unresolved("git merge-base exit 2".into())
    );
    assert_eq!(
        ancestry(exited(-9, "")),
        Ancestry::Unverified("git merge-base killed by signal 9".into())
    );
    assert_eq!(
        ancestry(GitOutcome::TimedOut {
            timeout: Duration::from_secs(30),
            stderr: String::new(),
        }),
        Ancestry::Unverified("git merge-base timed out after 30s".into())
    );
    assert_eq!(
        ancestry(GitOutcome::SpawnFailed(SpawnFailure::MissingExecutable(
            "git".into()
        ))),
        Ancestry::Unverified(
            "git could not start: [Errno 2] No such file or directory: 'git'".into()
        )
    );
}

#[test]
fn candidate_link_refuses_an_unverified_ancestry_probe_and_stores_nothing() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        let present = repo.commit("present", "2026-01-01T00:00:00Z")?;
        let git = repo.backend();
        client
            .execute(
                "UPDATE tasks SET commits = $2 WHERE id = $1::text::uuid",
                &[&ROOT, &json!([UNRESOLVABLE])],
            )
            .await?;
        let result = pool
            .transaction(None, async |tx| {
                persist_admitted_link(tx, ROOT, &present, true, &repo.cwd, &git).await
            })
            .await;
        let message = outcome(result)
            .expect_err("an unverified probe must refuse")
            .1;
        let expected = format!(
            "Could not verify that {UNRESOLVABLE} is an ancestor of {present} \
             (git merge-base exit 128: "
        );
        assert!(
            message.starts_with(&expected),
            "unexpected refusal: {message}"
        );
        assert!(message.ends_with("). Nothing was linked; retry once git can answer."));
        assert_eq!(links(&client, ROOT).await?, json!([UNRESOLVABLE]));
        Ok(())
    })
}

#[test]
fn candidate_link_still_refuses_a_linked_commit_it_does_not_descend_from() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        repo.commit("base", "2026-01-01T00:00:00Z")?;
        repo.git(&["checkout", "-qb", "side"], None)?;
        let side = repo.commit("side", "2026-01-02T00:00:00Z")?;
        repo.git(&["checkout", "-q", "trunk"], None)?;
        let candidate = repo.commit("candidate", "2026-01-03T00:00:00Z")?;
        let git = repo.backend();
        client
            .execute(
                "UPDATE tasks SET commits = $2 WHERE id = $1::text::uuid",
                &[&ROOT, &json!([&side])],
            )
            .await?;
        let result = pool
            .transaction(None, async |tx| {
                persist_admitted_link(tx, ROOT, &candidate, true, &repo.cwd, &git).await
            })
            .await;
        assert_eq!(
            outcome(result),
            Err((
                "",
                "Declared candidate must descend from every other linked commit.".to_owned()
            ))
        );
        assert_eq!(links(&client, ROOT).await?, json!([&side]));
        Ok(())
    })
}

#[test]
fn plain_link_still_appends_after_an_unresolvable_stored_tip() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        let present = repo.commit("present", "2026-01-01T00:00:00Z")?;
        let git = repo.backend();
        client
            .execute(
                "UPDATE tasks SET commits = $2 WHERE id = $1::text::uuid",
                &[&ROOT, &json!([UNRESOLVABLE])],
            )
            .await?;
        let result = pool
            .transaction(None, async |tx| {
                persist_admitted_link(tx, ROOT, &present, false, &repo.cwd, &git).await
            })
            .await;
        assert_eq!(
            outcome(result),
            Ok(json!({
                "task_id": ROOT, "commits": [UNRESOLVABLE, &present],
                "declared_candidate": null,
            }))
        );
        assert_eq!(links(&client, ROOT).await?, json!([UNRESOLVABLE, &present]));
        Ok(())
    })
}

#[test]
fn plain_link_refuses_when_git_cannot_start_and_stores_nothing() -> Result<()> {
    with_service(async |client, pool| {
        let repo = Repo::new()?;
        let earlier = repo.commit("earlier", "2026-01-01T00:00:00Z")?;
        let tip = repo.commit("tip", "2026-01-02T00:00:00Z")?;
        let git = repo.backend();
        let missing = repo.cwd.join("missing");
        client
            .execute(
                "UPDATE tasks SET commits = $2 WHERE id = $1::text::uuid",
                &[&ROOT, &json!([&tip])],
            )
            .await?;
        let result = pool
            .transaction(None, async |tx| {
                persist_admitted_link(tx, ROOT, &earlier, false, &missing, &git).await
            })
            .await;
        assert_eq!(
            outcome(result),
            Err((
                "",
                format!(
                    "Could not verify that {earlier} is an ancestor of {tip} (git could not \
                     start: [Errno 2] No such file or directory: '{}'). Nothing was linked; \
                     retry once git can answer.",
                    missing.display()
                )
            ))
        );
        assert_eq!(links(&client, ROOT).await?, json!([&tip]));
        Ok(())
    })
}

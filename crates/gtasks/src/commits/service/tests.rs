//! Persistence and history contracts for the private auto-link service.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::daemon_git::DaemonGit;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use serde_json::{Value, json};
use tokio_postgres::Client;

use super::{auto_link_authorized, persist_admitted_link, persist_admitted_unlink};
use crate::commits::authority::{AuthorizedAutoLink, AuthorizedTask, ClaimActor};
use crate::commits::test_support::{CHILD, FOREIGN, PROJECT, ROOT, with_database_url};

const FENCE: &str = "commit-service-fixture";
const UNLINK_ACTOR: &str = "40000000-0000-4000-8000-000000000001";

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

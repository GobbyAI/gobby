use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use gobby_obs::feedback::{
    FeedbackConfig, FeedbackReviewService, Reviewer, ReviewerError, ReviewerResult,
};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use crate::fixture_database::ready_database;
use crate::obs_periodic::lease_writer;

const PROJECT: &str = "0b5f0000-0000-4000-8000-000000000d00";
const SESSION: &str = "0b5f0000-0000-4000-8000-000000000d01";
const FIRST: &str = "0b5f0000-0000-4000-8000-000000000d11";
const SECOND: &str = "0b5f0000-0000-4000-8000-000000000d12";
const REVIEWER: &str = "0b5f0000-0000-4000-8000-000000000d31";
const RUN: Uuid = Uuid::from_u128(0xb5f0000000040008000000000000d41);
const RETRY: Uuid = Uuid::from_u128(0xb5f0000000040008000000000000d42);
const COMPLETED: &str =
    include_str!("../../../tests/contracts/feedback_inprocess/feedback_review_post_completed.json");
const ACCEPTED: &str = include_str!(
    "../../../tests/contracts/feedback_inprocess/feedback_submit_review_accepted.json"
);

struct Fixture {
    _database: RunDatabase,
    client: Client,
    pool: Arc<Pool>,
    root: TempDir,
}

impl Fixture {
    async fn open() -> Result<Option<Self>> {
        let Some(database) = ready_database() else {
            return Ok(None);
        };
        let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
        tokio::spawn(async move { connection.await.expect("fixture connection") });
        let pool = Arc::new(lease_writer(&client, database.url()).await);
        client
            .batch_execute(
                "INSERT INTO users (id, email, name, password_hash) VALUES
                    ('21000000-0000-4000-8000-000000000001', 'feedback@example.test', 'Fixture', 'fixture');
                 INSERT INTO machines (id, owner_user_id) VALUES
                    ('21000000-0000-4000-8000-000000000002', '21000000-0000-4000-8000-000000000001');
                 INSERT INTO projects (id, name) VALUES
                    ('0b5f0000-0000-4000-8000-000000000d00', 'gobby');
                 INSERT INTO prompts (id, name, content) VALUES
                    ('0b5f0000-0000-4000-8000-000000000d21', 'fixture-review-prompt', 'Synthetic prompt.');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
                 VALUES ('0b5f0000-0000-4000-8000-000000000d01', 'fixture-feedback',
                         '21000000-0000-4000-8000-000000000002', 'claude',
                         '0b5f0000-0000-4000-8000-000000000d00', 'active', 7);
                 INSERT INTO session_feedback (id, session_id, source, kind, evidence, impact,
                    frequency, created_at) VALUES
                    ('0b5f0000-0000-4000-8000-000000000d11',
                     '0b5f0000-0000-4000-8000-000000000d01', 'survey', 'friction',
                     'synthetic evidence 1', 'synthetic impact', 'repeated', '2026-08-01T12:00:00Z'),
                    ('0b5f0000-0000-4000-8000-000000000d12',
                     '0b5f0000-0000-4000-8000-000000000d01', 'survey', 'friction',
                     'synthetic evidence 2', 'synthetic impact', 'repeated', '2026-08-01T12:01:00Z');",
            )
            .await?;
        Ok(Some(Self {
            _database: database,
            client,
            pool,
            root: tempfile::tempdir()?,
        }))
    }

    fn service(&self) -> FeedbackReviewService {
        self.service_with_timeout(Duration::from_secs(5))
    }

    fn service_with_timeout(&self, timeout: Duration) -> FeedbackReviewService {
        FeedbackReviewService::new(
            self.pool.clone(),
            FeedbackConfig {
                project_root: self.root.path().to_owned(),
                prompt_name: "fixture-review-prompt".into(),
                max_rows_per_run: 10,
                max_tasks_per_run: 10,
                reviewer_timeout: timeout,
            },
        )
    }

    async fn rows(&self, id: Uuid) -> Result<Value> {
        let run: Option<Value> = self
            .client
            .query_opt(
                "SELECT to_jsonb(r) FROM feedback_review_runs r WHERE id = $1",
                &[&id],
            )
            .await?
            .map(|row| row.get(0));
        let feedback: Value = self
            .client
            .query_one(
                "SELECT jsonb_agg(jsonb_build_object('id', id, 'reviewed', reviewed,
                           'review_run_id', review_run_id) ORDER BY id) FROM session_feedback",
                &[],
            )
            .await?
            .get(0);
        Ok(json!({"run": run, "feedback": feedback}))
    }

    async fn tasks(&self) -> Result<Value> {
        Ok(self
            .client
            .query_one(
                "SELECT COALESCE(jsonb_agg(to_jsonb(t) - 'seq_num' ORDER BY seq_num), '[]')
                   FROM (SELECT id, seq_num, project_id, title, description, priority, labels,
                                category, validation_criteria, parent_task_id, task_type
                           FROM tasks WHERE project_id = $1) t",
                &[&Uuid::parse_str(PROJECT)?],
            )
            .await?
            .get(0))
    }

    async fn count_runs(&self) -> Result<i64> {
        Ok(self
            .client
            .query_one("SELECT count(*) FROM feedback_review_runs", &[])
            .await?
            .get(0))
    }

    async fn seed_reviewer(&self) -> Result<()> {
        let session_id = Uuid::parse_str(SESSION)?;
        let reviewer_id = Uuid::parse_str(REVIEWER)?;
        self.client
            .execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                         provider, prompt, agent_name)
                 VALUES ($1, '21000000-0000-4000-8000-000000000002', $2, $2, 'claude',
                         'Synthetic seat.', 'synthetic-findings-seat')",
                &[&reviewer_id, &session_id],
            )
            .await?;
        Ok(())
    }
}

struct FakeReviewer {
    answer: Result<ReviewerResult, ReviewerError>,
    calls: AtomicUsize,
    prompts: Mutex<Vec<String>>,
    entered: Notify,
    proceed: Option<Notify>,
}

impl FakeReviewer {
    fn new(answer: Result<ReviewerResult, ReviewerError>) -> Self {
        Self {
            answer,
            calls: AtomicUsize::new(0),
            prompts: Mutex::new(Vec::new()),
            entered: Notify::new(),
            proceed: None,
        }
    }

    fn paused(answer: ReviewerResult) -> Self {
        Self {
            proceed: Some(Notify::new()),
            ..Self::new(Ok(answer))
        }
    }
}

impl Reviewer for FakeReviewer {
    async fn review(
        &self,
        prompt: &str,
        _run_id: Uuid,
        _timeout: Duration,
    ) -> Result<ReviewerResult, ReviewerError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.prompts.lock().expect("prompt log").push(prompt.into());
        self.entered.notify_one();
        if let Some(proceed) = &self.proceed {
            proceed.notified().await;
        }
        self.answer.clone()
    }
}

fn recorded(raw: &str) -> Result<Value> {
    Ok(serde_json::from_str(raw)?)
}

fn findings() -> Result<Value> {
    let case = recorded(ACCEPTED)?;
    let input = &case["request"]["arguments"]["findings"];
    Ok(serde_json::from_str(
        &input
            .to_string()
            .replace("@feedback:1@", FIRST)
            .replace("@feedback:2@", SECOND),
    )?)
}

fn answer(report_path: PathBuf) -> Result<ReviewerResult> {
    let case = recorded(ACCEPTED)?;
    Ok(ReviewerResult {
        agent_run_id: Some(Uuid::parse_str(REVIEWER)?),
        findings: findings()?,
        summary_md: Some(
            case["request"]["arguments"]["summary_md"]
                .as_str()
                .context("summary")?
                .into(),
        ),
        report_path: Some(report_path),
    })
}

fn normalize(value: Value, run: Uuid, path: &Path, extra: &[(&str, &str)]) -> Result<Value> {
    fn visit(value: &mut Value, replacements: &[(&str, &str)], key: &str) {
        match value {
            Value::Array(items) => {
                for item in items {
                    visit(item, replacements, key);
                }
            }
            Value::Object(fields) => {
                for (key, value) in fields {
                    visit(value, replacements, key);
                }
            }
            Value::String(text) => {
                if matches!(key, "created_at" | "started_at" | "completed_at")
                    && !text.starts_with("2026-08-01T12:0")
                {
                    *text = "@timestamp@".into();
                } else {
                    for (before, after) in replacements {
                        *text = text.replace(before, after);
                    }
                }
            }
            _ => {}
        }
    }
    let run = run.to_string();
    let path = path.to_str().context("report path")?;
    let mut replacements = vec![
        (run.as_str(), "@run_id@"),
        (path, "@report_path@"),
        (FIRST, "@feedback:1@"),
        (SECOND, "@feedback:2@"),
        (REVIEWER, "@reviewer_run_id@"),
    ];
    replacements.extend_from_slice(extra);
    let mut value = value;
    visit(&mut value, &replacements, "");
    Ok(value)
}

#[tokio::test]
async fn obs_feedback_review_replays_python_completion() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let report_path = fixture.root.path().join("report.md");
    let reviewer = FakeReviewer::new(Ok(answer(report_path.clone())?));
    let mut result = fixture.service().run_review(&reviewer, RUN, false).await?;
    result["success"] = json!(true);
    let expected = recorded(COMPLETED)?;
    assert_eq!(result["status"], expected["response"]["body"]["status"]);
    let db = fixture.rows(RUN).await?;
    let tasks = fixture.tasks().await?;
    let epic = tasks[0]["id"].as_str().context("epic id")?;
    let task = tasks[1]["id"].as_str().context("task id")?;
    let task_ref = db["run"]["actions"]["filed"][0]["task_ref"]
        .as_str()
        .context("task ref")?;
    let replacements = [(epic, "epic-1"), (task, "task-2"), (task_ref, "task-2")];
    assert_eq!(
        normalize(result, RUN, &report_path, &replacements)?,
        expected["response"]["body"]
    );
    assert_eq!(
        normalize(db.clone(), RUN, &report_path, &replacements)?,
        expected["db"]
    );
    assert_eq!(
        normalize(tasks.clone(), RUN, &report_path, &replacements)?,
        expected["side_effects"]["tasks_filed"]
    );
    let report = json!(fs::read_to_string(&report_path)?);
    assert_eq!(
        normalize(report, RUN, &report_path, &replacements)?,
        expected["side_effects"]["report"]
    );
    assert_eq!(reviewer.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        json!(*reviewer.prompts.lock().expect("prompt log")),
        expected["side_effects"]["reviewer_prompts"]
    );
    Ok(())
}

#[tokio::test]
async fn obs_feedback_submit_replays_python_acceptance() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let service = fixture.service();
    let report_path = fixture.root.path().join("report.md");
    fixture.seed_reviewer().await?;
    service.freeze_batch(RUN, false).await?;
    service
        .assign_reviewer(RUN, Uuid::parse_str(REVIEWER)?, &report_path)
        .await?;
    let expected = recorded(ACCEPTED)?;
    let summary = expected["request"]["arguments"]["summary_md"]
        .as_str()
        .context("summary")?;
    let denied = service
        .submit_review(RUN, Uuid::nil(), findings()?, summary)
        .await;
    assert!(denied.is_err());
    assert!(!report_path.exists());
    let result = service
        .submit_review(RUN, Uuid::parse_str(SESSION)?, findings()?, summary)
        .await?;
    assert_eq!(
        normalize(result, RUN, &report_path, &[])?,
        expected["response"]
    );
    assert_eq!(
        normalize(fixture.rows(RUN).await?, RUN, &report_path, &[])?,
        expected["db"]
    );
    let effects = json!({"report_written": report_path.is_file(), "report": fs::read_to_string(&report_path)?});
    assert_eq!(effects, expected["side_effects"]);
    Ok(())
}

#[tokio::test]
async fn obs_feedback_concurrent_admission_has_one_reviewer_and_one_effect_set() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let service = fixture.service();
    let path = fixture.root.path().join("winner.md");
    let winner = FakeReviewer::paused(answer(path.clone())?);
    let loser = FakeReviewer::new(Ok(answer(fixture.root.path().join("loser.md"))?));
    let owner = service.run_review(&winner, RUN, false);
    tokio::pin!(owner);
    tokio::select! {
        () = winner.entered.notified() => {},
        result = &mut owner => panic!("owner finished before reviewer entry: {result:?}"),
    }
    let rejected = service.run_review(&loser, RETRY, false).await?;
    assert_eq!(
        rejected,
        json!({"status":"no_rows","run_id":null,"rows_considered":0})
    );
    winner
        .proceed
        .as_ref()
        .context("reviewer gate")?
        .notify_one();
    let completed = owner.await?;
    let retry = service.run_review(&loser, RUN, false).await?;
    assert_eq!(completed, retry);
    assert_eq!(winner.calls.load(Ordering::SeqCst), 1);
    assert_eq!(loser.calls.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.count_runs().await?, 1);
    assert_eq!(fixture.tasks().await?.as_array().context("tasks")?.len(), 2);
    assert!(path.is_file());
    assert!(!fixture.root.path().join("loser.md").exists());
    Ok(())
}

#[tokio::test]
async fn obs_feedback_reviewer_failure_and_timeout_preserve_retryable_rows() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let path = fixture.root.path().join("report.md");
    let failure = FakeReviewer::new(Err(ReviewerError::failed("synthetic failure")));
    let timeout = FakeReviewer::paused(answer(path.clone())?);
    let service = fixture.service_with_timeout(Duration::from_millis(20));
    let failed = service.run_review(&failure, RUN, false).await;
    assert!(failed.is_err());
    let timed_out = service.run_review(&timeout, RETRY, false).await;
    assert!(timed_out.is_err());
    for (id, expected) in [(RUN, "synthetic failure"), (RETRY, "timed out")] {
        let db = fixture.rows(id).await?;
        assert_eq!(db["run"]["status"], "failed");
        assert!(
            db["run"]["error"]
                .as_str()
                .context("run error")?
                .contains(expected)
        );
        assert_eq!(db["feedback"][0]["reviewed"], false);
        assert_eq!(db["feedback"][1]["reviewed"], false);
    }
    assert_eq!(timeout.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.tasks().await?, json!([]));
    assert!(!path.exists());
    Ok(())
}

#[tokio::test]
async fn obs_feedback_unknown_observation_rejects_entire_submission() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let path = fixture.root.path().join("report.md");
    let mut result = answer(path.clone())?;
    result.findings["clusters"][1]["observation_ids"] = json!([Uuid::nil()]);
    let reviewer = FakeReviewer::new(Ok(result));
    let rejected = fixture.service().run_review(&reviewer, RUN, false).await;
    let error = rejected.expect_err("unknown observation must reject the result");
    assert!(error.to_string().contains("unknown"));
    let db = fixture.rows(RUN).await?;
    assert_eq!(db["run"]["status"], "failed");
    assert_eq!(db["feedback"][0]["reviewed"], false);
    assert_eq!(fixture.tasks().await?, json!([]));
    assert!(!path.exists());
    Ok(())
}

#[tokio::test]
async fn obs_feedback_missing_cited_path_marks_the_premise_unverified() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let root = fixture.root.path();
    for args in [
        vec!["init", "-q"],
        vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "fixture head",
        ],
    ] {
        let output = Command::new("git").args(args).current_dir(root).output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    fs::write(root.join("working-tree-only.rs"), "// outside HEAD\n")?;
    let mut result = answer(root.join("report.md"))?;
    result.findings["clusters"][0]["cited_paths"] = json!(["working-tree-only.rs"]);
    let reviewer = FakeReviewer::new(Ok(result));
    let run = fixture.service().run_review(&reviewer, RUN, false).await?;
    let tasks = fixture.tasks().await?;
    assert_eq!(run["status"], "completed");
    assert_eq!(tasks[1]["priority"], 3);
    assert!(
        tasks[1]["labels"]
            .as_array()
            .context("task labels")?
            .contains(&json!("unverified-premise"))
    );
    assert!(
        tasks[1]["description"]
            .as_str()
            .context("task description")?
            .contains("working-tree-only.rs")
    );
    Ok(())
}

#[tokio::test]
async fn obs_feedback_open_task_duplicate_updates_observations_in_place() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let path = fixture.root.path().join("report.md");
    let first = FakeReviewer::new(Ok(answer(path.clone())?));
    let service = fixture.service();
    service.run_review(&first, RUN, false).await?;
    let before = fixture.tasks().await?;
    fixture
        .client
        .execute(
            "UPDATE session_feedback SET reviewed = false, review_run_id = NULL WHERE id = $1",
            &[&Uuid::parse_str(SECOND)?],
        )
        .await?;
    let mut result = answer(path.clone())?;
    result.findings["clusters"][0]["observation_ids"] = json!([SECOND]);
    result.findings["clusters"]
        .as_array_mut()
        .context("clusters")?
        .truncate(1);
    let duplicate = FakeReviewer::new(Ok(result));
    let retried = service.run_review(&duplicate, RETRY, false).await?;
    let after = fixture.tasks().await?;
    assert_eq!(retried["deduplicated"], 1);
    assert_eq!(retried["tasks_filed"], 0);
    assert_eq!(before[1]["id"], after[1]["id"]);
    assert_eq!(after.as_array().context("tasks")?.len(), 2);
    let description = after[1]["description"].as_str().context("description")?;
    assert_eq!(description.matches(FIRST).count(), 1);
    assert_eq!(description.matches(SECOND).count(), 1);
    assert_eq!(
        fs::read_to_string(&path)?
            .matches("## Review evidence and outcomes")
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn obs_feedback_partial_retry_preserves_success_and_one_daily_report() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let path = fixture.root.path().join("report.md");
    let mut result = answer(path.clone())?;
    result.findings["clusters"][1]["classification"] = json!("defect");
    result.findings["clusters"][1]["theme"] = json!("scheduler clock drift");
    result.findings["clusters"][1]["proposed_task"] = json!({
        "title": "Correct scheduler drift",
        "description": "Synthetic retry description.",
        "verification_evidence": "Synthetic retry evidence."
    });
    fixture.client.batch_execute(
        "CREATE FUNCTION fail_synthetic_retry() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.title = 'Correct scheduler drift' THEN RAISE EXCEPTION 'synthetic action failure'; END IF;
           RETURN NEW;
         END $$;
         CREATE TRIGGER fail_synthetic_retry BEFORE INSERT ON tasks FOR EACH ROW
           EXECUTE FUNCTION fail_synthetic_retry();",
    ).await?;
    let service = fixture.service();
    let reviewer = FakeReviewer::new(Ok(result.clone()));
    let partial = service.run_review(&reviewer, RUN, false).await?;
    let before = fixture.rows(RUN).await?;
    assert_eq!(partial["status"], "partial");
    assert_eq!(before["feedback"][0]["reviewed"], true);
    assert_eq!(before["feedback"][1]["reviewed"], false);
    assert_eq!(
        before["run"]["actions"]["filed"]
            .as_array()
            .context("filed actions")?
            .len(),
        1
    );
    assert_eq!(
        before["run"]["actions"]["failed"][0]["observation_ids"],
        json!([SECOND])
    );
    fixture
        .client
        .batch_execute("DROP TRIGGER fail_synthetic_retry ON tasks")
        .await?;
    result.findings["clusters"]
        .as_array_mut()
        .context("clusters")?
        .remove(0);
    let reviewer = FakeReviewer::new(Ok(result));
    let retried = service.run_review(&reviewer, RETRY, false).await?;
    let after = fixture.rows(RETRY).await?;
    assert_eq!(retried["status"], "completed");
    assert_eq!(after["feedback"][0]["review_run_id"], json!(RUN));
    assert_eq!(after["feedback"][1]["review_run_id"], json!(RETRY));
    assert_eq!(fixture.tasks().await?.as_array().context("tasks")?.len(), 3);
    let report = fs::read_to_string(&path)?;
    assert_eq!(report.matches("## Review evidence and outcomes").count(), 1);
    assert_eq!(report.matches("Synthetic filed fix").count(), 1);
    assert_eq!(report.matches("Correct scheduler drift").count(), 1);
    assert_eq!(
        report
            .matches("**scheduler clock drift** [defect, 1 obs]")
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn obs_feedback_dry_run_keeps_tasks_and_observations_unmodified() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let path = fixture
        .root
        .path()
        .join(".gobby/reports/feedback/dry-run/report.md");
    let reviewer = FakeReviewer::new(Ok(answer(path.clone())?));
    let outcome = fixture.service().run_review(&reviewer, RUN, true).await?;
    let db = fixture.rows(RUN).await?;
    assert_eq!(outcome["status"], "completed");
    assert_eq!(outcome["dry_run"], true);
    assert_eq!(
        db["run"]["actions"]["skipped"],
        json!(["dry_run: no tasks filed"])
    );
    assert_eq!(db["feedback"][0]["reviewed"], false);
    assert_eq!(db["feedback"][1]["reviewed"], false);
    assert_eq!(fixture.tasks().await?, json!([]));
    assert!(path.is_file());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn obs_feedback_report_refuses_external_destination_and_symlink_escapes() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let outside = tempfile::tempdir()?;
    let external = outside.path().join("external.md");
    let redirected = fixture.root.path().join("redirected");
    let final_link = fixture.root.path().join("target.md");
    std::os::unix::fs::symlink(outside.path(), &redirected)?;
    std::os::unix::fs::symlink(&external, &final_link)?;
    let service = fixture.service();
    for (id, path) in [
        (RUN, external.clone()),
        (RETRY, redirected.join("external.md")),
        (
            Uuid::from_u128(0xb5f0000000040008000000000000d43),
            final_link,
        ),
    ] {
        let mut result = answer(path)?;
        result.findings["clusters"][0]["proposed_task"] = Value::Null;
        let reviewer = FakeReviewer::new(Ok(result));
        let refused = service.run_review(&reviewer, id, false).await;
        assert!(refused.is_err(), "external report path was accepted");
        assert!(!external.exists());
        let db = fixture.rows(id).await?;
        assert_eq!(db["run"]["status"], "failed");
        assert_eq!(db["feedback"][0]["reviewed"], false);
    }
    Ok(())
}

#[tokio::test]
async fn obs_feedback_revoked_lease_admits_no_run_or_submission() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let service = fixture.service();
    let path = fixture.root.path().join("report.md");
    fixture.seed_reviewer().await?;
    service.freeze_batch(RUN, false).await?;
    service
        .assign_reviewer(RUN, Uuid::parse_str(REVIEWER)?, &path)
        .await?;
    let before = fixture.rows(RUN).await?;
    fixture.pool.revoke_fence();
    let reviewer = FakeReviewer::new(Ok(answer(path.clone())?));
    let rejected_run = service.run_review(&reviewer, RETRY, false).await;
    assert!(rejected_run.is_err());
    let rejected_submit = service
        .submit_review(
            RUN,
            Uuid::parse_str(SESSION)?,
            findings()?,
            "Synthetic summary.",
        )
        .await;
    assert!(rejected_submit.is_err());
    assert_eq!(fixture.rows(RUN).await?, before);
    assert_eq!(fixture.count_runs().await?, 1);
    assert_eq!(reviewer.calls.load(Ordering::SeqCst), 0);
    assert!(!path.exists());
    Ok(())
}

#[tokio::test]
async fn obs_feedback_replaced_lease_refuses_every_effect_after_reviewer() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let service = fixture.service();
    let path = fixture.root.path().join("report.md");
    let reviewer = FakeReviewer::paused(answer(path.clone())?);
    let run = service.run_review(&reviewer, RUN, false);
    tokio::pin!(run);
    tokio::select! {
        () = reviewer.entered.notified() => {},
        result = &mut run => panic!("run finished before reviewer entry: {result:?}"),
    }
    let before = fixture.rows(RUN).await?;
    fixture
        .client
        .execute(
            "UPDATE deployment_runtime SET deployment_token = 'successor', fencing_epoch = 2",
            &[],
        )
        .await?;
    fixture.pool.rebind_fence(WriteFence::new("successor", 2));
    reviewer
        .proceed
        .as_ref()
        .context("reviewer gate")?
        .notify_one();
    assert!(run.await.is_err());
    assert_eq!(fixture.rows(RUN).await?, before);
    assert_eq!(fixture.tasks().await?, json!([]));
    assert!(!path.exists());
    Ok(())
}

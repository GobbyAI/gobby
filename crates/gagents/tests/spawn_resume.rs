use anyhow::Result;
use gobby_agents::spawn_resume::{ResolvedResume, ResumeResolveError, resolve_resume};
use gobby_agents::spawn_resume_admission::{ResumeDefinition, ResumeLaunchDefaults, ResumeRefusal};
use gobby_agents::spawn_resume_context::{
    ResumeCheckout, ResumeContext, ResumeRequest, ResumeRoute,
};
use gobby_agents::spawn_resume_facts::{
    ResumeFactReadError, ResumeSeatFacts, ResumeSeatRun, ResumeTargetFacts,
};
use gobby_agents::spawn_resume_plan::{ResumeAdmissionRequest, ResumeSeatContext};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::refs::SessionReference;
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "support/activation_db.rs"]
#[allow(
    dead_code,
    reason = "this binary uses only the shared database fixture"
)]
mod activation_db;

use activation_db::{MACHINE, PROJECT, SESSION, batch, put_variables, with_db};

const fn id(suffix: u128) -> Uuid {
    Uuid::from_u128(0x33000000000040008000000000000000 + suffix)
}

const RUN: Uuid = id(0x100);
const TASK: Uuid = id(0x110);
const WORKTREE: Uuid = id(0x120);
const CLONE: Uuid = id(0x121);
const OTHER_PROJECT: Uuid = id(0x140);
const FOREIGN: Uuid = id(0x141);

#[derive(Debug)]
enum Failure {
    Resolve(ResumeResolveError),
    Transaction(TransactionError),
}

impl From<TransactionError> for Failure {
    fn from(error: TransactionError) -> Self {
        Self::Transaction(error)
    }
}

async fn resolve(
    pool: &Pool,
    reference: &str,
    request: &ResumeAdmissionRequest<'_>,
) -> Result<Result<ResolvedResume, ResumeResolveError>> {
    let result = pool
        .read_snapshot(async |tx| -> Result<_, Failure> {
            resolve_resume(tx, reference, None, request)
                .await
                .map_err(Failure::Resolve)
        })
        .await;
    match result {
        Ok(resolved) => Ok(Ok(resolved)),
        Err(Failure::Resolve(error)) => Ok(Err(error)),
        Err(Failure::Transaction(error)) => Err(error.into()),
    }
}

fn admission(project_id: Option<Uuid>, provider: Option<&str>) -> ResumeAdmissionRequest<'_> {
    ResumeAdmissionRequest {
        project_id,
        provider,
        destination: Some(ResumeDefinition {
            name: "synthetic-seat",
            enabled: true,
            accepts_retype: false,
        }),
        model: None,
        reasoning_effort: None,
    }
}

const LOCAL: ResumeRequest<'static> = ResumeRequest {
    route: ResumeRoute::Local,
    task_id: None,
    claim: true,
    checkout_mode: None,
    worktree_id: None,
    clone_id: None,
    project_path: None,
    project_path_explicit: false,
};

async fn stored_session(pool: &Pool) -> Result<()> {
    batch(
        pool,
        &format!(
            "UPDATE sessions SET status = 'paused', external_id = 'thread-1',
                workspace_path = '/synthetic/seat', model = 'synthetic-model',
                reasoning_effort = 'high'
             WHERE id = '{SESSION}';"
        ),
    )
    .await?;
    put_variables(pool, &json!({"_agent_type": "synthetic-seat"})).await
}

async fn linked_run(pool: &Pool, metadata: &Value) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status,
                                     agent_name, resume_metadata_json)
             VALUES ($1, $2, $3, 'codex', '', 'failed', 'synthetic-seat', $4::text::jsonb)",
            &[&RUN, &MACHINE, &SESSION, &metadata.to_string()],
        )
        .await?;
    batch(
        pool,
        &format!("UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SESSION}';"),
    )
    .await
}

// A linked run with an open task and a saved worktree and clone.
async fn worked_seat(pool: &Pool) -> Result<()> {
    stored_session(pool).await?;
    linked_run(pool, &json!({})).await?;
    batch(
        pool,
        &format!(
            "INSERT INTO tasks (id, project_id, title, seq_num) VALUES
                ('{TASK}', '{PROJECT}', 'Synthetic task', 1);
             UPDATE agent_runs SET task_id = '{TASK}', worktree_id = '{WORKTREE}',
                clone_id = '{CLONE}' WHERE id = '{RUN}';"
        ),
    )
    .await
}

fn stored_target() -> ResumeTargetFacts {
    ResumeTargetFacts {
        session_id: SESSION,
        project_id: PROJECT,
        provider: "codex".into(),
        session_status: Some("paused".into()),
        provider_thread: "thread-1".into(),
        stored_definition: Some(json!("synthetic-seat")),
        live_pane: false,
        agent_run_id: None,
        linked_run_status: None,
        workspace_path: Some("/synthetic/seat".into()),
        model: Some("synthetic-model".into()),
        reasoning_effort: Some("high".into()),
    }
}

fn worked_resume() -> ResolvedResume {
    ResolvedResume {
        target: Box::new(ResumeTargetFacts {
            agent_run_id: Some(RUN),
            linked_run_status: Some("failed".into()),
            ..stored_target()
        }),
        seat: ResumeSeatFacts {
            latest_run_id: Some(RUN.to_string()),
            runs: vec![ResumeSeatRun {
                id: RUN.to_string(),
                agent_name: Some("synthetic-seat".into()),
                metadata: Some(json!({})),
            }],
            task_id: Some(TASK.to_string()),
            task_actionable: true,
            worktree_id: Some(WORKTREE.to_string()),
            clone_id: Some(CLONE.to_string()),
            ..ResumeSeatFacts::default()
        },
    }
}

#[test]
fn missing_project_context_refuses_before_resolving_the_reference() -> Result<()> {
    with_db(async |pool| {
        stored_session(&pool).await?;
        let result = resolve(&pool, &SESSION.to_string(), &admission(None, None)).await?;
        assert!(
            matches!(
                result,
                Err(ResumeResolveError::Refused {
                    refusal: ResumeRefusal::MissingContext,
                    reference: None,
                })
            ),
            "{result:?}"
        );
        Ok(())
    })
}

#[test]
fn reference_that_names_no_session_is_refused_with_the_reference() -> Result<()> {
    with_db(async |pool| {
        let result = resolve(&pool, "#999", &admission(Some(PROJECT), None)).await?;
        assert!(
            matches!(
                result,
                Err(ResumeResolveError::Refused {
                    refusal: ResumeRefusal::MissingTarget,
                    reference: Some(SessionReference::NotFound),
                })
            ),
            "{result:?}"
        );
        Ok(())
    })
}

// The linked run's predecessor id is malformed, so reading the seat fails.
#[test]
fn admission_refuses_before_the_seat_is_read() -> Result<()> {
    with_db(async |pool| {
        stored_session(&pool).await?;
        linked_run(&pool, &json!({"resume_previous_run_id": "not-a-run"})).await?;
        let request = admission(Some(PROJECT), Some("claude"));
        let result = resolve(&pool, &SESSION.to_string(), &request).await?;
        assert!(
            matches!(
                result,
                Err(ResumeResolveError::Refused {
                    refusal: ResumeRefusal::ProviderMismatch,
                    reference: None,
                })
            ),
            "{result:?}"
        );
        Ok(())
    })
}

#[test]
fn admitted_seat_read_error_is_returned() -> Result<()> {
    with_db(async |pool| {
        stored_session(&pool).await?;
        linked_run(&pool, &json!({"resume_previous_run_id": "not-a-run"})).await?;
        let request = admission(Some(PROJECT), None);
        let result = resolve(&pool, &SESSION.to_string(), &request).await?;
        assert!(
            matches!(
                result,
                Err(ResumeResolveError::Read(ResumeFactReadError::MalformedId(
                    "resume_previous_run_id"
                )))
            ),
            "{result:?}"
        );
        Ok(())
    })
}

#[test]
fn admitted_resume_returns_the_target_and_seat_facts() -> Result<()> {
    with_db(async |pool| {
        worked_seat(&pool).await?;
        let request = admission(Some(PROJECT), None);
        let result = resolve(&pool, &SESSION.to_string(), &request).await?;
        assert_eq!(result.as_ref().ok(), Some(&worked_resume()), "{result:?}");
        Ok(())
    })
}

#[test]
fn admitted_resume_takes_defaults_and_context_from_the_stored_facts() -> Result<()> {
    with_db(async |pool| {
        worked_seat(&pool).await?;
        let request = admission(Some(PROJECT), None);
        let resolved = resolve(&pool, &SESSION.to_string(), &request).await?.ok();
        assert_eq!(
            resolved
                .as_ref()
                .map(|resume| resume.launch_defaults(&request)),
            Some(ResumeLaunchDefaults {
                provider: "codex",
                model: Some("synthetic-model"),
                reasoning_effort: Some("high"),
            })
        );
        let (task, worktree, clone) = (TASK.to_string(), WORKTREE.to_string(), CLONE.to_string());
        assert_eq!(
            resolved.as_ref().map(|resume| resume.seat_context(&LOCAL)),
            Some(ResumeSeatContext {
                context: ResumeContext {
                    task_id: Some(&task),
                    claim: true,
                    checkout: ResumeCheckout::Saved {
                        worktree_id: Some(&worktree),
                        clone_id: Some(&clone),
                    },
                },
                workspace_path: None,
            })
        );
        Ok(())
    })
}

#[test]
fn admitted_resume_without_a_linked_run_falls_back_to_the_stored_workspace() -> Result<()> {
    with_db(async |pool| {
        stored_session(&pool).await?;
        let request = admission(Some(PROJECT), None);
        let resolved = resolve(&pool, &SESSION.to_string(), &request).await?.ok();
        assert_eq!(
            resolved.as_ref(),
            Some(&ResolvedResume {
                target: Box::new(stored_target()),
                seat: ResumeSeatFacts::default(),
            })
        );
        assert_eq!(
            resolved.as_ref().map(|resume| resume.seat_context(&LOCAL)),
            Some(ResumeSeatContext {
                context: ResumeContext {
                    task_id: None,
                    claim: true,
                    checkout: ResumeCheckout::WorkspaceFallback,
                },
                workspace_path: Some("/synthetic/seat"),
            })
        );
        Ok(())
    })
}

#[test]
fn session_in_another_project_is_refused_as_wrong_project() -> Result<()> {
    with_db(async |pool| {
        batch(
            &pool,
            &format!(
                "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'other-project');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
                    VALUES ('{FOREIGN}', 'foreign', '{MACHINE}', 'codex', '{OTHER_PROJECT}', 1);"
            ),
        )
        .await?;
        let request = admission(Some(PROJECT), None);
        let result = resolve(&pool, &FOREIGN.to_string(), &request).await?;
        assert!(
            matches!(
                result,
                Err(ResumeResolveError::Refused {
                    refusal: ResumeRefusal::WrongProject,
                    reference: None,
                })
            ),
            "{result:?}"
        );
        Ok(())
    })
}

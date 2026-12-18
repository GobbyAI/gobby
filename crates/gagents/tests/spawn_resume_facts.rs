use anyhow::Result;
use gobby_agents::spawn_resume_facts::{
    ResumeFactReadError, ResumeSeatFacts, ResumeSeatPane, ResumeSeatRun, ResumeSeatTab,
    ResumeSeatWorkspace, ResumeTargetFacts, ResumeTargetLookup, read_resume_seat,
    read_resume_target,
};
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

use activation_db::{
    LIVE_PANE, MACHINE, PROJECT, SESSION, batch, owner_ddl, put_variables, seed_panes, with_db,
};

const fn id(suffix: u128) -> Uuid {
    Uuid::from_u128(0x33000000000040008000000000000000 + suffix)
}

const RUN: Uuid = id(0x100);
const RUN2: Uuid = id(0x101);
const RUN3: Uuid = id(0x102);
const RUN4: Uuid = id(0x103);
const ABSENT_RUN: Uuid = id(0x1ff);
const TASK: Uuid = id(0x110);
const WORKTREE: Uuid = id(0x120);
const CLONE: Uuid = id(0x121);
const WORKSPACE: Uuid = id(0x130);
const TAB_A: Uuid = id(0x131);
const TAB_B: Uuid = id(0x132);
const TAB_C: Uuid = id(0x133);
const PANE_A: Uuid = id(0x134);
const PANE_B1: Uuid = id(0x135);
const PANE_B2: Uuid = id(0x136);
const OTHER_PROJECT: Uuid = id(0x140);
const FOREIGN: Uuid = id(0x141);
// The live terminal and its tab from the shared pane fixture.
const LIVE_TERMINAL: Uuid = id(0x16);
const LIVE_TAB: Uuid = id(0x11);

#[derive(Debug)]
enum Failure {
    Read(ResumeFactReadError),
    Transaction(TransactionError),
}

impl From<TransactionError> for Failure {
    fn from(error: TransactionError) -> Self {
        Self::Transaction(error)
    }
}

fn split<T>(result: Result<T, Failure>) -> Result<Result<T, ResumeFactReadError>> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(Failure::Read(error)) => Ok(Err(error)),
        Err(Failure::Transaction(error)) => Err(error.into()),
    }
}

async fn target(
    pool: &Pool,
    reference: &str,
    epoch: Option<&str>,
) -> Result<Result<ResumeTargetLookup, ResumeFactReadError>> {
    split(
        pool.read_snapshot(async |tx| -> Result<_, Failure> {
            read_resume_target(tx, reference, PROJECT, epoch)
                .await
                .map_err(Failure::Read)
        })
        .await,
    )
}

async fn seat(
    pool: &Pool,
    agent_run_id: Option<Uuid>,
) -> Result<Result<ResumeSeatFacts, ResumeFactReadError>> {
    split(
        pool.read_snapshot(async |tx| -> Result<_, Failure> {
            read_resume_seat(tx, agent_run_id)
                .await
                .map_err(Failure::Read)
        })
        .await,
    )
}

async fn insert_run(pool: &Pool, run: Uuid, metadata: &Value) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status,
                                     agent_name, resume_metadata_json)
             VALUES ($1, $2, $3, 'codex', '', 'failed', 'synthetic-seat', $4::text::jsonb)",
            &[&run, &MACHINE, &SESSION, &metadata.to_string()],
        )
        .await?;
    Ok(())
}

async fn stored_session(pool: &Pool, status: &str) -> Result<()> {
    batch(
        pool,
        &format!(
            "UPDATE sessions SET status = '{status}', external_id = 'thread-1'
             WHERE id = '{SESSION}';"
        ),
    )
    .await?;
    put_variables(pool, &json!({"_agent_type": "synthetic-seat"})).await
}

async fn link_session_run(pool: &Pool) -> Result<()> {
    batch(
        pool,
        &format!("UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SESSION}';"),
    )
    .await
}

async fn insert_task(pool: &Pool, state: &str) -> Result<()> {
    batch(
        pool,
        &format!(
            "INSERT INTO tasks (id, project_id, title, seq_num) VALUES
                ('{TASK}', '{PROJECT}', 'Synthetic task', 1);
             UPDATE tasks SET {state} WHERE id = '{TASK}';
             UPDATE agent_runs SET task_id = '{TASK}' WHERE id = '{RUN}';"
        ),
    )
    .await
}

// Rows are inserted out of storage order so the reader's ordering is observable.
async fn seed_workspace(pool: &Pool) -> Result<()> {
    batch(
        pool,
        &format!(
            r#"INSERT INTO workspaces (id, machine_id, ref, name)
                  VALUES ('{WORKSPACE}', '{MACHINE}', 2, 'recorded');
               INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout)
                  VALUES ('{TAB_A}', '{WORKSPACE}', 1, 'seat', '{PROJECT}', 1,
                          '{{"kind":"pane","pane_id":"{PANE_A}"}}'),
                         ('{TAB_B}', '{WORKSPACE}', 2, NULL, '{PROJECT}', 0,
                          '{{"kind":"pane","pane_id":"{PANE_B1}"}}'),
                         ('{TAB_C}', '{WORKSPACE}', 3, 'other', '{PROJECT}', 0,
                          '{{"kind":"pane","pane_id":"{PANE_A}"}}');
               INSERT INTO workspace_panes (id, tab_id, ref, owns_terminal, label)
                  VALUES ('{PANE_A}', '{TAB_A}', 1, FALSE, 'kept'),
                         ('{PANE_B2}', '{TAB_B}', 2, FALSE, NULL),
                         ('{PANE_B1}', '{TAB_B}', 1, FALSE, 'first');"#
        ),
    )
    .await
}

fn facts(status: &str, live_pane: bool) -> ResumeTargetFacts {
    ResumeTargetFacts {
        session_id: SESSION,
        project_id: PROJECT,
        provider: "codex".into(),
        session_status: Some(status.into()),
        provider_thread: "thread-1".into(),
        stored_definition: Some(json!("synthetic-seat")),
        live_pane,
        agent_run_id: None,
        linked_run_status: None,
        workspace_path: None,
        model: None,
        reasoning_effort: None,
    }
}

fn run_row(run: Uuid, metadata: Value) -> ResumeSeatRun {
    ResumeSeatRun {
        id: run.to_string(),
        agent_name: Some("synthetic-seat".into()),
        metadata: Some(metadata),
    }
}

fn pane(pane: Uuid, tab: Uuid, label: Option<&str>) -> ResumeSeatPane {
    ResumeSeatPane {
        id: pane.to_string(),
        tab_id: tab.to_string(),
        label: label.map(Into::into),
    }
}

fn tab(tab: Uuid, title: Option<&str>) -> ResumeSeatTab {
    ResumeSeatTab {
        id: tab.to_string(),
        title: title.map(Into::into),
    }
}

// The seeded workspace in storage order.
fn recorded_workspace() -> ResumeSeatWorkspace {
    ResumeSeatWorkspace {
        id: WORKSPACE.to_string(),
        tabs: vec![
            tab(TAB_B, None),
            tab(TAB_C, Some("other")),
            tab(TAB_A, Some("seat")),
        ],
        panes: vec![
            pane(PANE_B1, TAB_B, Some("first")),
            pane(PANE_B2, TAB_B, None),
            pane(PANE_A, TAB_A, Some("kept")),
        ],
    }
}

fn single_run(metadata: Value) -> ResumeSeatFacts {
    ResumeSeatFacts {
        latest_run_id: Some(RUN.to_string()),
        runs: vec![run_row(RUN, metadata)],
        ..ResumeSeatFacts::default()
    }
}

fn placement(previous: Option<Uuid>) -> Value {
    let mut metadata = json!({"placement": {
        "workspace_id": WORKSPACE.to_string(), "kind": "tab", "title": "seat",
    }});
    if let Some(previous) = previous {
        metadata["resume_previous_run_id"] = json!(previous.to_string());
    }
    metadata
}

fn previous(run: Uuid) -> Value {
    json!({"resume_previous_run_id": run.to_string()})
}

#[test]
fn target_reads_the_stored_session_and_its_linked_run() -> Result<()> {
    with_db(async |pool| {
        stored_session(&pool, "paused").await?;
        insert_run(&pool, RUN, &json!({})).await?;
        link_session_run(&pool).await?;
        assert_eq!(
            target(&pool, &SESSION.to_string(), None).await??,
            ResumeTargetLookup::Found(Box::new(ResumeTargetFacts {
                agent_run_id: Some(RUN),
                linked_run_status: Some("failed".into()),
                ..facts("paused", false)
            }))
        );
        Ok(())
    })
}

#[test]
fn target_returns_the_stored_workspace_and_launch_settings() -> Result<()> {
    with_db(async |pool| {
        stored_session(&pool, "paused").await?;
        batch(
            &pool,
            &format!(
                "UPDATE sessions SET workspace_path = '/synthetic/seat',
                    model = 'synthetic-model', reasoning_effort = 'high'
                 WHERE id = '{SESSION}';"
            ),
        )
        .await?;
        assert_eq!(
            target(&pool, &SESSION.to_string(), None).await??,
            ResumeTargetLookup::Found(Box::new(ResumeTargetFacts {
                workspace_path: Some("/synthetic/seat".into()),
                model: Some("synthetic-model".into()),
                reasoning_effort: Some("high".into()),
                ..facts("paused", false)
            }))
        );
        Ok(())
    })
}

#[test]
fn target_with_unknown_epoch_counts_any_pending_or_live_pane() -> Result<()> {
    with_db(async |pool| {
        stored_session(&pool, "idle").await?;
        seed_panes(&pool).await?;
        assert_eq!(
            target(&pool, &SESSION.to_string(), None).await??,
            ResumeTargetLookup::Found(Box::new(facts("idle", true)))
        );
        Ok(())
    })
}

#[test]
fn target_with_known_epoch_counts_its_live_pane() -> Result<()> {
    with_db(async |pool| {
        stored_session(&pool, "waiting").await?;
        seed_panes(&pool).await?;
        assert_eq!(
            target(&pool, &SESSION.to_string(), Some("activation-1")).await??,
            ResumeTargetLookup::Found(Box::new(facts("waiting", true)))
        );
        Ok(())
    })
}

#[test]
fn target_with_another_epoch_ignores_pending_and_stale_panes() -> Result<()> {
    with_db(async |pool| {
        stored_session(&pool, "paused").await?;
        seed_panes(&pool).await?;
        assert_eq!(
            target(&pool, &SESSION.to_string(), Some("synthetic-stopped-host")).await??,
            ResumeTargetLookup::Found(Box::new(facts("paused", false)))
        );
        Ok(())
    })
}

#[test]
fn target_with_a_running_status_does_not_read_panes() -> Result<()> {
    with_db(async |pool| {
        stored_session(&pool, "active").await?;
        seed_panes(&pool).await?;
        assert_eq!(
            target(&pool, &SESSION.to_string(), None).await??,
            ResumeTargetLookup::Found(Box::new(facts("active", false)))
        );
        Ok(())
    })
}

#[test]
fn target_in_another_project_is_returned_for_admission_to_refuse() -> Result<()> {
    with_db(async |pool| {
        batch(
            &pool,
            &format!(
                "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'other-project');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
                    VALUES ('{FOREIGN}', 'foreign', '{MACHINE}', 'claude', '{OTHER_PROJECT}', 1);"
            ),
        )
        .await?;
        assert_eq!(
            target(&pool, &FOREIGN.to_string(), None).await??,
            ResumeTargetLookup::Found(Box::new(ResumeTargetFacts {
                session_id: FOREIGN,
                project_id: OTHER_PROJECT,
                provider: "claude".into(),
                session_status: Some("active".into()),
                provider_thread: "foreign".into(),
                stored_definition: None,
                live_pane: false,
                agent_run_id: None,
                linked_run_status: None,
                workspace_path: None,
                model: None,
                reasoning_effort: None,
            }))
        );
        Ok(())
    })
}

#[test]
fn target_reference_that_names_no_session_is_unresolved() -> Result<()> {
    with_db(async |pool| {
        assert_eq!(
            target(&pool, "#999", None).await??,
            ResumeTargetLookup::Unresolved(SessionReference::NotFound)
        );
        Ok(())
    })
}

#[test]
fn seat_without_a_linked_run_is_empty() -> Result<()> {
    with_db(async |pool| {
        assert_eq!(seat(&pool, None).await??, ResumeSeatFacts::default());
        Ok(())
    })
}

#[test]
fn seat_whose_linked_run_is_gone_is_empty() -> Result<()> {
    with_db(async |pool| {
        assert_eq!(
            seat(&pool, Some(ABSENT_RUN)).await??,
            ResumeSeatFacts::default()
        );
        Ok(())
    })
}

#[test]
fn seat_reads_own_pane_checkout_and_open_task_without_the_workspace() -> Result<()> {
    with_db(async |pool| {
        seed_panes(&pool).await?;
        seed_workspace(&pool).await?;
        insert_run(&pool, RUN, &placement(None)).await?;
        insert_task(&pool, "closed_at = NULL").await?;
        batch(
            &pool,
            &format!(
                "UPDATE agent_runs SET terminal_id = '{LIVE_TERMINAL}',
                    worktree_id = '{WORKTREE}', clone_id = '{CLONE}' WHERE id = '{RUN}';"
            ),
        )
        .await?;
        assert_eq!(
            seat(&pool, Some(RUN)).await??,
            ResumeSeatFacts {
                own_pane: Some(pane(LIVE_PANE, LIVE_TAB, Some("live"))),
                task_id: Some(TASK.to_string()),
                task_actionable: true,
                worktree_id: Some(WORKTREE.to_string()),
                clone_id: Some(CLONE.to_string()),
                ..single_run(placement(None))
            }
        );
        Ok(())
    })
}

#[test]
fn seat_walks_the_resume_chain_to_the_recorded_workspace_in_storage_order() -> Result<()> {
    with_db(async |pool| {
        seed_workspace(&pool).await?;
        insert_run(&pool, RUN, &previous(RUN2)).await?;
        insert_run(&pool, RUN2, &previous(RUN3)).await?;
        insert_run(&pool, RUN3, &placement(Some(RUN4))).await?;
        insert_run(&pool, RUN4, &json!({})).await?;
        assert_eq!(
            seat(&pool, Some(RUN)).await??,
            ResumeSeatFacts {
                latest_run_id: Some(RUN.to_string()),
                runs: vec![
                    run_row(RUN, previous(RUN2)),
                    run_row(RUN2, previous(RUN3)),
                    run_row(RUN3, placement(Some(RUN4))),
                ],
                workspace: Some(recorded_workspace()),
                ..ResumeSeatFacts::default()
            }
        );
        Ok(())
    })
}

#[test]
fn seat_decodes_metadata_stored_as_an_encoded_object() -> Result<()> {
    with_db(async |pool| {
        seed_workspace(&pool).await?;
        insert_run(&pool, RUN, &json!(previous(RUN2).to_string())).await?;
        insert_run(&pool, RUN2, &json!(placement(None).to_string())).await?;
        assert_eq!(
            seat(&pool, Some(RUN)).await??,
            ResumeSeatFacts {
                latest_run_id: Some(RUN.to_string()),
                runs: vec![run_row(RUN, previous(RUN2)), run_row(RUN2, placement(None))],
                workspace: Some(recorded_workspace()),
                ..ResumeSeatFacts::default()
            }
        );
        Ok(())
    })
}

#[test]
fn seat_drops_metadata_that_is_not_an_object() -> Result<()> {
    with_db(async |pool| {
        insert_run(&pool, RUN, &json!([previous(RUN2)])).await?;
        assert_eq!(
            seat(&pool, Some(RUN)).await??,
            ResumeSeatFacts {
                latest_run_id: Some(RUN.to_string()),
                runs: vec![ResumeSeatRun {
                    metadata: None,
                    ..run_row(RUN, json!({}))
                }],
                ..ResumeSeatFacts::default()
            }
        );
        Ok(())
    })
}

#[test]
fn seat_chain_stops_at_a_cycle() -> Result<()> {
    with_db(async |pool| {
        insert_run(&pool, RUN, &previous(RUN2)).await?;
        insert_run(&pool, RUN2, &previous(RUN)).await?;
        assert_eq!(
            seat(&pool, Some(RUN)).await??,
            ResumeSeatFacts {
                runs: vec![run_row(RUN, previous(RUN2)), run_row(RUN2, previous(RUN))],
                ..single_run(previous(RUN2))
            }
        );
        Ok(())
    })
}

#[test]
fn seat_chain_reads_at_most_thirty_two_runs() -> Result<()> {
    with_db(async |pool| {
        let chain: Vec<Uuid> = (0..40).map(|index| id(0x200 + index)).collect();
        for pair in chain.windows(2) {
            insert_run(&pool, pair[0], &previous(pair[1])).await?;
        }
        insert_run(&pool, chain[39], &json!({})).await?;
        assert_eq!(
            seat(&pool, Some(chain[0])).await??,
            ResumeSeatFacts {
                latest_run_id: Some(chain[0].to_string()),
                runs: chain
                    .windows(2)
                    .take(32)
                    .map(|pair| run_row(pair[0], previous(pair[1])))
                    .collect(),
                ..ResumeSeatFacts::default()
            }
        );
        Ok(())
    })
}

#[test]
fn seat_chain_stops_at_a_missing_predecessor() -> Result<()> {
    with_db(async |pool| {
        insert_run(&pool, RUN, &previous(ABSENT_RUN)).await?;
        assert_eq!(
            seat(&pool, Some(RUN)).await??,
            single_run(previous(ABSENT_RUN))
        );
        Ok(())
    })
}

#[test]
fn seat_predecessor_that_is_not_a_uuid_is_a_typed_error() -> Result<()> {
    with_db(async |pool| {
        insert_run(&pool, RUN, &json!({"resume_previous_run_id": "not-a-run"})).await?;
        let result = seat(&pool, Some(RUN)).await?;
        assert!(
            matches!(result, Err(ResumeFactReadError::MalformedId(_))),
            "{result:?}"
        );
        Ok(())
    })
}

#[test]
fn seat_recorded_workspace_that_is_not_a_uuid_is_a_typed_error() -> Result<()> {
    with_db(async |pool| {
        let metadata = json!({"placement": {"workspace_id": "not-a-workspace", "title": "seat"}});
        insert_run(&pool, RUN, &metadata).await?;
        let result = seat(&pool, Some(RUN)).await?;
        assert!(
            matches!(result, Err(ResumeFactReadError::MalformedId(_))),
            "{result:?}"
        );
        Ok(())
    })
}

#[test]
fn seat_placement_without_a_string_title_skips_the_workspace() -> Result<()> {
    with_db(async |pool| {
        seed_workspace(&pool).await?;
        let metadata = json!({"placement": {"workspace_id": WORKSPACE.to_string(), "title": 5}});
        insert_run(&pool, RUN, &metadata).await?;
        assert_eq!(seat(&pool, Some(RUN)).await??, single_run(metadata));
        Ok(())
    })
}

#[test]
fn seat_closed_task_is_not_actionable() -> Result<()> {
    with_db(async |pool| {
        insert_run(&pool, RUN, &json!({})).await?;
        insert_task(&pool, "closed_at = now(), closed_reason = 'done'").await?;
        assert_eq!(
            seat(&pool, Some(RUN)).await??,
            ResumeSeatFacts {
                task_id: Some(TASK.to_string()),
                ..single_run(json!({}))
            }
        );
        Ok(())
    })
}

#[test]
fn seat_escalated_task_is_not_actionable() -> Result<()> {
    with_db(async |pool| {
        insert_run(&pool, RUN, &json!({})).await?;
        insert_task(&pool, "escalated_at = now()").await?;
        assert_eq!(
            seat(&pool, Some(RUN)).await??,
            ResumeSeatFacts {
                task_id: Some(TASK.to_string()),
                ..single_run(json!({}))
            }
        );
        Ok(())
    })
}

#[test]
fn seat_task_that_is_not_found_is_not_actionable() -> Result<()> {
    with_db(async |pool| {
        owner_ddl(
            &pool,
            "ALTER TABLE agent_runs DROP CONSTRAINT agent_runs_task_id_fkey;",
        )
        .await?;
        insert_run(&pool, RUN, &json!({})).await?;
        batch(
            &pool,
            &format!("UPDATE agent_runs SET task_id = '{TASK}' WHERE id = '{RUN}';"),
        )
        .await?;
        assert_eq!(
            seat(&pool, Some(RUN)).await??,
            ResumeSeatFacts {
                task_id: Some(TASK.to_string()),
                ..single_run(json!({}))
            }
        );
        Ok(())
    })
}

#[test]
fn seat_read_failure_is_a_typed_error() -> Result<()> {
    with_db(async |pool| {
        insert_run(&pool, RUN, &placement(None)).await?;
        owner_ddl(
            &pool,
            "ALTER TABLE workspace_tabs RENAME TO workspace_tabs_hidden;",
        )
        .await?;
        let result = seat(&pool, Some(RUN)).await?;
        assert!(
            matches!(result, Err(ResumeFactReadError::Query(_))),
            "{result:?}"
        );
        Ok(())
    })
}

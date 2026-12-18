//! The holder's checkout evidence is compared again under the transfer lock. Release and
//! hand-off read the holder's stored rows before any lock and the probe judges them; the
//! transfer then reads the same rows again in one statement under its lock. Any change in
//! between, or a row of that evidence held by another writer, refuses the transfer with
//! `HolderCheckoutChanged` and writes nothing.

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_tasks::write::claim_transfer::{
    ActingAuthority, CheckoutProbe, CheckoutState, ClaimHandOff, ClaimRelease, ClaimScope,
    HolderEvidence, TransferError, TransferRefusal, Transferred, hand_off_claim, release_claim,
};
use serde_json::Value;
use tokio_postgres::Client;

use support::{BLOCKER, CHILD, FOREIGN, FOREIGN_PROJECT, PROJECT, with_database_url};

const MACHINE: &str = "30000000-0000-4000-8000-000000026740";
const OTHER_MACHINE: &str = "30000000-0000-4000-8000-000000026741";
const HOLDER: &str = "40000000-0000-4000-8000-000000026740";
const RECIPIENT: &str = "40000000-0000-4000-8000-000000026741";
const ACTOR: &str = "40000000-0000-4000-8000-000000026742";
const BYSTANDER: &str = "40000000-0000-4000-8000-000000026743";
const FENCE: &str = "task-claim-holder-evidence-test";
const REASON: &str = "synthetic reason";
const PRIMARY: &str = "/synthetic/primary";
const WORKTREE: &str = "/synthetic/worktree-child";
const LEAF: &str = "/synthetic/worktree-blocker";

/// The holder HOLDER claims CHILD and BLOCKER, with edits recorded for CHILD in its worktree.
/// The project's checkout on this machine is PRIMARY; CHILD and BLOCKER each have a worktree.
fn with_holder(test: impl AsyncFnOnce(Arc<Client>, Pool) -> Result<()>) -> Result<()> {
    with_database_url(async move |client, url| {
        client
            .execute(
                "INSERT INTO deployment_runtime(deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')",
                &[&FENCE],
            )
            .await?;
        client
            .batch_execute(&format!(
                "WITH owner AS (
                    INSERT INTO users (id, email, name, password_hash)
                    VALUES (gen_random_uuid(), 'holder-evidence@example.invalid', 'holder evidence', 'unused')
                    RETURNING id
                 )
                 INSERT INTO machines (id, owner_user_id)
                 SELECT m, id FROM owner, (VALUES ('{MACHINE}'::uuid), ('{OTHER_MACHINE}'::uuid)) AS v(m);
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                 VALUES ('{HOLDER}', 'holder', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active'),
                        ('{RECIPIENT}', 'recipient', '{MACHINE}', 'claude', '{PROJECT}', 2, 'active'),
                        ('{ACTOR}', 'actor', '{MACHINE}', 'claude', '{PROJECT}', 3, 'active'),
                        ('{BYSTANDER}', 'bystander', '{MACHINE}', 'claude', '{PROJECT}', 4, 'active');
                 INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ('{MACHINE}', '{PROJECT}', '{PRIMARY}');
                 INSERT INTO worktrees (id, project_id, machine_id, worktree_path, task_id, status)
                 VALUES (gen_random_uuid(), '{PROJECT}', '{MACHINE}', '{WORKTREE}', '{CHILD}', 'active'),
                        (gen_random_uuid(), '{PROJECT}', '{MACHINE}', '{LEAF}', '{BLOCKER}', 'active');
                 UPDATE tasks SET claimed_by_session_id = '{HOLDER}' WHERE id IN ('{CHILD}', '{BLOCKER}');
                 INSERT INTO session_tasks (session_id, task_id, action)
                 VALUES ('{HOLDER}', '{CHILD}', 'claimed'), ('{HOLDER}', '{BLOCKER}', 'claimed');
                 INSERT INTO session_variables (session_id, variables)
                 VALUES ('{HOLDER}', jsonb_build_object(
                     'active_task_id', '{CHILD}', 'task_claimed', true, 'task_has_commits', true,
                     'claimed_tasks', jsonb_build_object('{CHILD}', '#2', '{BLOCKER}', '#5'),
                     'task_edited_file_checkouts',
                         jsonb_build_object('{CHILD}', jsonb_build_object('{WORKTREE}', jsonb_build_array('a.rs'))))),
                        ('{BYSTANDER}', '{{}}'::jsonb)"
            ))
            .await?;
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-claim-holder-evidence-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(FENCE, 1));
        test(Arc::new(client), pool).await
    })
}

/// Every table the transfer or the evidence touches, as one value.
async fn snapshot(client: &Client) -> Result<Value> {
    Ok(client.query_one(
        "SELECT jsonb_build_object(
          'tasks', (SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY id), '[]'::jsonb) FROM tasks t),
          'sessions', (SELECT COALESCE(jsonb_agg(to_jsonb(s) ORDER BY id), '[]'::jsonb) FROM sessions s),
          'links', (SELECT COALESCE(jsonb_agg(to_jsonb(s) ORDER BY session_id, task_id, action), '[]'::jsonb) FROM session_tasks s),
          'variables', (SELECT COALESCE(jsonb_agg(to_jsonb(v) ORDER BY session_id), '[]'::jsonb) FROM session_variables v),
          'events', (SELECT COALESCE(jsonb_agg(to_jsonb(e) ORDER BY id), '[]'::jsonb) FROM task_lifecycle_events e),
          'checkouts', (SELECT COALESCE(jsonb_agg(to_jsonb(c) ORDER BY machine_id, project_id), '[]'::jsonb) FROM project_checkouts c),
          'worktrees', (SELECT COALESCE(jsonb_agg(to_jsonb(w) ORDER BY id), '[]'::jsonb) FROM worktrees w),
          'clones', (SELECT COALESCE(jsonb_agg(to_jsonb(c) ORDER BY id), '[]'::jsonb) FROM clones c))",
        &[],
    ).await?.get(0))
}

/// A clean probe that commits `change` while it inspects and keeps the snapshot taken right
/// after it.
struct Changing {
    client: Arc<Client>,
    change: String,
    after: Mutex<Option<Value>>,
}

impl Changing {
    fn new(client: &Arc<Client>, change: &str) -> Self {
        Self {
            client: client.clone(),
            change: change.to_owned(),
            after: Mutex::new(None),
        }
    }

    fn after(&self) -> Option<Value> {
        self.after.lock().ok().and_then(|after| after.clone())
    }
}

impl CheckoutProbe for Changing {
    fn holder_checkout<'a>(&'a self, evidence: &'a HolderEvidence) -> BoxFut<'a, CheckoutState> {
        Box::pin(async move {
            assert_eq!(evidence.holder(), HOLDER);
            let applied = self
                .client
                .batch_execute(&format!("SET lock_timeout = '2s'; {}", self.change))
                .await;
            assert!(applied.is_ok(), "the change failed: {applied:?}");
            let after = snapshot(&self.client).await.expect("snapshot after change");
            if let Ok(mut slot) = self.after.lock() {
                *slot = Some(after);
            }
            CheckoutState::Clean
        })
    }
}

fn acting(scope: &ClaimScope) -> ActingAuthority<'_> {
    ActingAuthority {
        session_id: ACTOR,
        local_machine_id: MACHINE,
        manage_task_claims: true,
        release_own_claim: false,
        scope,
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Release,
    HandOff,
}

async fn run(
    pool: &Pool,
    op: Op,
    task: &str,
    probe: &dyn CheckoutProbe,
) -> Result<Transferred, TransferError> {
    let scope = ClaimScope::default();
    let acting = acting(&scope);
    match op {
        Op::Release => {
            let request = ClaimRelease {
                task_id: task,
                holder: HOLDER,
                reason: REASON,
            };
            release_claim(pool, &acting, &request, Some(probe)).await
        }
        Op::HandOff => {
            let request = ClaimHandOff {
                task_id: task,
                holder: HOLDER,
                recipient: RECIPIENT,
                reason: REASON,
            };
            hand_off_claim(pool, &acting, &request, Some(probe)).await
        }
    }
}

fn changed(result: &Result<Transferred, TransferError>) -> bool {
    matches!(
        result,
        Err(TransferError::Refused(
            TransferRefusal::HolderCheckoutChanged
        ))
    )
}

/// Release, then hand-off, of CHILD with a probe that commits `change` while it inspects. Each
/// must refuse with `HolderCheckoutChanged` and leave the database exactly as the change left
/// it. Every change differs on each run, so the hand-off sees a fresh change too.
fn refuses_on(change: &str) -> Result<()> {
    with_holder(async |client, pool| {
        for op in [Op::Release, Op::HandOff] {
            let probe = Changing::new(&client, change);
            let result = run(&pool, op, CHILD, &probe).await;
            assert!(changed(&result), "{op:?} with `{change}`: {result:?}");
            let after = probe.after().context("the probe never ran")?;
            assert_eq!(
                snapshot(&client).await?,
                after,
                "{op:?} wrote after refusing"
            );
        }
        Ok(())
    })
}

#[test]
fn a_changed_ledger_refuses() -> Result<()> {
    refuses_on(&format!(
        "UPDATE session_variables SET variables = jsonb_set(variables,
             '{{task_edited_file_checkouts,{CHILD},{WORKTREE}}}',
             jsonb_build_array('a.rs', gen_random_uuid()::text))
         WHERE session_id = '{HOLDER}'"
    ))
}

#[test]
fn changed_claimed_tasks_refuse() -> Result<()> {
    refuses_on(&format!(
        "UPDATE session_variables SET variables = jsonb_set(variables, '{{claimed_tasks}}',
             (variables -> 'claimed_tasks') || jsonb_build_object(gen_random_uuid()::text, '#9'))
         WHERE session_id = '{HOLDER}'"
    ))
}

#[test]
fn a_moved_workspace_refuses() -> Result<()> {
    refuses_on(&format!(
        "UPDATE sessions SET workspace_path = '/synthetic/workspace-' || gen_random_uuid()
         WHERE id = '{HOLDER}'"
    ))
}

#[test]
fn a_registration_whose_status_changes_refuses() -> Result<()> {
    refuses_on(&format!(
        "UPDATE worktrees
         SET status = CASE WHEN status = 'active' THEN 'deleting' ELSE 'active' END
         WHERE worktree_path = '{WORKTREE}'"
    ))
}

/// A clone registered at the worktree's path gives that path a second owner. A machine
/// registers one clone per path, so each run toggles it.
#[test]
fn a_new_clone_of_the_same_checkout_refuses() -> Result<()> {
    refuses_on(&format!(
        "WITH gone AS (DELETE FROM clones WHERE clone_path = '{WORKTREE}' RETURNING id)
         INSERT INTO clones (id, project_id, machine_id, clone_path, task_id, status)
         SELECT gen_random_uuid(), '{PROJECT}', '{MACHINE}', '{WORKTREE}', '{CHILD}', 'active'
         WHERE NOT EXISTS (SELECT 1 FROM gone)"
    ))
}

#[test]
fn a_moved_project_checkout_refuses() -> Result<()> {
    refuses_on(&format!(
        "UPDATE project_checkouts SET root_path = '/synthetic/primary-' || gen_random_uuid()
         WHERE machine_id = '{MACHINE}' AND project_id = '{PROJECT}'"
    ))
}

/// A registered task that gains a child is no longer a leaf, so its worktree no longer belongs
/// to it. Each run toggles that child.
#[test]
fn a_registered_task_that_gains_or_loses_a_child_refuses() -> Result<()> {
    refuses_on(&format!(
        "WITH gone AS (DELETE FROM tasks WHERE parent_task_id = '{BLOCKER}' RETURNING id)
         INSERT INTO tasks (id, project_id, title, validation_criteria, parent_task_id)
         SELECT gen_random_uuid(), '{PROJECT}', 'new child', 'fixture', '{BLOCKER}'
         WHERE NOT EXISTS (SELECT 1 FROM gone)"
    ))
}

/// A registration of the holder's recorded root on another machine is an alias of that root.
/// Each run toggles it.
#[test]
fn an_alias_of_the_recorded_root_refuses() -> Result<()> {
    refuses_on(&format!(
        "WITH gone AS (DELETE FROM worktrees WHERE machine_id = '{OTHER_MACHINE}' RETURNING id)
         INSERT INTO worktrees (id, project_id, machine_id, worktree_path, task_id, status)
         SELECT gen_random_uuid(), '{PROJECT}', '{OTHER_MACHINE}', '{WORKTREE}', NULL, 'active'
         WHERE NOT EXISTS (SELECT 1 FROM gone)"
    ))
}

/// A clean probe that changes nothing.
struct Clean;

impl CheckoutProbe for Clean {
    fn holder_checkout<'a>(&'a self, _evidence: &'a HolderEvidence) -> BoxFut<'a, CheckoutState> {
        Box::pin(async { CheckoutState::Clean })
    }
}

/// Another writer holding a row of the evidence refuses the transfer at once, rather than
/// waiting on it or skipping it, and nothing is written. Once that writer is gone, the same
/// transfer goes through.
#[test]
fn a_contended_evidence_row_refuses_promptly() -> Result<()> {
    with_holder(async |client, pool| {
        let locks = [
            format!("SELECT 1 FROM worktrees WHERE worktree_path = '{WORKTREE}' FOR UPDATE"),
            format!(
                "SELECT 1 FROM project_checkouts
                 WHERE machine_id = '{MACHINE}' AND project_id = '{PROJECT}' FOR UPDATE"
            ),
        ];
        for lock in &locks {
            for op in [Op::Release, Op::HandOff] {
                let before = snapshot(&client).await?;
                client.batch_execute(&format!("BEGIN; {lock}")).await?;
                let result =
                    tokio::time::timeout(Duration::from_secs(10), run(&pool, op, CHILD, &Clean))
                        .await;
                client.batch_execute("ROLLBACK").await?;
                let result = result.context("the transfer waited on the held row")?;
                assert!(changed(&result), "{op:?} under `{lock}`: {result:?}");
                assert_eq!(
                    snapshot(&client).await?,
                    before,
                    "{op:?} wrote under `{lock}`"
                );
            }
        }
        let released = run(&pool, Op::Release, CHILD, &Clean).await;
        assert!(
            released.is_ok(),
            "release once the writer left: {released:?}"
        );
        Ok(())
    })
}

/// Writes outside the holder's evidence change nothing it compares: another session's
/// variables, another project's registrations, another machine's registration of an unrelated
/// path and an unrelated task. Release of CHILD and hand-off of BLOCKER both go through.
#[test]
fn unrelated_writes_leave_the_transfer_alone() -> Result<()> {
    with_holder(async |client, pool| {
        let unrelated = format!(
            "UPDATE session_variables SET variables = jsonb_build_object('noise', gen_random_uuid()::text)
             WHERE session_id = '{BYSTANDER}';
             INSERT INTO clones (id, project_id, machine_id, clone_path, task_id, status)
             VALUES (gen_random_uuid(), '{FOREIGN_PROJECT}', '{MACHINE}',
                     '/synthetic/foreign-' || gen_random_uuid(), '{FOREIGN}', 'active');
             INSERT INTO worktrees (id, project_id, machine_id, worktree_path, task_id, status)
             VALUES (gen_random_uuid(), '{PROJECT}', '{OTHER_MACHINE}',
                     '/synthetic/elsewhere-' || gen_random_uuid(), NULL, 'active');
             UPDATE tasks SET title = 'renamed ' || gen_random_uuid() WHERE id = '{FOREIGN}'"
        );
        for (op, task) in [(Op::Release, CHILD), (Op::HandOff, BLOCKER)] {
            let probe = Changing::new(&client, &unrelated);
            let result = run(&pool, op, task, &probe).await;
            assert!(result.is_ok(), "{op:?} of {task}: {result:?}");
        }
        Ok(())
    })
}

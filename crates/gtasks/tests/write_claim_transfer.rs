//! Dormant release and hand-off of a held claim (_claim_release.py at fa7fa2a83f). Every
//! refusal leaves tasks, sessions, links, variables and lifecycle events unchanged.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_tasks::write::claim_transfer::{
    ActingAuthority, CheckoutProbe, CheckoutState, ClaimHandOff, ClaimRelease, ClaimScope,
    TransferError, TransferRefusal, Transferred, hand_off_claim, release_claim,
};
use gobby_tasks::write::claims::{Claim, ClaimMode, ClaimPath, claim_task};
use serde_json::{Value, json};
use tokio_postgres::Client;

use support::{CHILD, FOREIGN, FOREIGN_PROJECT, PROJECT, ROOT, with_database_url};

const MACHINE: &str = "30000000-0000-4000-8000-000000000001";
const OTHER_MACHINE: &str = "30000000-0000-4000-8000-000000000002";
const FIRST: &str = "40000000-0000-4000-8000-000000000001";
const SECOND: &str = "40000000-0000-4000-8000-000000000002";
const PIPELINE: &str = "40000000-0000-4000-8000-000000000003";
const ACTOR: &str = "40000000-0000-4000-8000-000000000004";
const LINEAGE_SEAT: &str = "40000000-0000-4000-8000-000000000005";
const REMOTE: &str = "40000000-0000-4000-8000-000000000006";
const OUTSIDER: &str = "40000000-0000-4000-8000-000000000007";
const MISSING: &str = "40000000-0000-4000-8000-0000000000ff";
const FENCE: &str = "task-claim-transfer-test";
const REASON: &str = "synthetic reason";

fn with_transfers(test: impl AsyncFnOnce(Arc<Client>, Pool) -> Result<()>) -> Result<()> {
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
                    VALUES (gen_random_uuid(), 'claim-transfer@example.invalid', 'claim transfer', 'unused')
                    RETURNING id
                 )
                 INSERT INTO machines (id, owner_user_id)
                 SELECT m, id FROM owner, (VALUES ('{MACHINE}'::uuid), ('{OTHER_MACHINE}'::uuid)) AS v(m);
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                 VALUES ('{FIRST}', 'first', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active'),
                        ('{SECOND}', 'second', '{MACHINE}', 'claude', '{PROJECT}', 2, 'active'),
                        ('{PIPELINE}', 'pipeline', '{MACHINE}', 'pipeline', '{PROJECT}', 3, 'active'),
                        ('{ACTOR}', 'actor', '{MACHINE}', 'claude', '{PROJECT}', 4, 'active'),
                        ('{REMOTE}', 'remote', '{OTHER_MACHINE}', 'claude', '{PROJECT}', 6, 'active'),
                        ('{OUTSIDER}', 'outsider', '{MACHINE}', 'claude', '{FOREIGN_PROJECT}', 1, 'active');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status,
                                       parent_session_id)
                 VALUES ('{LINEAGE_SEAT}', 'lineage', '{MACHINE}', 'claude', '{PROJECT}', 5, 'active',
                         '{PIPELINE}')"
            ))
            .await?;
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-claim-transfer-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(FENCE, 1));
        test(Arc::new(client), pool).await
    })
}

/// A probe that answers one fixed state and counts its calls.
struct Scripted {
    state: CheckoutState,
    calls: AtomicUsize,
}

fn scripted(state: CheckoutState) -> Scripted {
    Scripted {
        state,
        calls: AtomicUsize::new(0),
    }
}

impl CheckoutProbe for Scripted {
    fn holder_checkout<'a>(
        &'a self,
        _holder: &'a str,
        _task_id: &'a str,
    ) -> BoxFut<'a, CheckoutState> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let state = self.state.clone();
        Box::pin(async move { state })
    }
}

/// A clean probe that moves the claim to another session while it inspects.
struct Contended {
    client: Arc<Client>,
}

impl CheckoutProbe for Contended {
    fn holder_checkout<'a>(
        &'a self,
        _holder: &'a str,
        task_id: &'a str,
    ) -> BoxFut<'a, CheckoutState> {
        Box::pin(async move {
            let moved = self
                .client
                .execute(
                    "UPDATE tasks SET claimed_by_session_id=$1::text::uuid WHERE id=$2::text::uuid",
                    &[&PIPELINE, &task_id],
                )
                .await;
            assert!(
                matches!(moved, Ok(1)),
                "contention update did not apply within the lock timeout: the probe ran under the task lock"
            );
            CheckoutState::Clean
        })
    }
}

fn acting<'a>(session_id: &'a str, scope: &'a ClaimScope) -> ActingAuthority<'a> {
    ActingAuthority {
        session_id,
        local_machine_id: MACHINE,
        manage_task_claims: true,
        release_own_claim: false,
        scope,
    }
}

fn release<'a>(task_id: &'a str, holder: &'a str) -> ClaimRelease<'a> {
    ClaimRelease {
        task_id,
        holder,
        reason: REASON,
    }
}

fn hand_off<'a>(task_id: &'a str, holder: &'a str, recipient: &'a str) -> ClaimHandOff<'a> {
    ClaimHandOff {
        task_id,
        holder,
        recipient,
        reason: REASON,
    }
}

#[derive(Clone, Copy)]
enum Op<'a> {
    Release(ClaimRelease<'a>),
    HandOff(ClaimHandOff<'a>),
}

async fn run(
    pool: &Pool,
    acting: &ActingAuthority<'_>,
    op: Op<'_>,
    probe: Option<&dyn CheckoutProbe>,
) -> Result<Transferred, TransferError> {
    match op {
        Op::Release(request) => release_claim(pool, acting, &request, probe).await,
        Op::HandOff(request) => hand_off_claim(pool, acting, &request, probe).await,
    }
}

async fn snapshot(client: &Client) -> Result<Value> {
    Ok(client.query_one(
        "SELECT jsonb_build_object(
          'tasks', (SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY id), '[]'::jsonb) FROM tasks t),
          'sessions', (SELECT COALESCE(jsonb_agg(to_jsonb(s) ORDER BY id), '[]'::jsonb) FROM sessions s),
          'links', (SELECT COALESCE(jsonb_agg(to_jsonb(s) ORDER BY session_id, task_id, action), '[]'::jsonb) FROM session_tasks s),
          'variables', (SELECT COALESCE(jsonb_agg(to_jsonb(v) ORDER BY session_id), '[]'::jsonb) FROM session_variables v),
          'events', (SELECT COALESCE(jsonb_agg(to_jsonb(e) ORDER BY id), '[]'::jsonb) FROM task_lifecycle_events e))",
        &[],
    ).await?.get(0))
}

async fn owner(client: &Client, task: &str) -> Result<Option<String>> {
    Ok(client
        .query_one(
            "SELECT claimed_by_session_id::text FROM tasks WHERE id=$1::text::uuid",
            &[&task],
        )
        .await?
        .get(0))
}

async fn variables(client: &Client, session: &str) -> Result<Value> {
    Ok(client
        .query_opt(
            "SELECT variables FROM session_variables WHERE session_id=$1::text::uuid",
            &[&session],
        )
        .await?
        .map_or(Value::Null, |row| row.get(0)))
}

async fn links(client: &Client, task: &str) -> Result<Value> {
    Ok(client.query_one(
        "SELECT COALESCE(jsonb_agg(jsonb_build_array(session_id, action) ORDER BY session_id, action COLLATE \"C\"), '[]'::jsonb)
         FROM session_tasks WHERE task_id=$1::text::uuid", &[&task]
    ).await?.get(0))
}

/// The newest transfer event: id, from state, to state, reason and actor.
async fn last_transfer_event(client: &Client, task: &str) -> Result<(i32, Value)> {
    let row = client
        .query_opt(
            "SELECT id, jsonb_build_array(from_state, to_state, reason, by_actor)
             FROM task_lifecycle_events
             WHERE task_id=$1::text::uuid AND from_state = 'claim:held'
             ORDER BY id DESC LIMIT 1",
            &[&task],
        )
        .await?
        .context("no transfer event recorded")?;
    Ok((row.get(0), row.get(1)))
}

/// `holder` claims `task` with its projection, as an ordinary claim leaves it. A holder's
/// later claim joins its one projection: every claimed task keeps its `#N` reference and the
/// newest becomes active.
async fn seed_claim(client: &Client, task: &str, holder: &str) -> Result<()> {
    client
        .execute(
            "UPDATE tasks SET claimed_by_session_id=$1::text::uuid WHERE id=$2::text::uuid",
            &[&holder, &task],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_tasks(session_id, task_id, action)
             VALUES ($1::text::uuid, $2::text::uuid, 'claimed')",
            &[&holder, &task],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_variables(session_id, variables)
             SELECT $1::text::uuid, jsonb_build_object(
                 'active_task_id', $2::text, 'task_claimed', true, 'task_has_commits', true,
                 'claimed_tasks', jsonb_build_object($2::text, '#' || seq_num))
             FROM tasks WHERE id = $2::text::uuid
             ON CONFLICT (session_id) DO UPDATE SET variables = session_variables.variables
                 || jsonb_build_object(
                     'active_task_id', $2::text, 'task_claimed', true, 'task_has_commits', true,
                     'claimed_tasks', (session_variables.variables -> 'claimed_tasks')
                         || (EXCLUDED.variables -> 'claimed_tasks'))",
            &[&holder, &task],
        )
        .await?;
    Ok(())
}

fn refused_with(result: &Result<Transferred, TransferError>, expected: &TransferRefusal) -> bool {
    matches!(result, Err(TransferError::Refused(refusal)) if refusal == expected)
}

#[test]
fn coordinator_release_clears_the_claim_and_records_the_actor() -> Result<()> {
    with_transfers(async |client, pool| {
        seed_claim(&client, ROOT, FIRST).await?;
        let scope = ClaimScope::default();
        let clean = scripted(CheckoutState::Clean);
        let released = run(
            &pool,
            &acting(ACTOR, &scope),
            Op::Release(release(ROOT, FIRST)),
            Some(&clean),
        )
        .await;
        let Ok(released) = released else {
            anyhow::bail!("coordinator release refused: {released:?}");
        };
        assert_eq!(released.task["claimed_by_session_id"], Value::Null);
        assert_eq!(owner(&client, ROOT).await?, None);
        let prior = variables(&client, FIRST).await?;
        assert_eq!(prior["claimed_tasks"], json!({}));
        assert_eq!(prior["task_claimed"], false);
        assert_eq!(prior["active_task_id"], Value::Null);
        assert_eq!(links(&client, ROOT).await?, json!([[FIRST, "claimed"]]));
        let (event_id, event) = last_transfer_event(&client, ROOT).await?;
        assert_eq!(released.event_id, event_id);
        assert_eq!(
            event,
            json!([
                "claim:held",
                "claim:released",
                format!("Released claim held by {FIRST}: {REASON}"),
                ACTOR
            ])
        );
        assert_eq!(clean.calls.load(Ordering::SeqCst), 1);
        Ok(())
    })
}

#[test]
fn holder_releases_its_own_claim_under_an_own_claim_scope() -> Result<()> {
    with_transfers(async |client, pool| {
        seed_claim(&client, ROOT, FIRST).await?;
        let scope = ClaimScope {
            own_claim_only: true,
            ..ClaimScope::default()
        };
        let own = ActingAuthority {
            manage_task_claims: false,
            release_own_claim: true,
            ..acting(FIRST, &scope)
        };
        let clean = scripted(CheckoutState::Clean);
        let released = run(&pool, &own, Op::Release(release(ROOT, FIRST)), Some(&clean)).await;
        ensure!(released.is_ok(), "own release refused: {released:?}");
        assert_eq!(owner(&client, ROOT).await?, None);
        let (_, event) = last_transfer_event(&client, ROOT).await?;
        assert_eq!(event[3], FIRST);
        Ok(())
    })
}

#[test]
fn hand_off_moves_the_claim_and_records_the_actor() -> Result<()> {
    with_transfers(async |client, pool| {
        seed_claim(&client, ROOT, FIRST).await?;
        let scope = ClaimScope::default();
        let clean = scripted(CheckoutState::Clean);
        let handed = run(
            &pool,
            &acting(ACTOR, &scope),
            Op::HandOff(hand_off(ROOT, FIRST, SECOND)),
            Some(&clean),
        )
        .await;
        let Ok(handed) = handed else {
            anyhow::bail!("hand-off refused: {handed:?}");
        };
        assert_eq!(handed.task["claimed_by_session_id"], SECOND);
        assert_eq!(owner(&client, ROOT).await?.as_deref(), Some(SECOND));
        let prior = variables(&client, FIRST).await?;
        assert_eq!(prior["claimed_tasks"], json!({}));
        assert_eq!(prior["task_claimed"], false);
        let recipient = variables(&client, SECOND).await?;
        assert_eq!(recipient["claimed_tasks"], json!({(ROOT): "#1"}));
        assert_eq!(recipient["active_task_id"], ROOT);
        assert_eq!(recipient["task_claimed"], true);
        assert_eq!(
            links(&client, ROOT).await?,
            json!([
                [FIRST, "claimed"],
                [SECOND, "claim_handed"],
                [SECOND, "claimed"]
            ])
        );
        let (event_id, event) = last_transfer_event(&client, ROOT).await?;
        assert_eq!(handed.event_id, event_id);
        assert_eq!(
            event,
            json!([
                "claim:held",
                "claim:handed_off",
                format!("Handed claim from {FIRST} to {SECOND}: {REASON}"),
                ACTOR
            ])
        );
        assert_eq!(clean.calls.load(Ordering::SeqCst), 1);
        Ok(())
    })
}

#[test]
fn pipeline_descendant_can_claim_release_and_receive_handoff() -> Result<()> {
    with_transfers(async |client, pool| {
        let ordinary = claim_task(
            &pool,
            &Claim {
                task_id: CHILD,
                session_id: LINEAGE_SEAT,
                mode: ClaimMode::Guarded,
                path: ClaimPath::Agent,
                handed: false,
            },
        )
        .await;
        ensure!(
            ordinary.is_ok(),
            "pipeline descendant claim refused: {ordinary:?}"
        );
        assert_eq!(owner(&client, CHILD).await?.as_deref(), Some(LINEAGE_SEAT));

        let scope = ClaimScope::default();
        let clean = scripted(CheckoutState::Clean);
        let released = run(
            &pool,
            &acting(ACTOR, &scope),
            Op::Release(release(CHILD, LINEAGE_SEAT)),
            Some(&clean),
        )
        .await;
        ensure!(
            released.is_ok(),
            "pipeline descendant release refused: {released:?}"
        );
        assert_eq!(owner(&client, CHILD).await?, None);

        seed_claim(&client, ROOT, FIRST).await?;
        let handed = run(
            &pool,
            &acting(ACTOR, &scope),
            Op::HandOff(hand_off(ROOT, FIRST, LINEAGE_SEAT)),
            Some(&clean),
        )
        .await;
        ensure!(handed.is_ok(), "lineage hand-off refused: {handed:?}");
        assert_eq!(owner(&client, ROOT).await?.as_deref(), Some(LINEAGE_SEAT));
        Ok(())
    })
}

#[test]
fn declared_scope_admits_an_assigned_run_and_a_matching_type_and_category() -> Result<()> {
    with_transfers(async |client, pool| {
        seed_claim(&client, ROOT, FIRST).await?;
        client
            .execute(
                "UPDATE tasks SET category='code' WHERE id=$1::text::uuid",
                &[&ROOT],
            )
            .await?;
        client
            .execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, status, prompt, task_id)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3::text::uuid, 'codex', 'running', 'fixture', $4::text::uuid)",
                &[&MACHINE, &SECOND, &ACTOR, &ROOT],
            )
            .await?;
        let scope = ClaimScope {
            task_types: Some(vec!["task".into()]),
            categories: Some(vec!["code".into()]),
            own_claim_only: false,
            assigned_only: true,
        };
        let clean = scripted(CheckoutState::Clean);
        let handed = run(
            &pool,
            &acting(ACTOR, &scope),
            Op::HandOff(hand_off(ROOT, FIRST, SECOND)),
            Some(&clean),
        )
        .await;
        ensure!(handed.is_ok(), "scoped hand-off refused: {handed:?}");
        assert_eq!(owner(&client, ROOT).await?.as_deref(), Some(SECOND));
        Ok(())
    })
}

/// Python resolves the recipient with no status filter (_claim_release.py:309-325,
/// session_resolution.py:48-110), and
/// neither `transfer_task_claim` (:228-286) nor the storage claim (_transitions.py:142-235)
/// reads session status.
#[test]
fn hand_off_reaches_an_inactive_recipient() -> Result<()> {
    with_transfers(async |client, pool| {
        seed_claim(&client, ROOT, FIRST).await?;
        client
            .execute(
                "UPDATE sessions SET status='expired' WHERE id=$1::text::uuid",
                &[&SECOND],
            )
            .await?;
        let scope = ClaimScope::default();
        let clean = scripted(CheckoutState::Clean);
        let handed = run(
            &pool,
            &acting(ACTOR, &scope),
            Op::HandOff(hand_off(ROOT, FIRST, SECOND)),
            Some(&clean),
        )
        .await;
        ensure!(
            handed.is_ok(),
            "inactive-recipient hand-off refused: {handed:?}"
        );
        assert_eq!(owner(&client, ROOT).await?.as_deref(), Some(SECOND));
        assert_eq!(variables(&client, SECOND).await?["active_task_id"], ROOT);
        Ok(())
    })
}

/// One refused request: the acting facts, the operation and the expected refusal.
struct Refused<'a> {
    name: &'static str,
    acting: ActingAuthority<'a>,
    op: Op<'a>,
    expected: TransferRefusal,
}

async fn assert_refusals(
    client: &Client,
    pool: &Pool,
    cases: &[Refused<'_>],
    probe: Option<&dyn CheckoutProbe>,
) -> Result<()> {
    for case in cases {
        let before = snapshot(client).await?;
        let result = run(pool, &case.acting, case.op, probe).await;
        assert!(
            refused_with(&result, &case.expected),
            "{}: expected {:?}, got {result:?}",
            case.name,
            case.expected
        );
        assert_eq!(snapshot(client).await?, before, "{} wrote rows", case.name);
    }
    Ok(())
}

#[test]
fn refusals_before_the_task_lock_write_nothing() -> Result<()> {
    with_transfers(async |client, pool| {
        seed_claim(&client, ROOT, FIRST).await?;
        seed_claim(&client, FOREIGN, FIRST).await?;
        seed_claim(&client, CHILD, REMOTE).await?;
        let open = ClaimScope::default();
        let own_only = ClaimScope {
            own_claim_only: true,
            ..ClaimScope::default()
        };
        let assigned = ClaimScope {
            assigned_only: true,
            ..ClaimScope::default()
        };
        let other_type = ClaimScope {
            task_types: Some(vec!["epic".into()]),
            ..ClaimScope::default()
        };
        let other_category = ClaimScope {
            categories: Some(vec!["code".into()]),
            ..ClaimScope::default()
        };
        let coordinator = acting(ACTOR, &open);
        let ungranted = ActingAuthority {
            manage_task_claims: false,
            ..coordinator
        };
        let own_grant = ActingAuthority {
            manage_task_claims: false,
            release_own_claim: true,
            ..coordinator
        };
        let elsewhere = ActingAuthority {
            local_machine_id: OTHER_MACHINE,
            ..coordinator
        };
        let blank = ClaimRelease {
            reason: "  \t",
            ..release(ROOT, FIRST)
        };
        let blank_hand_off = ClaimHandOff {
            reason: " ",
            ..hand_off(ROOT, FIRST, SECOND)
        };
        let release_root = Op::Release(release(ROOT, FIRST));
        let hand_off_root = Op::HandOff(hand_off(ROOT, FIRST, SECOND));
        use TransferRefusal::{ClaimAuthorityRequired, CoordinatorRequired};
        let cases = [
            Refused {
                name: "blank release reason",
                acting: coordinator,
                op: Op::Release(blank),
                expected: TransferRefusal::ReasonRequired,
            },
            Refused {
                name: "blank hand-off reason",
                acting: coordinator,
                op: Op::HandOff(blank_hand_off),
                expected: TransferRefusal::ReasonRequired,
            },
            Refused {
                name: "unknown acting session",
                acting: acting(MISSING, &open),
                op: release_root,
                expected: TransferRefusal::SessionRequired,
            },
            Refused {
                name: "release without a grant",
                acting: ungranted,
                op: release_root,
                expected: CoordinatorRequired,
            },
            Refused {
                name: "hand-off without a grant",
                acting: ungranted,
                op: hand_off_root,
                expected: ClaimAuthorityRequired,
            },
            Refused {
                name: "own release by a non-holder",
                acting: own_grant,
                op: release_root,
                expected: CoordinatorRequired,
            },
            Refused {
                name: "hand-off under an own-claim scope",
                acting: acting(ACTOR, &own_only),
                op: hand_off_root,
                expected: ClaimAuthorityRequired,
            },
            Refused {
                name: "release under an own-claim scope",
                acting: acting(ACTOR, &own_only),
                op: release_root,
                expected: CoordinatorRequired,
            },
            Refused {
                name: "hand-off without an assigned run",
                acting: acting(ACTOR, &assigned),
                op: hand_off_root,
                expected: ClaimAuthorityRequired,
            },
            Refused {
                name: "release outside the type scope",
                acting: acting(ACTOR, &other_type),
                op: release_root,
                expected: CoordinatorRequired,
            },
            Refused {
                name: "hand-off outside the category scope",
                acting: acting(ACTOR, &other_category),
                op: hand_off_root,
                expected: ClaimAuthorityRequired,
            },
            Refused {
                name: "release from another machine",
                acting: elsewhere,
                op: release_root,
                expected: CoordinatorRequired,
            },
            Refused {
                name: "hand-off from another machine",
                acting: elsewhere,
                op: hand_off_root,
                expected: ClaimAuthorityRequired,
            },
            Refused {
                name: "release of a foreign-project task",
                acting: coordinator,
                op: Op::Release(release(FOREIGN, FIRST)),
                expected: CoordinatorRequired,
            },
            Refused {
                name: "hand-off of a foreign-project task",
                acting: coordinator,
                op: Op::HandOff(hand_off(FOREIGN, FIRST, SECOND)),
                expected: ClaimAuthorityRequired,
            },
            Refused {
                name: "release of a holder on another machine",
                acting: coordinator,
                op: Op::Release(release(CHILD, REMOTE)),
                expected: CoordinatorRequired,
            },
            Refused {
                name: "hand-off to another machine",
                acting: coordinator,
                op: Op::HandOff(hand_off(ROOT, FIRST, REMOTE)),
                expected: TransferRefusal::ParticipantScope,
            },
            Refused {
                name: "hand-off to another project",
                acting: coordinator,
                op: Op::HandOff(hand_off(ROOT, FIRST, OUTSIDER)),
                expected: TransferRefusal::ParticipantScope,
            },
            Refused {
                name: "hand-off from another machine's holder",
                acting: coordinator,
                op: Op::HandOff(hand_off(CHILD, REMOTE, SECOND)),
                expected: TransferRefusal::ParticipantScope,
            },
        ];
        let clean = scripted(CheckoutState::Clean);
        assert_refusals(&client, &pool, &cases, Some(&clean)).await
    })
}

#[test]
fn stale_closed_and_same_seat_refusals_write_nothing() -> Result<()> {
    with_transfers(async |client, pool| {
        seed_claim(&client, ROOT, FIRST).await?;
        seed_claim(&client, CHILD, FIRST).await?;
        client
            .execute(
                "UPDATE tasks SET closed_at=now(), closed_reason='done' WHERE id=$1::text::uuid",
                &[&CHILD],
            )
            .await?;
        let open = ClaimScope::default();
        let coordinator = acting(ACTOR, &open);
        let cases = [
            Refused {
                name: "release naming a non-holder",
                acting: coordinator,
                op: Op::Release(release(ROOT, SECOND)),
                expected: TransferRefusal::StaleHolder,
            },
            Refused {
                name: "hand-off naming a non-holder",
                acting: coordinator,
                op: Op::HandOff(hand_off(ROOT, SECOND, FIRST)),
                expected: TransferRefusal::StaleHolder,
            },
            Refused {
                name: "release of a closed task",
                acting: coordinator,
                op: Op::Release(release(CHILD, FIRST)),
                expected: TransferRefusal::StaleHolder,
            },
            Refused {
                name: "hand-off of a closed task",
                acting: coordinator,
                op: Op::HandOff(hand_off(CHILD, FIRST, SECOND)),
                expected: TransferRefusal::StaleHolder,
            },
            Refused {
                name: "hand-off to the holder",
                acting: coordinator,
                op: Op::HandOff(hand_off(ROOT, FIRST, FIRST)),
                expected: TransferRefusal::SameSeat,
            },
        ];
        let clean = scripted(CheckoutState::Clean);
        assert_refusals(&client, &pool, &cases, Some(&clean)).await
    })
}

#[test]
fn checkout_refusals_write_nothing_and_an_unbound_probe_refuses() -> Result<()> {
    with_transfers(async |client, pool| {
        seed_claim(&client, ROOT, FIRST).await?;
        let open = ClaimScope::default();
        let coordinator = acting(ACTOR, &open);
        let dirty_paths = vec!["/synthetic/root/synthetic.rs".to_owned()];
        let unresolved = [
            Refused {
                name: "release unresolved",
                acting: coordinator,
                op: Op::Release(release(ROOT, FIRST)),
                expected: TransferRefusal::CheckoutUnresolved,
            },
            Refused {
                name: "hand-off unresolved",
                acting: coordinator,
                op: Op::HandOff(hand_off(ROOT, FIRST, SECOND)),
                expected: TransferRefusal::CheckoutUnresolved,
            },
        ];
        let dirty = [
            Refused {
                name: "release dirty",
                acting: coordinator,
                op: Op::Release(release(ROOT, FIRST)),
                expected: TransferRefusal::Uncommitted(dirty_paths.clone()),
            },
            Refused {
                name: "hand-off dirty",
                acting: coordinator,
                op: Op::HandOff(hand_off(ROOT, FIRST, SECOND)),
                expected: TransferRefusal::Uncommitted(dirty_paths.clone()),
            },
        ];
        assert_refusals(&client, &pool, &unresolved, None).await?;
        let probe = scripted(CheckoutState::Unresolved);
        assert_refusals(&client, &pool, &unresolved, Some(&probe)).await?;
        assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
        let probe = scripted(CheckoutState::Dirty(dirty_paths));
        assert_refusals(&client, &pool, &dirty, Some(&probe)).await?;
        assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
        Ok(())
    })
}

#[test]
fn a_claim_moved_during_the_probe_refuses_as_stale() -> Result<()> {
    with_transfers(async |client, pool| {
        seed_claim(&client, ROOT, FIRST).await?;
        // A probe that runs under the task row lock makes the contention update wait on it;
        // the bound turns that wait into a prompt failure.
        client.batch_execute("SET lock_timeout = '2s'").await?;
        let open = ClaimScope::default();
        let contended = Contended {
            client: Arc::clone(&client),
        };
        let holder_before = variables(&client, FIRST).await?;
        let links_before = links(&client, ROOT).await?;
        for op in [
            Op::HandOff(hand_off(ROOT, FIRST, SECOND)),
            Op::Release(release(ROOT, FIRST)),
        ] {
            client
                .execute(
                    "UPDATE tasks SET claimed_by_session_id=$1::text::uuid WHERE id=$2::text::uuid",
                    &[&FIRST, &ROOT],
                )
                .await?;
            let result = run(&pool, &acting(ACTOR, &open), op, Some(&contended)).await;
            assert!(
                refused_with(&result, &TransferRefusal::StaleHolder),
                "contended transfer: {result:?}"
            );
            assert_eq!(owner(&client, ROOT).await?.as_deref(), Some(PIPELINE));
            assert_eq!(variables(&client, FIRST).await?, holder_before);
            assert_eq!(variables(&client, SECOND).await?, Value::Null);
            assert_eq!(links(&client, ROOT).await?, links_before);
            let events: i64 = client
                .query_one(
                    "SELECT count(*) FROM task_lifecycle_events WHERE task_id=$1::text::uuid",
                    &[&ROOT],
                )
                .await?
                .get(0);
            assert_eq!(events, 0);
        }
        Ok(())
    })
}

// The final authorization is a point in time inside the write transaction, after the
// recipient, task-row and session-variable transfer locks: participant identity read there
// is held through commit and the acting session's newest active run is read there. A
// revocation committed while the transfer waits on the transfer lock refuses it. The cases
// below pin that order only: a second transaction holds the holder's transfer key, the
// exact backend blocked on it is observed, and the revocation commits with the lock release.

/// The advisory key `SessionVariableTransfer` takes for `session` (gcore
/// session_variables.rs:30-31), locked with `pg_advisory_xact_lock(hashtext(key))`.
fn transfer_key(session: &str) -> String {
    format!("session_variable:{session}")
}

/// The one backend of this database waiting on `key` and blocked by this session.
async fn blocked_backend(client: &Client, key: &str) -> Result<i32> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let rows = client
            .query(
                "SELECT l.pid FROM pg_locks l
                 WHERE l.locktype = 'advisory' AND NOT l.granted AND l.objsubid = 1
                   AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database())
                   AND l.classid = ((hashtext($1)::bigint >> 32) & 4294967295)::oid
                   AND l.objid = (hashtext($1)::bigint & 4294967295)::oid",
                &[&key],
            )
            .await?;
        if let [row] = rows.as_slice() {
            let pid: i32 = row.get(0);
            let blocked: bool = client
                .query_one(
                    "SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))",
                    &[&pid],
                )
                .await?
                .get(0);
            ensure!(
                blocked,
                "the waiting backend is not blocked by the key holder"
            );
            return Ok(pid);
        }
        ensure!(
            rows.len() <= 1,
            "{} backends wait on the transfer key",
            rows.len()
        );
        ensure!(
            tokio::time::Instant::now() < deadline,
            "no backend waited on the transfer key"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Run `op` while `holder`'s transfer key is held; once its backend waits on the key, commit
/// `revoke` with the key's release. The transfer must refuse and leave the task, its links,
/// every session's variables (the claim projections) and the lifecycle events unchanged.
async fn refused_after_revocation(
    client: &Client,
    pool: &Pool,
    acting: &ActingAuthority<'_>,
    op: Op<'_>,
    holder: &str,
    revoke: &str,
) -> Result<()> {
    let before = snapshot(client).await?;
    let key = transfer_key(holder);
    client.batch_execute("BEGIN").await?;
    client
        .query_one("SELECT pg_advisory_xact_lock(hashtext($1))", &[&key])
        .await?;
    let clean = scripted(CheckoutState::Clean);
    let blocker = async {
        let revoked = match blocked_backend(client, &key).await {
            Ok(_) => client
                .batch_execute(revoke)
                .await
                .map_err(anyhow::Error::from),
            Err(error) => Err(error),
        };
        let end = if revoked.is_ok() {
            "COMMIT"
        } else {
            "ROLLBACK"
        };
        client.batch_execute(end).await?;
        revoked
    };
    let (result, revoked) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(run(pool, acting, op, Some(&clean)), blocker)
    })
    .await
    .context("the transfer and its revocation did not finish")?;
    revoked?;
    assert!(
        refused_with(&result, &TransferRefusal::ClaimAuthorityRequired),
        "transfer after revocation: {result:?}"
    );
    let after = snapshot(client).await?;
    for table in ["tasks", "links", "variables", "events"] {
        assert_eq!(
            after[table], before[table],
            "the refused transfer wrote {table}"
        );
    }
    Ok(())
}

#[test]
fn hand_off_authorizes_after_waiting_on_the_transfer_lock() -> Result<()> {
    with_transfers(async |client, pool| {
        seed_claim(&client, ROOT, FIRST).await?;
        let scope = ClaimScope::default();
        refused_after_revocation(
            &client,
            &pool,
            &acting(ACTOR, &scope),
            Op::HandOff(hand_off(ROOT, FIRST, SECOND)),
            FIRST,
            &format!("UPDATE sessions SET machine_id = '{OTHER_MACHINE}' WHERE id = '{ACTOR}'"),
        )
        .await?;
        assert_eq!(owner(&client, ROOT).await?.as_deref(), Some(FIRST));
        Ok(())
    })
}

#[test]
fn hand_off_reads_the_newest_assigned_run_after_waiting_on_the_transfer_lock() -> Result<()> {
    with_transfers(async |client, pool| {
        seed_claim(&client, ROOT, FIRST).await?;
        client
            .execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, status, prompt, task_id)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3::text::uuid, 'codex', 'running', 'fixture', $4::text::uuid)",
                &[&MACHINE, &SECOND, &ACTOR, &ROOT],
            )
            .await?;
        let scope = ClaimScope {
            assigned_only: true,
            ..ClaimScope::default()
        };
        refused_after_revocation(
            &client,
            &pool,
            &acting(ACTOR, &scope),
            Op::HandOff(hand_off(ROOT, FIRST, SECOND)),
            FIRST,
            &format!(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                         provider, status, prompt, task_id, created_at)
                 VALUES (gen_random_uuid(), '{MACHINE}', '{SECOND}', '{ACTOR}', 'codex', 'queued',
                         'fixture', '{CHILD}', clock_timestamp() + interval '1 minute')"
            ),
        )
        .await?;
        assert_eq!(owner(&client, ROOT).await?.as_deref(), Some(FIRST));
        Ok(())
    })
}

#[test]
fn release_authorizes_after_waiting_on_the_transfer_lock() -> Result<()> {
    with_transfers(async |client, pool| {
        seed_claim(&client, ROOT, FIRST).await?;
        let scope = ClaimScope::default();
        refused_after_revocation(
            &client,
            &pool,
            &acting(ACTOR, &scope),
            Op::Release(release(ROOT, FIRST)),
            FIRST,
            &format!("UPDATE sessions SET machine_id = '{OTHER_MACHINE}' WHERE id = '{ACTOR}'"),
        )
        .await?;
        assert_eq!(owner(&client, ROOT).await?.as_deref(), Some(FIRST));
        Ok(())
    })
}

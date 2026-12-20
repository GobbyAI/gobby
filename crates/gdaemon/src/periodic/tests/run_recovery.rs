//! The native `terminal-run-sessions` step in the daemon: its own error scope (R51), and that it
//! releases only what it can prove whatever context the driver gives it (R42r, R44r).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gobby_agents::capture::{CapturedOutput, Held, RunTerminal, StopOutcome, TerminalIncarnation};
use gobby_agents::effects::EffectFailure;
use gobby_agents::run_recovery::{GroupState, RecoveryPorts};
use gobby_core::periodic::{NativeFuture, NativeOutcome, NativeStep};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;

use crate::periodic::NativeStop;
use crate::periodic::agent_monitor::GROUP;
use crate::periodic::natives::NATIVE_STEPS;
use crate::periodic::registry::{OWN_SCOPES, Registry, SegmentSpec};
use crate::periodic::run_recovery::{RUN_RECOVERY_SCOPE, RUN_RECOVERY_STEP, RunRecoveryStep};
use crate::periodic::steps;

const LOOP_LIST: &str = include_str!("../../../../../tests/contracts/periodic/loop_list.json");

struct Idle;

impl NativeStep for Idle {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        Box::pin(async {
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            }
        })
    }
}

#[test]
fn r51_the_bound_step_carries_its_own_scope_while_the_loop_list_keeps_pythons() {
    let spec = steps::groups()
        .into_iter()
        .find(|group| group.group == GROUP)
        .expect("the agent-monitor row");
    let registry = Registry::new(vec![spec]);
    registry
        .bind_native(RUN_RECOVERY_STEP, Arc::new(Idle))
        .expect("the step binds");
    let segment = registry.groups()[0]
        .segments
        .iter()
        .find_map(|segment| match segment {
            SegmentSpec::Native {
                step,
                skip_rest_on_error,
                error_scope,
            } if step == RUN_RECOVERY_STEP => Some((*skip_rest_on_error, error_scope.clone())),
            _ => None,
        })
        .expect("the bound step's native segment");
    assert_eq!(
        segment,
        (false, RUN_RECOVERY_SCOPE.to_owned()),
        "the native segment's own rule"
    );
    let loop_list: Value = serde_json::from_str(LOOP_LIST).expect("loop list");
    let listed: Vec<&Value> = loop_list["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|group| group["group"] == GROUP)
        .flat_map(|group| group["segments"].as_array().into_iter().flatten())
        .flat_map(|segment| segment["steps"].as_array().into_iter().flatten())
        .filter(|step| step["step"] == RUN_RECOVERY_STEP)
        .collect();
    let [listed] = listed.as_slice() else {
        panic!("one loop-list entry, found {}", listed.len());
    };
    assert_eq!(
        (&listed["skip_rest_on_error"], &listed["error_scope"]),
        (&Value::Bool(true), &Value::from("monitor-pass")),
        "the loop list still states Python's rule"
    );
    let orphans: Vec<(&str, &str)> = OWN_SCOPES
        .iter()
        .map(|&(group, step, _, _)| (group, step))
        .filter(|&(group, step)| {
            !NATIVE_STEPS
                .iter()
                .any(|entry| entry.group == group && entry.step == step)
        })
        .collect();
    assert_eq!(
        orphans,
        Vec::<(&str, &str)>::new(),
        "no own scope without its native step"
    );
}

const PROJECT: Uuid = Uuid::from_u128(101);
const MACHINE: Uuid = Uuid::from_u128(201);
const PARENT: Uuid = Uuid::from_u128(301);
const DEPLOYMENT: &str = "0123456789abcdef";
const DEAD_GROUP: i64 = 7001;
/// An ended run whose agent is proven gone.
const PROVEN: u128 = 1;
/// An ended run whose host answers with an error.
const UNPROVEN: u128 = 2;

fn run_id(n: u128) -> Uuid {
    Uuid::from_u128(10_000 + n)
}

fn child_of(n: u128) -> Uuid {
    Uuid::from_u128(20_000 + n)
}

fn terminal_of(n: u128) -> Uuid {
    Uuid::from_u128(30_000 + n)
}

fn task_of(n: u128) -> Uuid {
    Uuid::from_u128(40_000 + n)
}

/// The host and process groups of this machine.
struct Host {
    /// By terminal: whether the host still holds it, or `None` for an error.
    present: HashMap<Uuid, Option<bool>>,
}

struct HostTerminal(Option<bool>);

impl RunTerminal for HostTerminal {
    fn present<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>> {
        let answer = self.0;
        Box::pin(async move {
            answer.map(Held::Attempt).ok_or_else(|| EffectFailure {
                code: "synthetic_host_failure".to_owned(),
                stage: None,
            })
        })
    }

    fn capture<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<Option<CapturedOutput>>, EffectFailure>> {
        Box::pin(async { Ok(Held::Attempt(None)) })
    }

    fn stop<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
        _: Duration,
    ) -> BoxFut<'a, Result<Held<StopOutcome>, EffectFailure>> {
        Box::pin(async { Ok(Held::Attempt(StopOutcome::Uncertain)) })
    }
}

impl RecoveryPorts for Host {
    fn terminal(&self, _run_id: Uuid, terminal_id: Uuid) -> Box<dyn RunTerminal + '_> {
        Box::new(HostTerminal(
            self.present.get(&terminal_id).copied().flatten(),
        ))
    }

    fn group(&self, pgid: i32) -> GroupState {
        if i64::from(pgid) == DEAD_GROUP {
            GroupState::Dead
        } else {
            GroupState::Unknown
        }
    }

    fn uptime(&self) -> Option<Duration> {
        Some(Duration::from_secs(86_400 * 30))
    }
}

/// Seed the two ended runs, run the step through `drive`, and answer the two tasks' owners.
fn owners_after(drive: impl AsyncFnOnce(&RunRecoveryStep)) -> (Option<Uuid>, Option<Uuid>) {
    // A missing hub fails this row; it never skips.
    let url = database_url_for_tests().expect("isolated test hub URL");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("protected test hub");
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )
    .expect("isolated migrated fixture");
    let mut client = connect_readwrite_without_grant(database.url()).expect("seed connection");
    let mut seed = format!(
        "INSERT INTO users (id, email, name, password_hash) VALUES
           ('50000000-0000-0000-0000-000000000001', 'step@example.test', 'Synthetic',
            'synthetic');
         INSERT INTO machines (id, hostname, owner_user_id) VALUES
           ('{MACHINE}', 'step', '50000000-0000-0000-0000-000000000001');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'step');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
         VALUES ('{PARENT}', 'step-parent', '{MACHINE}', 'codex', '{PROJECT}', 1, 'active');
         INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ('{DEPLOYMENT}', 1, 'synthetic');"
    );
    for n in [PROVEN, UNPROVEN] {
        let (run, child, terminal, task) = (run_id(n), child_of(n), terminal_of(n), task_of(n));
        seed.push_str(&format!(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status,
                created_at)
             VALUES ('{run}', '{MACHINE}', '{PARENT}', 'fixture', '', 'error',
                now() - interval '2 hours');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                status, agent_run_id)
             VALUES ('{child}', '{child}', '{MACHINE}', 'codex', '{PROJECT}', {seq}, 'expired',
                '{run}');
             INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                project_id, agent_run_id, locator, locator_key, host_epoch, process,
                attempt_started_at)
             VALUES ('{terminal}', 'native', 'gobby', 'live', 'spawn-{terminal}', '{MACHINE}',
                '{PROJECT}', '{run}', '{{\"synthetic\": true}}', 'synthetic-{terminal}',
                'epoch-current', '{{\"pgid\": {DEAD_GROUP}, \"start_time\": 1700000000.0}}',
                now() - interval '1 hour');
             UPDATE agent_runs SET child_session_id = '{child}', terminal_id = '{terminal}'
             WHERE id = '{run}';
             INSERT INTO tasks (id, project_id, title, seq_num, path_cache,
                claimed_by_session_id)
             VALUES ('{task}', '{PROJECT}', 'task {n}', {seq}, '{seq}', '{child}');
             INSERT INTO session_variables (session_id, variables)
             VALUES ('{child}', jsonb_build_object('claimed_tasks',
                jsonb_build_object('{task}', '#{seq}'), 'task_claimed', true));",
            seq = n + 10,
        ));
    }
    client.batch_execute(&seed).expect("fixture rows");
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-run-recovery-step-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("fixture pool")
        .with_fence(WriteFence::new(DEPLOYMENT, 1)),
    );
    let host = Host {
        present: HashMap::from([
            (terminal_of(PROVEN), Some(false)),
            (terminal_of(UNPROVEN), None),
        ]),
    };
    let step = RunRecoveryStep::new(Arc::clone(&pool), Arc::new(|_| {}), MACHINE, Arc::new(host));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(async {
            drive(&step).await;
            let owner = async |n| -> Option<Uuid> {
                pool.get()
                    .await
                    .expect("read connection")
                    .query_one(
                        "SELECT claimed_by_session_id FROM tasks WHERE id = $1",
                        &[&task_of(n)],
                    )
                    .await
                    .expect("task row")
                    .get(0)
            };
            (owner(PROVEN).await, owner(UNPROVEN).await)
        })
}

#[test]
fn r42r_run_with_no_captured_context_releases_only_what_it_proves() {
    let owners = owners_after(async |step| {
        let (_stop, stopped) = watch::channel(false);
        step.run_attempt(NativeStop(stopped), None).await;
    });
    assert_eq!(owners.0, None, "the proven run's claim is released");
    assert_eq!(
        owners.1,
        Some(child_of(UNPROVEN)),
        "the unproven claim stays"
    );
}

#[test]
fn r44r_run_without_a_worker_releases_only_what_it_proves() {
    let owners = owners_after(async |step| {
        let (_stop, stopped) = watch::channel(false);
        step.run(NativeStop(stopped)).await;
    });
    assert_eq!(owners.0, None, "the proven run's claim is released");
    assert_eq!(
        owners.1,
        Some(child_of(UNPROVEN)),
        "the unproven claim stays"
    );
}

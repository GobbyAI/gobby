//! Public send_keys and send_wake replay against synthetic terminal effects.
use super::*;
use crate::hook_handlers::test_support::{seed_run_owned_terminal, with_session_held};
use crate::state::TerminalRouteSlot;
use crate::terminal_tools::family_with_owner;
use crate::terminal_tools::target_gate::input::{Boundary, GateIo};
use crate::terminal_tools::target_gate::{NativeTargetGate, foreground, lock_hook_binding};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_sessions::composer::{ComposerRelease, VerifiedComposerCaller};
use gobby_terminals::composer_ledger::{BlockReason, ComposerLedger, ComposerRead};
use gobby_terminals::leases::Registry;
use gobby_terminals::repository::Terminal;
use gobby_terminals::write::{
    BoxFuture, Coordinator, Delivery, Kind, Origin, Runtime, Runtimes, Step, WriteFailure,
};
use gobby_terminals::write_api::{Route, TokenSlot};
use std::sync::Mutex;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::Notify;

#[path = "cases.rs"]
mod cases;
#[path = "process_cases.rs"]
mod process_cases;
use cases::{Case, Composer};
use process_cases::Processes;

const FENCE_DEPLOYMENT: &str = "owner-gate-fence";
const ANCESTRY_BRIDGE: &str = "26000000-0000-4000-8000-000000000017";

#[test]
fn run_owned_target_binding_locks_terminal_before_session() -> Result<()> {
    with_bound_terminal(|pool, _| async move {
        let target = Uuid::parse_str(TARGET)?;
        let terminal = Uuid::parse_str(TERMINAL)?;
        let bound =
            seed_run_owned_terminal(&pool, Uuid::parse_str(CALLER)?, target, terminal).await?;
        let bind = pool.transaction(None, async |tx| -> Result<_> {
            Ok(lock_hook_binding(tx, target, &bound).await?)
        });
        let (pane_locked, admitted) = with_session_held(&pool, target, terminal, bind).await?;
        assert!(admitted, "the exact target binding must remain admissible");
        assert!(
            pane_locked,
            "the run-owned pane must be locked before the target session"
        );
        Ok(())
    })
}

#[test]
fn run_owned_cross_project_locks_terminal_before_ancestry() -> Result<()> {
    with_bound_terminal_dispatch(|pool, mut context, dispatch| async move {
        context.dispatch_authority = Some(dispatch.authority().clone());
        context.project_id = Some(OTHER_PROJECT.into());
        change(
            &pool,
            &format!(
                "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'Other');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, parent_session_id)
                 VALUES ('{ANCESTRY_BRIDGE}', 'lock-order-ancestor', '{MACHINE}', 'codex',
                         '{PROJECT}', 'active', '{CALLER}');
                 UPDATE sessions SET project_id = '{OTHER_PROJECT}', parent_session_id = '{ANCESTRY_BRIDGE}'
                 WHERE id = '{TARGET}';
                 UPDATE terminals SET project_id = '{OTHER_PROJECT}' WHERE id = '{TERMINAL}'"
            ),
        )
        .await?;
        let terminal = Uuid::parse_str(TERMINAL)?;
        let bound = seed_run_owned_terminal(
            &pool,
            Uuid::parse_str(CALLER)?,
            Uuid::parse_str(TARGET)?,
            terminal,
        )
        .await?;
        assert_eq!(bound.project_id, Uuid::parse_str(OTHER_PROJECT)?);
        let gate = NativeTargetGate::new(pool.clone(), TerminalRouteSlot::default());
        let admission = async {
            Ok(gate
                .api_key_admits(&context, &bound, Duration::from_secs(10))
                .await)
        };
        let ancestor = Uuid::parse_str(ANCESTRY_BRIDGE)?;
        let (pane_locked, admitted) =
            with_session_held(&pool, ancestor, terminal, admission).await?;
        assert!(
            admitted,
            "the owner API key must retain cross-project authority"
        );
        assert!(
            pane_locked,
            "the run-owned pane must be locked before ancestry"
        );
        drop(dispatch);
        Ok(())
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Counts {
    foreground: usize,
    frames: usize,
    clears: Vec<String>,
    writes: Vec<Step>,
    fired: Option<Boundary>,
    ancestry_locked: bool,
}

#[derive(Default)]
struct Expected {
    code: &'static str,
    foreground: usize,
    frames: usize,
    recovery: Option<&'static str>,
    clears: Vec<String>,
    readback: bool,
}

struct Host {
    counts: Mutex<Counts>,
    case: Case,
    readback: Option<&'static str>,
    processes: Option<Processes>,
    drain: bool,
    race: Option<Boundary>,
    release_during_clear: bool,
    uncertain_clear: bool,
    clear_started: Notify,
    resume_clear: Notify,
    pool: Arc<Pool>,
    ledger: Arc<AsyncMutex<ComposerLedger>>,
    routes: std::sync::Weak<std::sync::RwLock<Option<Arc<Route>>>>,
}

impl Host {
    async fn seed_binding_facts(&self) -> Result<()> {
        let process = (self.case.foreground != cases::Foreground::MissingGroup)
            .then(|| json!({"pgid": 4321}));
        let context = self.processes.as_ref().and_then(|scene| {
            scene
                .seat
                .map(|pid| json!({"parent_pid": pid, "parent_create_time": 1.0}))
        });
        let conn = self.pool.get().await?;
        conn.execute(
            "UPDATE sessions SET terminal_context = $1 WHERE id = $2::text::uuid",
            &[&context, &TARGET],
        )
        .await?;
        // This fixture removes the table before invoking the real resolver.
        if self.case.id != "lookup-raises" {
            conn.execute(
                "UPDATE terminals SET process = $1 WHERE id = $2::text::uuid",
                &[&process, &TERMINAL],
            )
            .await?;
        }
        Ok(())
    }
}

impl Runtime for Host {
    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            assert_eq!(terminal.id.to_string(), TERMINAL);
            assert_eq!(terminal.host_epoch.as_deref(), Some("fixture-host-epoch"));
            let ancestry_locked = if self.case.id == "api-key-ancestry-locked" {
                self.pool
                    .get()
                    .await
                    .expect("isolated fixture client")
                    .query_one(
                        "SELECT id FROM sessions WHERE id = $1::text::uuid FOR NO KEY UPDATE NOWAIT",
                        &[&ANCESTRY_BRIDGE],
                    )
                    .await
                    .is_err_and(|error| {
                        error.code() == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE)
                    })
            } else {
                false
            };
            let mut counts = self.counts.lock().expect("host counters");
            counts.ancestry_locked = ancestry_locked;
            if self.drain {
                counts.clears.push(step.payload.clone());
            } else {
                counts.writes.push(step.clone());
            }
            Ok(Delivery::Delivered)
        })
    }

    fn write_with_composer<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
        ledger: Option<Arc<AsyncMutex<ComposerLedger>>>,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            let ledger = ledger.expect("clear must use the receipted writer");
            assert!(Arc::ptr_eq(&ledger, &self.ledger));
            let first = self.counts.lock().expect("host counters").clears.is_empty();
            if self.release_during_clear && first {
                self.clear_started.notify_one();
                self.resume_clear.notified().await;
            }
            let outcome = self.write(terminal, step).await?;
            if self.uncertain_clear {
                return Ok(Delivery::Uncertain {
                    detail: "fixture lost clear acknowledgment".into(),
                });
            }
            let _ = ledger
                .lock()
                .await
                .observe_write(TERMINAL, Origin::Daemon, step, true, 2.0);
            Ok(outcome)
        })
    }
}

impl GateIo for Host {
    fn foreground<'a>(
        &'a self,
        shell: u32,
        context: Option<Value>,
    ) -> BoxFut<'a, foreground::Foreground> {
        Box::pin(async move {
            assert_eq!(shell, 4321);
            self.counts.lock().expect("host counters").foreground += 1;
            let Some(processes) = &self.processes else {
                return foreground::Foreground::Unconfirmed;
            };
            foreground::classify(
                &processes.leader,
                processes.child.as_ref(),
                context
                    .as_ref()
                    .and_then(Value::as_object)
                    .and_then(gobby_terminals::native_seat::recorded_cli),
                &processes.runner,
                Some(processes.path.as_os_str()),
            )
        })
    }

    fn snapshot<'a>(&'a self, terminal: &'a Terminal) -> BoxFut<'a, Result<Option<String>, ()>> {
        Box::pin(async move {
            assert_eq!(terminal.id.to_string(), TERMINAL);
            if self.case.pane == cases::Pane::Missing {
                return Ok(None);
            }
            let mut counts = self.counts.lock().expect("host counters");
            counts.frames += 1;
            if self.case.id == "uncertain-readback-host" && counts.frames == 2 {
                return Err(());
            }
            if let Some(frame) = self.readback.filter(|_| !counts.clears.is_empty()) {
                return Ok((!frame.is_empty()).then(|| frame.into()));
            }
            Ok(match self.case.pane {
                cases::Pane::Frame(frame) => Some(frame.into()),
                _ => None,
            })
        })
    }

    fn checkpoint<'a>(&'a self, at: Boundary) -> BoxFut<'a, ()> {
        Box::pin(async move {
            if self.race != Some(at) {
                return;
            }
            let prior = self.counts.lock().expect("host counters").fired.replace(at);
            assert!(prior.is_none(), "refused effect retried");
            match at {
                Boundary::BeforeWrite if self.case.id == "api-key-ancestry-cleared" => {
                    change(
                        &self.pool,
                        &format!(
                            "UPDATE sessions SET parent_session_id = NULL WHERE id = '{ANCESTRY_BRIDGE}'"
                        ),
                    )
                    .await
                    .expect("fixture ancestry change");
                }
                Boundary::BeforeForeground if self.case.id == "owner-fence-lost" => {
                    change(
                        &self.pool,
                        &format!(
                            "UPDATE deployment_runtime SET fencing_epoch = 2
                             WHERE deployment_token = '{FENCE_DEPLOYMENT}'"
                        ),
                    )
                    .await
                    .expect("fixture fence rotation");
                    self.pool.rebind_fence(WriteFence::new(FENCE_DEPLOYMENT, 2));
                }
                Boundary::RouteBeforeWrite => {
                    *self
                        .routes
                        .upgrade()
                        .expect("fixture route slot")
                        .write()
                        .expect("fixture route") = None
                }
                Boundary::LedgerBeforeDrain | Boundary::BeforeSettlement => {
                    let _ = self.ledger.lock().await.observe_write(
                        TERMINAL,
                        Origin::Operator,
                        &Step {
                            kind: Kind::Text,
                            payload: "newer draft".into(),
                            submit: false,
                        },
                        true,
                        3.0,
                    );
                }
                Boundary::ModalBeforeDrain => self.ledger.lock().await.open_wait(TERMINAL),
                Boundary::EpochBeforeWrite => self
                    .ledger
                    .lock()
                    .await
                    .record_spawn(TERMINAL, "successor-epoch"),
                _ => {
                    if matches!(at, Boundary::BeforeDrain | Boundary::BeforeWrite) {
                        let row = self
                            .pool
                            .get()
                            .await
                            .expect("isolated fixture client")
                            .query_one(
                                "SELECT unresolved_writes FROM terminals WHERE id = $1::text::uuid",
                                &[&TERMINAL],
                            )
                            .await
                            .expect("persisted latch");
                        let latch: Value = row.get(0);
                        assert!(latch.as_object().is_some_and(|entries| !entries.is_empty()));
                    }
                    change(
                        &self.pool,
                        &format!("UPDATE terminals SET session_id = NULL WHERE id = '{TERMINAL}'"),
                    )
                    .await
                    .expect("fixture binding change");
                }
            }
        })
    }
}

async fn change(pool: &Pool, sql: &str) -> Result<()> {
    pool.get()
        .await?
        .batch_execute(&format!("RESET ROLE; {sql}; SET ROLE gobby_daemon_runtime"))
        .await?;
    Ok(())
}

fn caller(mut ctx: ToolContext) -> ToolContext {
    ctx.caller = Some(ToolCaller::Session {
        session_id: CALLER.into(),
        project_id: PROJECT.into(),
        user_id: Some(USER.into()),
    });
    ctx
}

struct RequestCase {
    case: Case,
    readback: Option<&'static str>,
    reference: &'static str,
    processes: Option<Processes>,
    wake: bool,
    keys: &'static str,
    literal: bool,
    drain: bool,
    race: Option<Boundary>,
    no_route: bool,
    no_ledger: bool,
    no_worker: bool,
    stale_epoch: bool,
    release_during_clear: bool,
    cancel_during_clear: bool,
    uncertain_clear: bool,
}

impl RequestCase {
    fn new(case: Case, wake: bool) -> Self {
        Self {
            case,
            readback: None,
            reference: TARGET,
            processes: None,
            wake,
            keys: "resume\n",
            literal: true,
            drain: false,
            race: None,
            no_route: false,
            no_ledger: false,
            no_worker: false,
            stale_epoch: false,
            release_during_clear: false,
            cancel_during_clear: false,
            uncertain_clear: false,
        }
    }
}

fn held_payload(id: &str) -> &'static str {
    if id == "held-wake" {
        "[Gobby] Check messages"
    } else {
        "/compact"
    }
}

struct Outcome {
    answer: Value,
    ops: Vec<String>,
    counts: Counts,
    composer: ComposerRead,
}

async fn run(pool: &Arc<Pool>, ctx: ToolContext, input: RequestCase) -> Result<Outcome> {
    if input.case.id != "missing-manifests" {
        seed_manifests(pool, input.case).await?;
    }
    let mut ledger = ComposerLedger::default();
    ledger.record_spawn(
        TERMINAL,
        if input.stale_epoch {
            "retired-epoch"
        } else {
            "fixture-host-epoch"
        },
    );
    match input.case.composer {
        Composer::Empty => (),
        Composer::Unknown => ledger.block(TERMINAL, BlockReason::Untracked),
        state => {
            let _ = ledger.observe_write(
                TERMINAL,
                if state == Composer::Held {
                    Origin::Daemon
                } else {
                    Origin::Operator
                },
                &Step {
                    kind: Kind::Text,
                    payload: held_payload(input.case.id).into(),
                    submit: false,
                },
                true,
                1.0,
            );
        }
    }
    let ledger = Arc::new(AsyncMutex::new(ledger));
    let routes = TerminalRouteSlot::default();
    let tree = tempfile::tempdir()?;
    let processes = match input.processes {
        Some(processes) => Some(processes),
        None => process_cases::default_scene(tree.path(), input.case.foreground)?,
    };
    let host = Arc::new(Host {
        case: input.case,
        readback: input.readback,
        processes,
        drain: input.drain,
        race: input.race,
        release_during_clear: input.release_during_clear || input.cancel_during_clear,
        uncertain_clear: input.uncertain_clear,
        clear_started: Notify::new(),
        resume_clear: Notify::new(),
        counts: Mutex::new(Counts::default()),
        pool: Arc::clone(pool),
        ledger: Arc::clone(&ledger),
        routes: Arc::downgrade(&routes),
    });
    if input.case.id != "unbound" {
        host.seed_binding_facts().await?;
    }
    let (leases, _events) = Registry::new(8);
    let coordinator = Arc::new(Coordinator::new(
        Arc::clone(pool),
        Arc::new(leases),
        Runtimes {
            native: Some(host.clone()),
        },
    ));
    if !input.no_route {
        *routes.write().expect("fixture route") = Some(Arc::new(Route::new(
            Arc::clone(&coordinator),
            TokenSlot::default(),
        )));
    }
    let gate = NativeTargetGate::new(Arc::clone(pool), routes);
    assert!(gate.test_io.set(host.clone()).is_ok());
    if !input.no_ledger {
        assert!(gate.attach_ledger(Arc::clone(&ledger)));
    }
    // A permissive worker exposes every accidental fallback as a write.
    let script = rig([
        Answer::Reply(Value::Null),
        Answer::Reply(json!({"_type":"Delivered"})),
    ]);
    let worker = (!input.no_worker).then(|| script.ops.clone());
    let ops = WorkerOps::new(watch::channel(worker).1);
    let source: HubTranscriptsSource = Arc::new(|| None);
    let family = family_with_owner(
        Arc::clone(pool),
        ops,
        source,
        crate::lifecycle::worker_exchange::INVOKE_DEADLINE,
        Some(Arc::clone(&gate)),
    );
    let registry = ToolRegistry::new(vec![family])?;
    let (tool, args) = if input.wake {
        ("send_wake", json!({"session_id": input.reference}))
    } else {
        (
            "send_keys",
            json!({"session_id": input.reference, "keys": input.keys, "literal": input.literal, "idempotency_key": Uuid::new_v4().simple().to_string()}),
        )
    };
    let principal = VerifiedComposerCaller::from_context(&ctx);
    let retry = input.uncertain_clear.then(|| (ctx.clone(), args.clone()));
    let call = registry.call("gobby-sessions", tool, ctx, args);
    let answer = if input.cancel_during_clear {
        let mut call = Box::pin(call);
        tokio::time::timeout(std::time::Duration::from_secs(12), async {
            tokio::select! {
                result = &mut call => anyhow::bail!("call settled before dispatch checkpoint: {result:?}"),
                _ = host.clear_started.notified() => Ok(()),
            }
        })
        .await??;
        drop(call);

        let writer = coordinator.lock_verified_submit(Uuid::parse_str(TERMINAL)?);
        tokio::pin!(writer);
        let writer_was_held = tokio::select! {
            biased;
            _ = &mut writer => false,
            _ = std::future::ready(()) => true,
        };
        let authority = pool
            .get()
            .await?
            .query_one(
                "SELECT id FROM sessions WHERE id = $1::text::uuid FOR UPDATE NOWAIT",
                &[&CALLER],
            )
            .await;
        host.resume_clear.notify_one();
        ensure!(
            writer_was_held,
            "caller cancellation released the writer before clear settlement"
        );
        ensure!(
            authority.err().and_then(|error| error.code().cloned())
                == Some(tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE),
            "caller cancellation released the binding fence before clear settlement"
        );
        let _settled = tokio::time::timeout(std::time::Duration::from_secs(12), writer).await?;
        Value::Null
    } else if input.release_during_clear {
        let release = async {
            host.clear_started.notified().await;
            let release = gate.release_verified(TARGET, Some(CALLER), principal);
            tokio::pin!(release);
            tokio::select! {
                result = &mut release => anyhow::bail!("release bypassed the active clear: {result:?}"),
                _ = gate.writer_waiting.notified() => host.resume_clear.notify_one(),
            }
            ensure!(
                release.await? == TERMINAL,
                "release selected a different pane"
            );
            Ok::<_, anyhow::Error>(())
        };
        // Only a hang guard: a whole drain, over 30 transactions, takes more than 12 s on a busy host.
        let (answer, ()) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            tokio::try_join!(async { Ok::<_, anyhow::Error>(call.await?) }, release)
        })
        .await??;
        answer
    } else {
        call.await?
    };
    if let Some((ctx, args)) = retry {
        let retry = registry.call("gobby-sessions", tool, ctx, args).await?;
        ensure!(
            retry["success"] == false,
            "retry reported an uncertain clear as delivered"
        );
    }
    let ops = script
        .worker
        .frames()
        .into_iter()
        .map(|(op, _)| op.to_string())
        .collect();
    let counts = std::mem::take(&mut *host.counts.lock().expect("host counters"));
    let composer = ledger.lock().await.read_for_delivery(TERMINAL);
    if counts.foreground > 0 {
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT unresolved_writes FROM terminals WHERE id = $1::text::uuid",
                &[&TERMINAL],
            )
            .await?;
        let latches: Value = row.get(0);
        ensure!(
            latches
                .as_object()
                .is_some_and(|entries| entries.len() == usize::from(input.uncertain_clear)),
            "{}: unexpected unresolved write count",
            input.case.id
        );
    }
    Ok(Outcome {
        answer,
        ops,
        counts,
        composer,
    })
}

impl Outcome {
    fn check(&self, id: &str, expected: Expected) -> Result<()> {
        let actual = self.answer["error_code"].as_str().unwrap_or_default();
        let success = expected.code.is_empty();
        let cleared = success && !expected.clears.is_empty();
        let writes = usize::from(success && !cleared);
        let recovery = self.answer["recovery"].as_str();
        let correct_recovery = match expected.recovery {
            Some(hint) => recovery.is_some_and(|text| text.contains(hint)),
            None => recovery.is_none(),
        };
        ensure!(
            actual == expected.code
                && self.answer["success"] == success
                && self.answer["cleared"].as_bool().unwrap_or(false) == cleared
                && correct_recovery
                && self.ops.is_empty()
                && self.counts.foreground == expected.foreground
                && if expected.readback {
                    self.counts.frames > expected.frames
                } else {
                    self.counts.frames == expected.frames
                }
                && self.counts.clears == expected.clears
                && self.counts.writes.len() == writes,
            "{id}: wanted {} got {actual}, worker {:?}, foreground {}, frames {}, clears {}, writes {}",
            expected.code,
            self.ops,
            self.counts.foreground,
            self.counts.frames,
            self.counts.clears.len(),
            self.counts.writes.len()
        );
        Ok(())
    }
}

fn replay<const N: usize>(cases: [Case; N], idle_gate: bool) -> Result<()> {
    with_bound_terminal(|pool, context| async move {
        let mut failures = Vec::new();
        for case in cases {
            let sql = match case.id {
                "no-live-terminal" => Some(format!(
                    "UPDATE terminals SET session_id = NULL WHERE id = '{TERMINAL}'"
                )),
                "lookup-raises" => {
                    Some("ALTER TABLE terminals RENAME TO terminals_unreadable".to_owned())
                }
                _ => None,
            };
            if let Some(sql) = sql {
                change(&pool, &sql).await?;
            }
            let outcome = run(
                &pool,
                caller(context.clone()),
                RequestCase::new(case, idle_gate),
            )
            .await?;
            if let Err(error) = outcome.check(case.id, case.expected(idle_gate)) {
                failures.push(error.to_string());
            }
            if case.id == "no-live-terminal" {
                change(
                    &pool,
                    &format!(
                        "UPDATE terminals SET session_id = '{TARGET}' WHERE id = '{TERMINAL}'"
                    ),
                )
                .await?;
            }
        }
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}

const FIXTURE_MANIFEST: &str = r#"
version = "1"
engine = 1

[[rules]]
id = "hook_idle"
state = "idle"
priority = 500
region = "whole_recent"
line_regex = ['(?i)Stop hook error:|Rule enforced by Gobby:']

[[rules]]
id = "turn_in_flight"
state = "working"
priority = 100
region = "whole_recent"
line_regex = ['(?i)esc to interrupt|thinking']

[[rules]]
id = "active_work"
state = "working"
priority = 50
region = "whole_recent"
contains = ["Running tests..."]

[[rules]]
id = "composer_empty"
state = "idle"
priority = 20
region = "whole_recent"
line_regex = ['(?m)^❯[^\S\n]*$']

[[rules]]
id = "composer_draft"
state = "working"
priority = 10
region = "whole_recent"
line_regex = ['(?m)^❯[^\S\n]+\S']
"#;

async fn seed_manifests(pool: &Pool, case: Case) -> Result<()> {
    let conn = pool.get().await?;
    for name in ["agy", "claude", "codex", "droid", "grok"] {
        let mut manifest = format!("id = '{name}'\n{FIXTURE_MANIFEST}");
        if case.id == "busy-rule-issue" {
            manifest = manifest.replace(
                "contains = [\"Running tests...\"]",
                r#"line_regex = ['(a+)+$(?<=!)']"#,
            );
        }
        conn.execute(
            "INSERT INTO detection_manifests (provider_id, version, engine, content, source)
             VALUES ($1, '1', 1, $2, 'user')
             ON CONFLICT (provider_id) DO UPDATE SET content = excluded.content",
            &[&name, &manifest],
        )
        .await?;
    }
    Ok(())
}

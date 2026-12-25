//! Public send_keys and send_wake replay against synthetic terminal effects.
use super::*;
use crate::state::TerminalRouteSlot;
use crate::terminal_tools::target_gate::NativeTargetGate;
use gobby_terminals::composer_ledger::{BlockReason, ComposerLedger, ComposerRead};
use gobby_terminals::leases::Registry;
use gobby_terminals::repository::Terminal;
use gobby_terminals::write::{
    BoxFuture, Coordinator, Delivery, Kind, Origin, Runtime, Runtimes, Step, WriteFailure,
};
use gobby_terminals::write_api::{Route, TokenSlot};
use std::sync::Mutex;
use tokio::sync::Mutex as AsyncMutex;

#[path = "cases.rs"]
mod cases;
#[path = "process_cases.rs"]
mod process_cases;
use cases::{Case, Composer};
use process_cases::Processes;

#[derive(Debug, Default, PartialEq, Eq)]
struct Counts {
    foreground: usize,
    frames: usize,
    clears: Vec<String>,
    writes: Vec<Step>,
}

#[derive(Default)]
struct Expected {
    code: &'static str,
    foreground: usize,
    frames: usize,
    recovery: Option<&'static str>,
    clears: Vec<String>,
}

struct Host {
    counts: Mutex<Counts>,
    case: Case,
    processes: Option<Processes>,
    drain: bool,
    race: Option<Boundary>,
    pool: Arc<Pool>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Boundary {
    BeforeForeground,
    AfterForeground,
    AfterFrame,
    BeforeDrain,
    BeforeWrite,
    LedgerBeforeDrain,
    RouteBeforeWrite,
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
            let mut counts = self.counts.lock().expect("host counters");
            if self.drain {
                counts.clears.push(step.payload.clone());
            } else {
                counts.writes.push(step.clone());
            }
            Ok(Delivery::Delivered)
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
    reference: &'static str,
    processes: Option<Processes>,
    wake: bool,
    keys: &'static str,
    literal: bool,
    drain: bool,
    race: Option<Boundary>,
    no_route: bool,
    no_ledger: bool,
    stale_epoch: bool,
}

impl RequestCase {
    fn new(case: Case, wake: bool) -> Self {
        Self {
            case,
            reference: TARGET,
            processes: None,
            wake,
            keys: "resume\n",
            literal: true,
            drain: false,
            race: None,
            no_route: false,
            no_ledger: false,
            stale_epoch: false,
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
    let host = Arc::new(Host {
        case: input.case,
        processes: input.processes,
        drain: input.drain,
        race: input.race,
        counts: Mutex::new(Counts::default()),
        pool: Arc::clone(pool),
    });
    if input.case.id != "unbound" {
        host.seed_binding_facts().await?;
    }
    let (leases, _events) = Registry::new(8);
    let coordinator = Coordinator::new(
        Arc::clone(pool),
        Arc::new(leases),
        Runtimes {
            native: Some(host.clone()),
        },
    );
    let routes = TerminalRouteSlot::default();
    if !input.no_route {
        *routes.write().expect("fixture route") = Some(Arc::new(Route::new(
            Arc::new(coordinator),
            TokenSlot::default(),
        )));
    }
    let gate = NativeTargetGate::new(Arc::clone(pool), routes);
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
    if !input.no_ledger {
        assert!(gate.attach_ledger(Arc::clone(&ledger)));
    }
    let mut answers = Vec::new();
    if input.wake {
        answers.push(Answer::Reply(
            json!({"_type":"RecipientPolicy","withheld":[]}),
        ));
    }
    // A permissive worker exposes every accidental fallback as a write.
    answers.extend([
        Answer::Reply(Value::Null),
        Answer::Reply(json!({"_type":"Delivered"})),
    ]);
    let script = rig(answers);
    let ops = WorkerOps::new(watch::channel(Some(script.ops.clone())).1);
    let source: HubTranscriptsSource = Arc::new(|| None);
    // The current registry has no owner gate input. RED exercises that exact route.
    let family = family_with(Arc::clone(pool), ops, source, WORKER_REPLY_BUDGET);
    let registry = ToolRegistry::new(vec![family])?;
    let (tool, args) = if input.wake {
        ("send_wake", json!({"session_id": input.reference}))
    } else {
        (
            "send_keys",
            json!({"session_id": input.reference, "keys": input.keys, "literal": input.literal, "idempotency_key": Uuid::new_v4().simple().to_string()}),
        )
    };
    let answer = registry.call("gobby-sessions", tool, ctx, args).await?;
    let ops = script
        .worker
        .frames()
        .into_iter()
        .map(|(op, _)| op.to_string())
        .collect();
    let counts = std::mem::take(&mut *host.counts.lock().expect("host counters"));
    let composer = ledger.lock().await.read_for_delivery(TERMINAL);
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
                && self.ops.iter().all(|op| op == "recipient_policy")
                && self.counts.foreground == expected.foreground
                && self.counts.frames == expected.frames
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
contains = ["Stop hook error:", "Rule enforced by Gobby:"]

[[rules]]
id = "turn_in_flight"
state = "working"
priority = 100
region = "whole_recent"
contains = ["esc to interrupt", "Thinking"]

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
line_regex = ["^❯\\s*$"]

[[rules]]
id = "composer_draft"
state = "working"
priority = 10
region = "whole_recent"
line_regex = ["^❯\\s+\\S"]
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

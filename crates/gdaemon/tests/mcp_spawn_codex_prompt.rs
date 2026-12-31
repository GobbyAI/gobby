//! The first prompt of a Codex seat on the hub's own machine, typed through the real write
//! coordinator into a synthetic pane.

use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_sessions::hook_rows::{
    HookLaunchBinding, HookLaunchRowKind, HookMutationScope, HookRows,
};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::leases::Registry;
use gobby_terminals::repository::Terminal;
use gobby_terminals::write::{
    BoxFuture, Coordinator, Delivery, Kind, Origin, Outcome, Runtime, Runtimes, Stage, Step,
    WriteFailure, WriteRequest,
};

use super::relaunch::{effects, park, promote_terminal, started, terminal_of};
use super::*;

const LAUNCHES: &str =
    include_str!("../../../tests/contracts/agents_launch/cases/local_spawn.json");
const WORKSPACE: &str = "98000000-0000-4000-8000-000000000001";
const SECRET: &str = "spawn-fixture-secret";

#[derive(Clone, Copy, Default, PartialEq)]
enum Keyboard {
    #[default]
    Delivers,
    LosesText,
    RefusesEnter,
}

/// Every write that reached the terminal, with its time.
#[derive(Default)]
struct Typist {
    keyboard: Keyboard,
    writes: Mutex<Vec<(Step, Instant)>>,
}

impl Runtime for Typist {
    fn write<'a>(
        &'a self,
        _: &'a Terminal,
        step: &'a Step,
    ) -> BoxFuture<'a, std::result::Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            if self.keyboard == Keyboard::RefusesEnter && step.kind == Kind::Key {
                return Err(WriteFailure {
                    stage: Stage::None,
                    code: "synthetic_refusal".into(),
                    detail: "the fixture terminal refused the key".into(),
                });
            }
            self.writes
                .lock()
                .unwrap()
                .push((step.clone(), Instant::now()));
            Ok(match self.keyboard {
                Keyboard::LosesText => Delivery::Uncertain {
                    detail: "the fixture write reported nothing".into(),
                },
                _ => Delivery::Delivered,
            })
        })
    }
}

#[derive(Default)]
pub(super) struct Pane {
    text: Mutex<String>,
    gone: AtomicBool,
    health_reads: AtomicUsize,
    typist: Arc<Typist>,
    coordinator: OnceLock<Arc<Coordinator>>,
}

impl Pane {
    fn io(keyboard: Keyboard) -> FakeIo {
        FakeIo {
            pane: Some(Self {
                typist: Arc::new(Typist {
                    keyboard,
                    ..Typist::default()
                }),
                ..Self::default()
            }),
            ..FakeIo::default()
        }
    }

    /// Publish the write route.
    fn open(&self, pool: &Arc<Pool>) {
        let (leases, _events) = Registry::new(16);
        let native: Arc<dyn Runtime> = self.typist.clone();
        let coordinator = Coordinator::new(
            Arc::clone(pool),
            Arc::new(leases),
            Runtimes {
                native: Some(native),
            },
        );
        assert!(self.coordinator.set(Arc::new(coordinator)).is_ok());
    }

    pub(super) fn route(&self) -> Option<PromptRoute> {
        Some(PromptRoute {
            coordinator: Arc::clone(self.coordinator.get()?),
            fence: None,
        })
    }

    pub(super) fn text(&self) -> String {
        self.text.lock().unwrap().clone()
    }

    pub(super) fn health(&self) -> TerminalHealth {
        self.health_reads.fetch_add(1, Ordering::SeqCst);
        if self.gone.load(Ordering::SeqCst) {
            TerminalHealth::Dead {
                snapshot: Some(self.text()),
            }
        } else {
            TerminalHealth::Live
        }
    }

    fn show(&self, text: &str) {
        *self.text.lock().unwrap() = text.to_owned();
    }

    fn writes(&self) -> Vec<(Step, Instant)> {
        self.typist.writes.lock().unwrap().clone()
    }

    fn coordinator(&self) -> &Arc<Coordinator> {
        self.coordinator.get().expect("an open pane")
    }

    /// The launch's own two health checks are over and the prompt delivery has looked once.
    async fn watched(&self) {
        until("the prompt delivery to look at the terminal", || {
            self.health_reads.load(Ordering::SeqCst) >= 3
        })
        .await;
    }
}

fn pane(io: &FakeIo) -> &Pane {
    io.pane.as_ref().expect("a fixture with a pane")
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let waited = tokio::time::timeout(Duration::from_secs(8), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    assert!(waited.await.is_ok(), "waited in vain for {what}");
}

/// Spawn and make the terminal live. Answers the run and its child session.
async fn launched(pool: &Pool, registry: &ToolRegistry, args: Value) -> Result<(Uuid, Uuid)> {
    let answer = call(registry, PARENT, args).await?;
    anyhow::ensure!(answer["success"] == true, "fixture spawn: {answer}");
    let run = read_id(&answer, "run_id");
    wait_for_status(pool, run, "running").await?;
    promote_terminal(pool, run).await?;
    Ok((run, read_id(&answer, "child_session_id")))
}

async fn run_state(pool: &Pool, run: Uuid) -> Result<(String, String)> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT status, COALESCE(error, '') FROM agent_runs WHERE id = $1",
            &[&run],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

async fn external_id(pool: &Pool, child: Uuid) -> Result<String> {
    let row = pool
        .get()
        .await?
        .query_one("SELECT external_id FROM sessions WHERE id = $1", &[&child])
        .await?;
    Ok(row.get(0))
}

async fn panes(pool: &Pool, terminal: Uuid) -> Result<i64> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM workspace_panes WHERE terminal_id = $1",
            &[&terminal],
        )
        .await?;
    Ok(row.get(0))
}

/// The run failed with `code`, and its terminal was stopped once.
async fn assert_failed(pool: &Pool, io: &FakeIo, run: Uuid, code: &str) -> Result<String> {
    wait_for_status(pool, run, "error").await?;
    until("the stop", || effects(io).contains(&("stop", run))).await;
    let stops = effects(io)
        .iter()
        .filter(|(what, _)| *what == "stop")
        .count();
    assert_eq!(stops, 1);
    let (_, error) = run_state(pool, run).await?;
    assert!(error.starts_with(&format!("{code}: ")), "{error}");
    Ok(error)
}

/// The text went in once, a second after the composer at the earliest, then Enter 3 s later.
fn assert_typed(writes: &[(Step, Instant)], prompt: &str, shown: Instant) {
    let [(text, typed), (enter, entered)] = writes else {
        panic!("expected the text and Enter, got {writes:?}");
    };
    assert_eq!((text.kind, text.payload.as_str()), (Kind::Text, prompt));
    assert_eq!((enter.kind, enter.payload.as_str()), (Kind::Key, "enter"));
    assert!(*typed - shown >= Duration::from_secs(1), "typed too early");
    assert!(
        *entered - *typed >= Duration::from_secs(3),
        "Enter too early"
    );
}

/// Python's recorded `local-codex-launch` hands its prompt to the delivery that types it.
#[test]
fn a_fresh_codex_launch_types_its_prompt_once_after_the_composer() -> Result<()> {
    let recording: Value = serde_json::from_str(LAUNCHES)?;
    let recorded = recording["cases"]
        .as_array()
        .and_then(|cases| cases.iter().find(|case| case["id"] == "local-codex-launch"))
        .and_then(|case| case["expect"]["calls"].as_array())
        .and_then(|calls| {
            calls
                .iter()
                .find(|call| call["method"] == "schedule_prompt_delivery")
        })
        .and_then(|call| call["args"][1].as_str())
        .expect("the recorded prompt");
    let io = Pane::io(Keyboard::Delivers);
    fixture_with_binding(io, async |pool, registry, io, _, _| {
        let pane = pane(io);
        pane.open(pool);
        pane.show("Starting");
        let mut args = spawn_arguments();
        args["prompt"] = json!(recorded);
        let (run, _) = launched(pool, registry, args).await?;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(pane.writes().is_empty(), "typed before the composer");

        let shown = Instant::now();
        pane.show("› ");
        until("the typed prompt", || !pane.writes().is_empty()).await;
        // Another write waits until Enter is in: the terminal stays locked over the delay.
        let other = pane
            .coordinator()
            .write(WriteRequest {
                terminal_id: terminal_of(pool, run).await?,
                action_key: "synthetic-other".into(),
                origin: Origin::Automatic,
                step: Step {
                    kind: Kind::Text,
                    payload: "later".into(),
                    submit: false,
                },
                lease: None,
                idempotency_key: None,
                fence: None,
            })
            .await;
        assert!(matches!(other, Ok(Outcome::Delivered)), "{other:?}");
        tokio::time::sleep(Duration::from_millis(1500)).await;

        let mut writes = pane.writes();
        let (last, _) = writes.pop().expect("the other write");
        assert_eq!(last.payload, "later");
        let prompt = io.payloads.lock().unwrap()[0].prompt.clone();
        assert!(prompt.contains(recorded), "{prompt}");
        assert_typed(&writes, &prompt, shown);
        assert_eq!(run_state(pool, run).await?.0, "running");
        Ok(())
    })
}

/// The relaunched child is still provisional: no Codex session start has bound it.
#[test]
fn a_relaunched_codex_run_gets_its_prompt_typed() -> Result<()> {
    fixture_with_binding(FakeIo::default(), async |pool, registry, _, _, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let child = original.child;
        assert_eq!(external_id(pool, child).await?, child.to_string());
        let io = Arc::new(Pane::io(Keyboard::Delivers));
        let pane = pane(&io);
        pane.open(pool);
        let host = test_host(pool, &io)?;
        let run = started(host.relaunch(original.run).await);
        promote_terminal(pool, run).await?;

        let shown = Instant::now();
        pane.show("› ");
        until("the prompt and Enter", || pane.writes().len() >= 2).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let prompt = io.payloads.lock().unwrap()[0].prompt.clone();
        assert_typed(&pane.writes(), &prompt, shown);
        Ok(())
    })
}

#[test]
fn a_terminal_that_ends_before_the_composer_fails_the_run() -> Result<()> {
    let io = Pane::io(Keyboard::Delivers);
    fixture_with_binding(io, async |pool, registry, io, _, _| {
        let pane = pane(io);
        pane.open(pool);
        let (run, _) = launched(pool, registry, spawn_arguments()).await?;
        pane.watched().await;
        pane.show(&format!(
            "{}\npassword={SECRET}\ncodex: exited",
            "x".repeat(2048)
        ));
        pane.gone.store(true, Ordering::SeqCst);

        let code = "codex_terminal_exited_before_composer";
        let error = assert_failed(pool, io, run, code).await?;
        let (_, shown) = error.split_once("\nPane output:\n").expect("the pane");
        assert!(shown.chars().count() <= 1024);
        assert!(shown.ends_with("codex: exited"), "{shown}");
        assert!(!error.contains(SECRET));
        assert!(pane.writes().is_empty());
        Ok(())
    })
}

#[test]
fn a_late_failure_leaves_a_bound_child_alone() -> Result<()> {
    let io = Pane::io(Keyboard::Delivers);
    fixture_with_binding(io, async |pool, registry, io, _, _| {
        let pane = pane(io);
        pane.open(pool);
        let (run, child) = launched(pool, registry, spawn_arguments()).await?;
        pane.watched().await;
        let sink: StatusSink = Arc::new(|_| {});
        let machine: Uuid = MACHINE.parse()?;
        let bound = HookRows::new(pool, &sink, None, machine)
            .bind_launch(HookLaunchBinding {
                session_id: child,
                scope: HookMutationScope {
                    machine_id: machine,
                    project_id: PROJECT.parse()?,
                },
                source: "codex",
                kind: HookLaunchRowKind::Terminal,
                expected_external_id: &child.to_string(),
                observed_external_id: "synthetic-thread",
            })
            .await?;
        assert!(bound, "the fixture child was not bound");

        let before = pane.health_reads.load(Ordering::SeqCst);
        pane.gone.store(true, Ordering::SeqCst);
        until("the delivery to see the dead terminal", || {
            pane.health_reads.load(Ordering::SeqCst) > before
        })
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let state = run_state(pool, run).await?;
        assert_eq!(state, ("running".to_owned(), String::new()));
        assert!(!effects(io).contains(&("stop", run)));
        Ok(())
    })
}

/// Python refuses this launch with the same code.
#[test]
fn a_prompt_without_a_write_route_fails_the_run() -> Result<()> {
    let io = Pane::io(Keyboard::Delivers);
    fixture_with_binding(io, async |pool, registry, io, _, _| {
        let pane = pane(io);
        let (run, _) = launched(pool, registry, spawn_arguments()).await?;
        pane.show("› ");
        tokio::time::sleep(Duration::from_secs(2)).await;

        assert_failed(pool, io, run, "codex_prompt_delivery_unavailable").await?;
        assert!(pane.writes().is_empty());
        Ok(())
    })
}

#[test]
fn an_uncertain_prompt_write_is_neither_repeated_nor_a_failure() -> Result<()> {
    let io = Pane::io(Keyboard::LosesText);
    fixture_with_binding(io, async |pool, registry, io, _, _| {
        let pane = pane(io);
        pane.open(pool);
        let (run, _) = launched(pool, registry, spawn_arguments()).await?;
        pane.show("› ");
        until("the typed prompt", || !pane.writes().is_empty()).await;
        tokio::time::sleep(Duration::from_secs(4)).await;

        let writes = pane.writes();
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert_eq!(writes[0].0.kind, Kind::Text);
        let state = run_state(pool, run).await?;
        assert_eq!(state, ("running".to_owned(), String::new()));
        assert!(!effects(io).contains(&("stop", run)));
        // The latch stays, so nothing types the prompt again.
        let latched: bool = pool
            .get()
            .await?
            .query_one(
                "SELECT jsonb_exists(unresolved_writes, $2) FROM terminals WHERE agent_run_id = $1",
                &[&run, &format!("codex-prompt:{run}")],
            )
            .await?
            .get(0);
        assert!(latched);
        Ok(())
    })
}

#[test]
fn a_refused_enter_fails_the_run() -> Result<()> {
    let io = Pane::io(Keyboard::RefusesEnter);
    fixture_with_binding(io, async |pool, registry, io, _, _| {
        let pane = pane(io);
        pane.open(pool);
        let (run, _) = launched(pool, registry, spawn_arguments()).await?;
        pane.show("› ");
        until("the typed prompt", || !pane.writes().is_empty()).await;
        // What the terminal shows once the text is in never reaches the error.
        pane.show(&format!("› {FIXTURE_PROMPT}"));
        tokio::time::sleep(Duration::from_secs(3)).await;

        let error = assert_failed(pool, io, run, "codex_prompt_delivery_failed").await?;
        assert!(!error.contains(FIXTURE_PROMPT), "{error}");
        Ok(())
    })
}

/// Installs a host on `io` that can place a pane, and gives the arguments of a placed spawn.
pub(super) async fn placed_spawn(
    pool: &Arc<Pool>,
    binding: &TestSpawnBinding,
    io: &Arc<FakeIo>,
) -> Result<Value> {
    pool.get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO workspaces (id, machine_id, ref, name)
             VALUES ('{WORKSPACE}', '{MACHINE}', 0, 'placed-spawn')"
        ))
        .await?;
    let occupancy = SpawnOccupancy::default();
    occupancy.initialize(&[])?;
    let host = SpawnHost::new(
        Arc::clone(pool),
        MACHINE.parse()?,
        io.clone(),
        Duration::from_millis(50),
    )?
    .with_occupancy(Some(Arc::new(occupancy)));
    binding.send_replace(Some(Arc::new(host)));
    let mut args = spawn_arguments();
    args["placement"] = json!({"tab": {"workspace": WORKSPACE}});
    Ok(args)
}

/// Starts a spawn whose launch is held at `reached`, and gives its run. A placed spawn answers
/// only after its launch, so the caller stops waiting there; the launch goes on without it.
async fn held_launch(
    pool: &Pool,
    registry: &ToolRegistry,
    args: Value,
    reached: &tokio::sync::Notify,
) -> Result<Uuid> {
    let limit = Duration::from_secs(10);
    {
        let mut pending = Box::pin(call(registry, PARENT, args));
        tokio::select! {
            held = tokio::time::timeout(limit, reached.notified()) => held?,
            answer = &mut pending => {
                let answer = answer?;
                anyhow::ensure!(answer["success"] == true, "fixture spawn: {answer}");
                tokio::time::timeout(limit, reached.notified()).await?;
            }
        }
    }
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT id FROM agent_runs
             WHERE resume_metadata_json ? 'native_spawn_phase'
             ORDER BY created_at DESC, id DESC LIMIT 1",
            &[],
        )
        .await?;
    Ok(row.try_get(0)?)
}

#[test]
fn a_refused_prompt_fails_the_run_and_releases_its_placed_pane() -> Result<()> {
    fixture_with_binding(FakeIo::default(), async |pool, registry, _, binding, _| {
        let launch = Arc::new(Pause::default());
        let mut io = Pane::io(Keyboard::Delivers);
        io.launch_pause = Some(Arc::clone(&launch));
        let io = Arc::new(io);
        let pane = pane(&io);
        pane.open(pool);
        let args = placed_spawn(pool, binding, &io).await?;
        // Only a live terminal takes its pane, so it is live before the launch answers.
        let run = held_launch(pool, registry, args, &launch.entered).await?;
        promote_terminal(pool, run).await?;
        launch.release.notify_one();
        wait_for_status(pool, run, "running").await?;
        let terminal = terminal_of(pool, run).await?;
        assert_eq!(panes(pool, terminal).await?, 1);
        let quarantined = pane.coordinator().quarantine(terminal, "synthetic-other");
        assert!(quarantined.await.is_ok());

        pane.show("› ");
        // The composer's settle time comes before the refusal.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_failed(pool, &io, run, "codex_prompt_delivery_failed").await?;
        assert!(pane.writes().is_empty());
        until("the cleanup", || effects(&io).contains(&("revoke", run))).await;
        assert_eq!(panes(pool, terminal).await?, 0);
        Ok(())
    })
}

/// These providers get their prompt another way.
#[test]
fn another_provider_gets_nothing_typed() -> Result<()> {
    let io = Pane::io(Keyboard::Delivers);
    fixture_with_binding(io, async |pool, registry, io, _, _| {
        let pane = pane(io);
        pane.open(pool);
        pane.show("› ");
        let mut args = spawn_arguments();
        args["provider"] = json!("grok");
        args["execution_mode"] = json!("one_shot");
        launched(pool, registry, args).await?;
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(pane.writes().is_empty());
        Ok(())
    })
}

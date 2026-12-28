//! Attention answers through the native routes and the production host: which terminal takes the
//! answer, who may send it, and what is typed when the prompt, the target or the lease changes.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use chrono::Utc;
use gobby_agents::attention::{AttentionState, AttentionStore, AttentionTransition};
use gobby_agents::attention_family::AttentionFamily;
use gobby_agents::host::ForegroundProcess;
use gobby_core::admission::{Admission, Caller};
use gobby_core::postgres_pool::{FromRow, Pool};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_core::write_fence::WriteFence;
use gobby_terminals::composer_ledger::ComposerLedger;
use gobby_terminals::control::{ControlError, Inventory, Snapshot};
use gobby_terminals::frames::RenderEncoding;
use gobby_terminals::leases::{LifecycleEvent, Registry};
use gobby_terminals::repository::Terminal;
use gobby_terminals::write::verified_submit::{ComposerProbe, ComposerState};
use gobby_terminals::write::{
    Coordinator, Delivery, Kind, Origin, Outcome, Runtime, Runtimes, Stage, Step, WriteFailure,
    WriteRequest,
};
use gobby_terminals::ws::{
    AttachFailure, CreateOutcome, CreateTerminal, EffectUnavailable, FrameStream, Locator,
    TerminalEffects, TerminalHandle, TerminalLease,
};
use serde_json::{Value, json};
use tokio::sync::mpsc::Receiver;
use tokio::sync::{Mutex, Notify};
use uuid::Uuid;

use super::super::tests::{Hub, LOCAL, NODE, PROJECT, USER, id};
use super::super::{
    NativeAttentionHost, PaneForeground, ResolvedRoute, TerminalHandles, TerminalRoute, TurnProbe,
};
use crate::nodes::HubNodes;
use crate::nodes::registry::CommandReceiver;
use crate::pane_detection::pane_fingerprint;
use crate::run_terminal::{RunHost, RunHostControl};
use crate::state_services::terminal_effects::NodeRuntime;

const STRANGER: Uuid = Uuid::from_u128(0x2725_4000_0000_4000_8000_0000_0000_0001);
const DEPLOYMENT: &str = "attention-answer-fixture";
const LIMIT: Duration = Duration::from_secs(10);
/// Two prompts the generic question detector reads. The words are the secrets R16 looks for.
const PROMPT: &str = "pane-secret-one\n\u{276f} 1. Yes\n  2. No\n";
const CHANGED: &str = "pane-secret-two\n\u{276f} 1. Keep\n  2. Drop\n";
const ANSWER: &str = "answer-secret\nsecond line";

/// How the machine owner lookup answers.
#[derive(Clone, Copy, PartialEq)]
enum Owners {
    Stored,
    Unknown,
    Failing,
}

/// The pane, its host and the machine owners, with a record of every effect.
struct Pane {
    pool: Arc<Pool>,
    screen: StdMutex<String>,
    captures: StdMutex<Vec<(String, String, usize, usize)>>,
    capture_fails: AtomicBool,
    /// SQL run once, after a capture was read and before it is returned.
    after_capture: StdMutex<Option<String>>,
    /// Holds the capture until `resume`.
    hold: AtomicBool,
    /// Holds the machine owner lookup until `resume`.
    hold_owner: AtomicBool,
    held: Notify,
    resume: Notify,
    /// Each step typed, with the terminal's unresolved writes at that moment.
    typed: StdMutex<Vec<(Step, Value)>>,
    delivery: StdMutex<Result<Delivery, WriteFailure>>,
    owners: StdMutex<Owners>,
}

impl Pane {
    fn steps(&self) -> Vec<Step> {
        let typed = self.typed.lock().unwrap();
        typed.iter().map(|(step, _)| step.clone()).collect()
    }

    fn captures(&self) -> usize {
        self.captures.lock().unwrap().len()
    }

    /// Waits for `resume` when `hold` was set, once.
    async fn pause(&self, hold: &AtomicBool) {
        if hold.swap(false, Ordering::SeqCst) {
            self.held.notify_one();
            self.resume.notified().await;
        }
    }
}

struct Host(Arc<Pane>);

impl RunHost for Host {
    fn open(&self) -> BoxFut<'_, Result<Box<dyn RunHostControl>, ControlError>> {
        Box::pin(async { Ok(Box::new(Host(Arc::clone(&self.0))) as Box<dyn RunHostControl>) })
    }

    fn pid(&self) -> Option<u32> {
        None
    }
}

impl RunHostControl for Host {
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>> {
        panic!("an answer lists no terminals")
    }

    fn snapshot<'a>(
        &'a mut self,
        host_terminal_id: &'a str,
        mode: &'a str,
        max_bytes: usize,
        max_lines: usize,
    ) -> BoxFut<'a, Result<Snapshot, ControlError>> {
        Box::pin(async move {
            let pane = &self.0;
            pane.captures.lock().unwrap().push((
                host_terminal_id.into(),
                mode.into(),
                max_bytes,
                max_lines,
            ));
            pane.pause(&pane.hold).await;
            if pane.capture_fails.load(Ordering::SeqCst) {
                return Err(ControlError::Closed);
            }
            let text = pane.screen.lock().unwrap().clone();
            let change = pane.after_capture.lock().unwrap().take();
            if let Some(change) = change {
                let client = pane.pool.get().await.expect("fixture connection");
                client.batch_execute(&change).await.expect("fixture change");
            }
            Ok(Snapshot {
                mode: mode.into(),
                text,
                ..Snapshot::default()
            })
        })
    }

    fn kill_reporting<'a>(
        &'a mut self,
        _: &'a str,
        _: u64,
    ) -> BoxFut<'a, Result<bool, ControlError>> {
        panic!("an answer kills no terminal")
    }
}

impl Runtime for Pane {
    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFut<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            let client = self.pool.get().await.expect("fixture connection");
            let row = client
                .query_one(
                    "SELECT unresolved_writes FROM terminals WHERE id = $1",
                    &[&terminal.id],
                )
                .await
                .expect("the written terminal");
            self.typed.lock().unwrap().push((step.clone(), row.get(0)));
            self.delivery.lock().unwrap().clone()
        })
    }
}

impl ComposerProbe for Pane {
    fn read<'a>(&'a self, _: &'a Terminal) -> BoxFut<'a, ComposerState> {
        panic!("an answer reads no composer")
    }
}

impl TurnProbe for Pane {
    fn turn_open(&self, _: Uuid) -> BoxFut<'_, Option<bool>> {
        panic!("an answer reads no turn")
    }
}

impl PaneForeground for Pane {
    fn foreground<'a>(&'a self, _: &'a Terminal) -> BoxFut<'a, ForegroundProcess> {
        panic!("an answer reads no foreground process")
    }
}

struct Lookup(Arc<Pane>);

impl TerminalEffects for Lookup {
    fn terminal(&self, _: Uuid) -> BoxFut<'_, Result<Option<Terminal>, EffectUnavailable>> {
        panic!("an answer reads its terminal from the pool")
    }

    fn machine_owner(&self, machine: Uuid) -> BoxFut<'_, Result<Option<Uuid>, EffectUnavailable>> {
        Box::pin(async move {
            self.0.pause(&self.0.hold_owner).await;
            let owners = *self.0.owners.lock().unwrap();
            match owners {
                Owners::Failing => Err(EffectUnavailable),
                Owners::Unknown => Ok(None),
                Owners::Stored => {
                    let client = self.0.pool.get().await.map_err(|_| EffectUnavailable)?;
                    let row = client
                        .query_opt(
                            "SELECT owner_user_id FROM machines WHERE id = $1",
                            &[&machine],
                        )
                        .await
                        .map_err(|_| EffectUnavailable)?;
                    Ok(row.and_then(|row| row.get(0)))
                }
            }
        })
    }

    fn locate<'a>(&'a self, _: &'a Terminal) -> BoxFut<'a, Result<Locator, AttachFailure>> {
        panic!("an answer attaches to no terminal")
    }

    fn open<'a>(
        &'a self,
        _: &'a Locator,
        _: RenderEncoding,
    ) -> BoxFut<'a, Result<Box<dyn FrameStream>, AttachFailure>> {
        panic!("an answer opens no frame stream")
    }

    fn history<'a>(&'a self, _: &'a Terminal) -> BoxFut<'a, Result<Snapshot, EffectUnavailable>> {
        panic!("an answer reads no history")
    }

    fn create(&self, _: CreateTerminal) -> BoxFut<'_, CreateOutcome> {
        panic!("an answer creates no terminal")
    }

    fn kill<'a>(&'a self, _: &'a Terminal) -> BoxFut<'a, Result<bool, String>> {
        panic!("an answer kills no terminal")
    }
}

struct Route(ResolvedRoute);

impl TerminalRoute for Route {
    fn resolve(&self) -> Option<ResolvedRoute> {
        Some(self.0.clone())
    }
}

struct Rig {
    hub: Hub,
    pane: Arc<Pane>,
    store: Arc<AttentionStore>,
    family: Arc<AttentionFamily>,
    coordinator: Arc<Coordinator>,
    lease: Arc<TerminalHandle>,
    events: Arc<StdMutex<Vec<Value>>>,
    node: Mutex<CommandReceiver>,
    _lifecycle: Receiver<LifecycleEvent>,
}

fn owner() -> Caller {
    user(USER)
}

fn user(user: Uuid) -> Caller {
    Caller::ApiKey {
        user_id: user.to_string(),
        machine_id: LOCAL.to_string(),
        key_id: id(0xfff0).to_string(),
    }
}

impl Rig {
    async fn new() -> Result<Self> {
        let hub = Hub::with(|_| None).await?;
        let pool = Arc::clone(&hub.pool);
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash)
                     VALUES ('{STRANGER}', 'stranger@example.test', 'Stranger', 'fixture');
                 INSERT INTO deployment_runtime
                     (deployment_token, fencing_epoch, grant_signing_secret)
                     VALUES ('{DEPLOYMENT}', 1, 'fixture');
                 INSERT INTO detection_manifests (provider_id, version, engine, content, source)
                     VALUES ('codex', '1', 1, E'id = \"codex\"\\nversion = \"1\"\\nengine = 1\\n\\n[[rules]]\\nid = \"fixture\"\\nstate = \"idle\"\\npriority = 10\\nregion = \"whole_recent\"\\ncontains = [\"unmatched\"]\\n', 'user')
                     ON CONFLICT (provider_id) DO UPDATE SET content = EXCLUDED.content;"
            ))
            .await?;
        pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
        let pane = Arc::new(Pane {
            pool: Arc::clone(&pool),
            screen: StdMutex::new(PROMPT.into()),
            captures: StdMutex::default(),
            capture_fails: AtomicBool::new(false),
            after_capture: StdMutex::default(),
            hold: AtomicBool::new(false),
            hold_owner: AtomicBool::new(false),
            held: Notify::new(),
            resume: Notify::new(),
            typed: StdMutex::default(),
            delivery: StdMutex::new(Ok(Delivery::Delivered)),
            owners: StdMutex::new(Owners::Stored),
        });
        let nodes = Arc::new(HubNodes {
            db: Arc::clone(&pool),
            registry: Default::default(),
            timing: Default::default(),
        });
        let (connection, _close, node) = nodes.registry.register(NODE);
        assert!(nodes.registry.mark_live(NODE, connection));
        let (leases, lifecycle) = Registry::new(16);
        let leases = Arc::new(leases);
        let runtime: Arc<dyn Runtime> = pane.clone();
        let coordinator = Arc::new(
            Coordinator::new(
                Arc::clone(&pool),
                Arc::clone(&leases),
                Runtimes {
                    native: Some(runtime),
                },
            )
            .with_node_runtime(LOCAL, Arc::new(NodeRuntime(Some(nodes)))),
        );
        let events = Arc::new(StdMutex::new(Vec::new()));
        let published = Arc::clone(&events);
        let store = Arc::new(AttentionStore::new(
            Arc::clone(&pool),
            || (Utc::now(), Instant::now()),
            move |event| {
                let published = Arc::clone(&published);
                Box::pin(async move { published.lock().unwrap().push(event) })
            },
        ));
        let lease = Arc::new(TerminalHandle::default());
        lease.bind(TerminalLease::new(Arc::new(Lookup(Arc::clone(&pane)))));
        let handles = TerminalHandles {
            route: Arc::new(Route(ResolvedRoute {
                coordinator: Arc::clone(&coordinator),
                leases,
            })),
            ledger: Arc::new(Mutex::new(ComposerLedger::default())),
            probe: pane.clone(),
            turn: pane.clone(),
            foreground: pane.clone(),
            attention: Arc::clone(&store),
            screen: Arc::new(Host(Arc::clone(&pane))),
            lease: Arc::clone(&lease),
        };
        let host = NativeAttentionHost::new(pool, LOCAL, Some(handles), Arc::new(|_| {}));
        let family =
            AttentionFamily::new(Some(Arc::clone(&store))).with_attention_host(Arc::new(host));
        Ok(Self {
            hub,
            pane,
            store,
            family: Arc::new(family),
            coordinator,
            lease,
            events,
            node: Mutex::new(node),
            _lifecycle: lifecycle,
        })
    }

    async fn sql(&self, statements: &str) -> Result<()> {
        Ok(self.hub.pool.get().await?.batch_execute(statements).await?)
    }

    /// A session with a live terminal on `machine` and a blocked prompt.
    async fn seat(&self, n: u128, machine: Uuid) -> Result<(Uuid, AttentionState)> {
        let (session, terminal) = (id(n), id(n + 1));
        self.hub
            .session(session, "active", 0, "terminal", None)
            .await?;
        self.hub
            .terminal(terminal, machine, PROJECT, "live", Some(session))
            .await?;
        Ok((terminal, self.blocked(&format!("session:{session}")).await?))
    }

    /// A run whose terminal is on `machine`; the run's own session holds no terminal.
    async fn run(&self, n: u128, machine: Uuid, provider: &str) -> Result<(Uuid, AttentionState)> {
        let (child, terminal, run) = (id(n), id(n + 1), id(n + 2));
        self.hub
            .session(child, "active", 1, "terminal", None)
            .await?;
        self.hub
            .terminal(terminal, machine, PROJECT, "live", None)
            .await?;
        self.sql(&format!(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                 provider, prompt, status, terminal_id)
                 VALUES ('{run}', '{machine}', '{child}', '{child}', '{provider}', '', 'running',
                         '{terminal}');
             UPDATE terminals SET agent_run_id = '{run}' WHERE id = '{terminal}'"
        ))
        .await?;
        Ok((terminal, self.blocked(&format!("run:{run}")).await?))
    }

    async fn blocked(&self, entry: &str) -> Result<AttentionState> {
        let fingerprint = pane_fingerprint(PROMPT);
        let payload =
            json!({"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]});
        let result = self
            .store
            .transition(AttentionTransition {
                entry_id: entry,
                state: Some("blocked"),
                reason: Some("question"),
                kind: Some("actionable"),
                fingerprint: Some(&fingerprint),
                payload: Some(&payload),
                ..AttentionTransition::default()
            })
            .await?;
        self.events.lock().unwrap().clear();
        result.current.context("the seeded episode")
    }

    /// The stored row, read past the lease and the roster's filter, which hides a cleared one.
    async fn episode(&self, entry: &str) -> Result<AttentionState> {
        let sql = "SELECT * FROM attention_states WHERE entry_id = $1";
        let row = self.hub.pool.get().await?.query_one(sql, &[&entry]).await?;
        Ok(AttentionState::from_row(&row)?)
    }

    async fn post(
        &self,
        entry: &str,
        action: &str,
        caller: Caller,
        body: &Value,
    ) -> Result<(StatusCode, Value)> {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(format!("/api/attention/{entry}/{action}"))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(body)?))?;
        request.extensions_mut().insert(Admission::Admitted(caller));
        let route: &dyn RouteFamily<()> = &*self.family;
        let peer = SocketAddr::from(([127, 0, 0, 1], 8080));
        let response = tokio::time::timeout(LIMIT, route.serve_claim(&(), peer, request))
            .await?
            .expect_err("the attention family answers its own route");
        let status = response.status();
        let body = to_bytes(response.into_body(), 64 * 1024).await?;
        Ok((status, serde_json::from_slice(&body)?))
    }

    async fn respond(
        &self,
        episode: &AttentionState,
        caller: Caller,
        answer: Value,
    ) -> Result<(StatusCode, Value)> {
        let body = json!({
            "attention_id": episode.attention_id,
            "fingerprint": episode.fingerprint,
            "answer": answer,
        });
        self.post(&episode.entry_id, "respond", caller, &body).await
    }

    /// Answers `text` and expects `status` and `body`, no capture unless `captured`, nothing
    /// typed and the stored episode as it was.
    async fn refused(
        &self,
        episode: &AttentionState,
        caller: Caller,
        expected: (StatusCode, Value),
        captured: bool,
    ) -> Result<()> {
        let before = self.pane.captures();
        let answer = self
            .respond(episode, caller, json!({"text": ANSWER}))
            .await?;
        assert_eq!(answer, expected);
        assert_eq!(self.pane.captures() > before, captured, "captured");
        assert_eq!(self.pane.steps(), []);
        assert_eq!(&self.episode(&episode.entry_id).await?, episode);
        Ok(())
    }

    /// Answers the next node command with `reply` and returns the command's payload.
    async fn node_reply(&self, mut reply: Value) -> Result<Value> {
        let mut node = self.node.lock().await;
        let frame = tokio::time::timeout(LIMIT, node.recv())
            .await?
            .context("the node command")?;
        let frame = serde_json::to_value(frame)?;
        reply["type"] = json!("reply");
        reply["v"] = frame["v"].clone();
        reply["request_id"] = frame["request_id"].clone();
        node.resolve(serde_json::from_value(reply)?);
        Ok(frame["payload"].clone())
    }

    async fn node_is_quiet(&self) {
        let mut node = self.node.lock().await;
        let frame = tokio::time::timeout(Duration::from_millis(50), node.recv()).await;
        assert!(frame.is_err(), "no command reaches the node");
    }
}

fn accepted(episode: &AttentionState) -> (StatusCode, Value) {
    (
        StatusCode::OK,
        json!({"status": "accepted", "entry_id": episode.entry_id}),
    )
}

fn refusal(status: StatusCode, detail: Value) -> (StatusCode, Value) {
    (status, json!({ "detail": detail }))
}

fn injection_failed() -> (StatusCode, Value) {
    refusal(
        StatusCode::BAD_GATEWAY,
        json!({"code": "injection_failed", "stage": "none"}),
    )
}

fn unavailable() -> (StatusCode, Value) {
    refusal(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"code": "attention_unavailable"}),
    )
}

fn step(kind: Kind, payload: &str) -> Step {
    Step {
        kind,
        payload: payload.into(),
        submit: kind == Kind::Text,
    }
}

/// R5.
#[tokio::test]
async fn an_answer_is_typed_once_in_its_own_form() -> Result<()> {
    let rig = Rig::new().await?;
    let answers = [
        (json!({"option": 2}), step(Kind::Text, "2")),
        (json!({"text": ANSWER}), step(Kind::Text, ANSWER)),
        (json!({"key": "escape"}), step(Kind::Key, "escape")),
    ];
    for (n, (answer, typed)) in (0u128..).zip(answers) {
        let (terminal, episode) = rig.seat(0x10 + n * 2, LOCAL).await?;
        assert_eq!(
            rig.respond(&episode, owner(), answer).await?,
            accepted(&episode)
        );
        let (step, unresolved) = rig.pane.typed.lock().unwrap().pop().context("typed")?;
        assert_eq!(step, typed);
        assert_eq!(rig.pane.steps(), []);
        let key = format!("attention-respond:{}", episode.attention_id);
        assert_eq!(unresolved[&key]["origin"], "attention");
        assert_eq!(
            rig.pane.captures.lock().unwrap().pop(),
            Some((format!("wake-{terminal}"), "text".into(), 262_144, 15)),
        );
        let row = rig.hub.pool.get().await?;
        let left: Value = row
            .query_one(
                "SELECT unresolved_writes FROM terminals WHERE id = $1",
                &[&terminal],
            )
            .await?
            .get(0);
        assert_eq!(left, json!({}));
        assert_eq!(rig.episode(&episode.entry_id).await?.state, None);
    }
    Ok(())
}

/// R6.
#[tokio::test]
async fn a_changed_prompt_is_refused_with_its_new_identity() -> Result<()> {
    let rig = Rig::new().await?;
    let (_, episode) = rig.seat(0x10, LOCAL).await?;
    *rig.pane.screen.lock().unwrap() = CHANGED.into();
    let answer = rig.respond(&episode, owner(), json!({"option": 1})).await?;
    let moved = rig.episode(&episode.entry_id).await?;
    assert_eq!(
        answer,
        refusal(
            StatusCode::CONFLICT,
            json!({
                "code": "prompt_changed", "attention_id": moved.attention_id,
                "fingerprint": pane_fingerprint(CHANGED),
            }),
        ),
    );
    assert_ne!(moved.attention_id, episode.attention_id);
    assert_eq!(moved.state.as_deref(), Some("blocked"));
    assert_eq!(moved.fingerprint, Some(pane_fingerprint(CHANGED)));
    assert_eq!(rig.pane.steps(), []);
    Ok(())
}

/// R7, S2 and S3: ownership of the machine typed into, for a session's terminal and a run's.
#[tokio::test]
async fn only_the_machine_owner_may_answer() -> Result<()> {
    let rig = Rig::new().await?;
    let seats = [
        rig.seat(0x10, LOCAL).await?.1,
        rig.seat(0x20, NODE).await?.1,
        rig.run(0x30, LOCAL, "codex").await?.1,
        rig.run(0x40, NODE, "codex").await?.1,
    ];
    for episode in &seats {
        let forbidden = |code: &str| refusal(StatusCode::FORBIDDEN, json!({"code": code}));
        rig.refused(
            episode,
            user(STRANGER),
            forbidden("machine_not_owned"),
            false,
        )
        .await?;
        *rig.pane.owners.lock().unwrap() = Owners::Unknown;
        rig.refused(episode, owner(), forbidden("machine_not_found"), false)
            .await?;
        *rig.pane.owners.lock().unwrap() = Owners::Failing;
        rig.refused(episode, owner(), unavailable(), false).await?;
        *rig.pane.owners.lock().unwrap() = Owners::Stored;
    }
    rig.node_is_quiet().await;
    let run = &seats[2];
    assert_eq!(
        rig.respond(run, Caller::BreakGlass, json!({"option": 1}))
            .await?,
        accepted(run),
        "the operator credential has no user to compare",
    );
    assert_eq!(rig.pane.steps(), [step(Kind::Text, "1")]);
    Ok(())
}

/// S1: a stored reference alone never makes a terminal the entry's.
#[tokio::test]
async fn a_terminal_that_is_not_the_entrys_takes_no_answer() -> Result<()> {
    let rig = Rig::new().await?;
    let (own, episode) = rig.seat(0x10, LOCAL).await?;
    let (_, run) = rig.run(0x20, LOCAL, "codex").await?;
    let other = id(0x30);
    rig.hub
        .session(other, "active", 0, "terminal", None)
        .await?;
    rig.sql(&format!(
        "UPDATE sessions SET terminal_context = '{{\"gobby_terminal_id\": \"{own}\"}}'
             WHERE id = '{}'",
        id(0x10)
    ))
    .await?;
    for binding in ["NULL".to_owned(), format!("'{other}'")] {
        rig.sql(&format!(
            "UPDATE terminals SET session_id = {binding} WHERE id = '{own}'"
        ))
        .await?;
        rig.refused(&episode, owner(), injection_failed(), false)
            .await?;
    }
    rig.sql(&format!(
        "UPDATE terminals SET agent_run_id = NULL WHERE id = '{}'",
        id(0x21)
    ))
    .await?;
    rig.refused(&run, owner(), injection_failed(), false)
        .await?;
    Ok(())
}

/// The run names the provider before its session does. Without a detector nothing is touched.
#[tokio::test]
async fn an_answer_needs_the_entrys_own_detector() -> Result<()> {
    let rig = Rig::new().await?;
    let (_, unlisted) = rig.run(0x10, LOCAL, "unlisted").await?;
    let (_, listed) = rig.run(0x20, LOCAL, "codex").await?;
    let (_, session) = rig.seat(0x30, LOCAL).await?;
    rig.sql(&format!(
        "UPDATE sessions SET source = 'unlisted' WHERE id IN ('{}', '{}')",
        id(0x20),
        id(0x30)
    ))
    .await?;
    for episode in [&unlisted, &session] {
        let answer = rig.respond(episode, owner(), json!({"option": 1})).await?;
        assert_eq!(answer, unavailable());
        assert_eq!(&rig.episode(&episode.entry_id).await?, episode);
        assert_eq!(rig.pane.steps(), []);
    }
    assert_eq!(
        rig.respond(&listed, owner(), json!({"option": 1})).await?,
        accepted(&listed),
    );
    Ok(())
}

/// R8 and A: the node gets the prompt's identity, and its refusal keeps the episode.
#[tokio::test]
async fn a_remote_answer_carries_the_prompt_identity() -> Result<()> {
    let rig = Rig::new().await?;
    let refusals = ["prompt_changed", "invalid_payload"].map(|code| {
        (
            json!({"ok": false, "error": {"code": code, "message": "refused", "stage": "none"}}),
            refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"code": code, "stage": "none"}),
            ),
            true,
        )
    });
    let unknown = (
        json!({"ok": false, "error": {"code": "lost", "message": "unknown", "stage": null}}),
        refusal(
            StatusCode::BAD_GATEWAY,
            json!({"code": "injection_indeterminate", "stage": "partial"}),
        ),
        false,
    );
    let (terminal, first) = rig.seat(0x10, NODE).await?;
    for (reply, expected, kept) in refusals.into_iter().chain([unknown]) {
        let (answer, sent) = tokio::join!(
            rig.respond(&first, owner(), json!({"text": ANSWER})),
            rig.node_reply(reply),
        );
        assert_eq!(answer?, expected);
        assert_eq!(
            sent?,
            json!({
                "terminal_id": terminal, "kind": "text", "data": ANSWER, "submit": true,
                "attention_id": first.attention_id, "fingerprint": first.fingerprint,
            }),
        );
        let after = rig.episode(&first.entry_id).await?;
        assert_eq!(after == first, kept, "episode kept");
        assert_eq!(after.state.is_none(), !kept, "episode retired");
    }
    let (_, second) = rig.seat(0x20, NODE).await?;
    let (answer, sent) = tokio::join!(
        rig.respond(&second, owner(), json!({"key": "enter"})),
        rig.node_reply(json!({"ok": true, "result": {}})),
    );
    assert_eq!(answer?, accepted(&second));
    let sent = sent?;
    assert_eq!(
        (&sent["kind"], &sent["submit"]),
        (&json!("key"), &json!(false))
    );
    assert_eq!(rig.episode(&second.entry_id).await?.state, None);
    assert_eq!((rig.pane.captures(), rig.pane.steps().len()), (0, 0));
    Ok(())
}

/// R9: the prompt still on the pane opens a new episode after a write that failed.
#[tokio::test]
async fn a_failed_local_write_detects_the_prompt_again() -> Result<()> {
    let rig = Rig::new().await?;
    let failed = Err(WriteFailure {
        stage: Stage::None,
        code: "refused".into(),
        detail: "no bytes".into(),
    });
    let uncertain = Ok(Delivery::Uncertain {
        detail: "lost".into(),
    });
    let indeterminate = refusal(
        StatusCode::BAD_GATEWAY,
        json!({"code": "injection_indeterminate", "stage": "partial"}),
    );
    for (n, delivery, expected) in [
        (0x10, failed, injection_failed()),
        (0x20, uncertain, indeterminate),
    ] {
        let (_, episode) = rig.seat(n, LOCAL).await?;
        *rig.pane.delivery.lock().unwrap() = delivery;
        let answer = rig.respond(&episode, owner(), json!({"option": 1})).await?;
        assert_eq!(answer, expected);
        let again = rig.episode(&episode.entry_id).await?;
        assert_eq!(again.state.as_deref(), Some("blocked"));
        assert_eq!(again.fingerprint, episode.fingerprint);
        assert_ne!(again.attention_id, episode.attention_id);
    }
    assert_eq!(rig.pane.steps().len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_failed_capture_keeps_the_episode() -> Result<()> {
    let rig = Rig::new().await?;
    let (_, episode) = rig.seat(0x10, LOCAL).await?;
    rig.pane.capture_fails.store(true, Ordering::SeqCst);
    rig.refused(&episode, owner(), injection_failed(), true)
        .await
}

/// R13, before the episode is cleared.
#[tokio::test]
async fn a_target_that_changes_after_the_capture_takes_nothing() -> Result<()> {
    let rig = Rig::new().await?;
    let other = id(0x90);
    rig.hub
        .session(other, "active", 0, "terminal", None)
        .await?;
    let changes = [
        "state = 'exited'".to_owned(),
        "session_id = NULL".to_owned(),
        format!("session_id = '{other}'"),
        "attempt_generation = attempt_generation + 1".to_owned(),
    ];
    for (n, change) in (1u128..).zip(changes) {
        let (terminal, episode) = rig.seat(n * 0x10, LOCAL).await?;
        *rig.pane.after_capture.lock().unwrap() = Some(format!(
            "UPDATE terminals SET {change} WHERE id = '{terminal}'"
        ));
        rig.refused(&episode, owner(), injection_failed(), true)
            .await
            .context(change)?;
    }
    let (_, elsewhere) = rig.run(0xa0, LOCAL, "codex").await?;
    let elsewhere = elsewhere.entry_id.trim_start_matches("run:");
    let changes = ["NULL".to_owned(), format!("'{elsewhere}'")];
    for (n, run) in (0xb_u128..).zip(changes) {
        let (terminal, episode) = rig.run(n * 0x10, LOCAL, "codex").await?;
        *rig.pane.after_capture.lock().unwrap() = Some(format!(
            "UPDATE terminals SET agent_run_id = {run} WHERE id = '{terminal}'"
        ));
        rig.refused(&episode, owner(), injection_failed(), true)
            .await
            .context(run)?;
    }
    Ok(())
}

impl Rig {
    /// Runs `change` in the transaction that clears an episode, so it holds before the write.
    async fn on_clear(&self, change: &str) -> Result<()> {
        // Only the database owner may create these. The role returns to the runtime's at COMMIT.
        self.sql(&format!(
            "BEGIN;
             SET LOCAL ROLE NONE;
             CREATE FUNCTION change_on_clear() RETURNS trigger LANGUAGE plpgsql AS $$
               BEGIN {change}; RETURN NULL; END; $$;
             CREATE TRIGGER change_on_clear AFTER UPDATE ON attention_states FOR EACH ROW
               WHEN (NEW.state IS NULL) EXECUTE FUNCTION change_on_clear();
             COMMIT;"
        ))
        .await
    }
}

/// R13, between the clear and the write. The terminal is no longer the entry's, so the prompt on
/// it stays cleared.
#[tokio::test]
async fn a_target_that_changes_after_the_clear_takes_nothing() -> Result<()> {
    let rig = Rig::new().await?;
    let (terminal, episode) = rig.seat(0x10, LOCAL).await?;
    rig.on_clear(&format!(
        "UPDATE terminals SET session_id = NULL WHERE id = '{terminal}'"
    ))
    .await?;
    let answer = rig.respond(&episode, owner(), json!({"option": 1})).await?;
    assert_eq!(answer, injection_failed());
    assert_eq!(rig.pane.captures(), 1);
    assert_eq!(rig.pane.steps(), []);
    assert_eq!(rig.episode(&episode.entry_id).await?.state, None);
    Ok(())
}

/// R13, between the clear and the write, on a terminal that is still the entry's: the answer's own
/// redetect blocks the entry again before it returns.
#[tokio::test]
async fn a_new_attempt_after_the_clear_shows_the_prompt_again() -> Result<()> {
    let rig = Rig::new().await?;
    let (terminal, episode) = rig.seat(0x10, LOCAL).await?;
    rig.on_clear(&format!(
        "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = '{terminal}'"
    ))
    .await?;
    let answer = rig.respond(&episode, owner(), json!({"option": 1})).await?;
    assert_eq!(answer, injection_failed());
    assert_eq!(rig.pane.steps(), []);
    let again = rig.episode(&episode.entry_id).await?;
    assert_eq!(again.state.as_deref(), Some("blocked"));
    assert_eq!(again.fingerprint, episode.fingerprint);
    assert_ne!(again.attention_id, episode.attention_id);
    Ok(())
}

/// R14.
#[tokio::test]
async fn the_same_answer_sent_twice_is_typed_once() -> Result<()> {
    let rig = Rig::new().await?;
    let (_, episode) = rig.seat(0x10, LOCAL).await?;
    let (one, two) = tokio::join!(
        rig.respond(&episode, owner(), json!({"option": 1})),
        rig.respond(&episode, owner(), json!({"option": 1})),
    );
    let (one, two) = (one?, two?);
    let (won, lost) = if one.0 == StatusCode::OK {
        (one, two)
    } else {
        (two, one)
    };
    assert_eq!(won, accepted(&episode));
    assert_eq!(
        (lost.0, &lost.1["detail"]["code"]),
        (StatusCode::CONFLICT, &json!("stale_episode"))
    );
    assert_eq!(rig.pane.steps(), [step(Kind::Text, "1")]);
    Ok(())
}

/// Ruling r3, point 1: one lock hold from the capture to the write.
#[tokio::test]
async fn another_write_waits_until_the_answer_is_typed() -> Result<()> {
    let rig = Rig::new().await?;
    let (terminal, episode) = rig.seat(0x10, LOCAL).await?;
    rig.pane.hold.store(true, Ordering::SeqCst);
    let answer = rig.respond(&episode, owner(), json!({"option": 1}));
    let other = async {
        tokio::time::timeout(LIMIT, rig.pane.held.notified()).await?;
        let write = rig.coordinator.write(WriteRequest {
            terminal_id: terminal,
            action_key: "other".into(),
            origin: Origin::Daemon,
            step: step(Kind::Text, "other"),
            lease: None,
            idempotency_key: None,
            fence: None,
        });
        tokio::pin!(write);
        let early = tokio::time::timeout(Duration::from_millis(200), &mut write).await;
        assert!(early.is_err(), "the other write waits for the answer");
        rig.pane.resume.notify_one();
        anyhow::Ok(write.await?)
    };
    let (answer, other) = tokio::join!(answer, other);
    assert_eq!(answer?, accepted(&episode));
    assert_eq!(other?, Outcome::Delivered);
    assert_eq!(
        rig.pane.steps(),
        [step(Kind::Text, "1"), step(Kind::Text, "other")],
    );
    Ok(())
}

/// How a daemon loses its lease.
#[derive(Clone, Copy, Debug)]
enum Loss {
    Superseded,
    Revoked,
    /// Superseded, then held again under the next epoch.
    Regained,
}

impl Rig {
    /// Loses the lease at the point the pane holds, while `answer` runs.
    async fn lose_during<T>(&self, loss: Loss, answer: impl Future<Output = T>) -> Result<T> {
        let lost = async {
            tokio::time::timeout(LIMIT, self.pane.held.notified())
                .await
                .context("the answer never reached the held point")?;
            self.lose(loss).await?;
            self.pane.resume.notify_one();
            anyhow::Ok(())
        };
        let (answer, lost) = tokio::join!(answer, lost);
        lost?;
        Ok(answer)
    }

    async fn lose(&self, loss: Loss) -> Result<()> {
        match loss {
            Loss::Superseded => {
                self.sql("UPDATE deployment_runtime SET fencing_epoch = 2")
                    .await
            }
            Loss::Revoked => {
                self.hub.pool.revoke_fence();
                Ok(())
            }
            Loss::Regained => {
                self.sql("UPDATE deployment_runtime SET fencing_epoch = 2")
                    .await?;
                let next = WriteFence::new(DEPLOYMENT, 2);
                self.hub.pool.rebind_fence(next);
                Ok(())
            }
        }
    }
}

/// R11 for respond: each control answer is typed first, so the refusal is the lost lease's.
#[tokio::test]
async fn a_lost_lease_types_no_answer() -> Result<()> {
    for loss in [Loss::Superseded, Loss::Revoked] {
        let rig = Rig::new().await?;
        let (_, control) = rig.seat(0x10, LOCAL).await?;
        let (_, local) = rig.seat(0x20, LOCAL).await?;
        let (_, remote) = rig.seat(0x30, NODE).await?;
        let answer = rig.respond(&control, owner(), json!({"option": 1})).await?;
        assert_eq!(answer, accepted(&control));
        rig.events.lock().unwrap().clear();
        rig.lose(loss).await?;
        for episode in [&local, &remote] {
            let answer = rig.respond(episode, owner(), json!({"option": 1})).await?;
            assert_eq!(answer, unavailable(), "{loss:?}");
            assert_eq!(&rig.episode(&episode.entry_id).await?, episode);
        }
        rig.node_is_quiet().await;
        assert_eq!(rig.pane.steps().len(), 1, "only the control was typed");
        assert_eq!(*rig.events.lock().unwrap(), Vec::<Value>::new());
    }
    Ok(())
}

/// R11, with the lease lost while the answer is under way.
#[tokio::test]
async fn a_lease_lost_after_the_capture_types_no_answer() -> Result<()> {
    for loss in [Loss::Superseded, Loss::Revoked] {
        let rig = Rig::new().await?;
        let (_, episode) = rig.seat(0x10, LOCAL).await?;
        rig.pane.hold.store(true, Ordering::SeqCst);
        let answer = rig.refused(&episode, owner(), unavailable(), true);
        rig.lose_during(loss, answer).await??;
        assert_eq!(*rig.events.lock().unwrap(), Vec::<Value>::new());
    }
    Ok(())
}

/// R11 for a remote answer, with the lease lost once its terminal is resolved.
#[tokio::test]
async fn a_lease_lost_at_the_owner_check_sends_no_node_command() -> Result<()> {
    for loss in [Loss::Superseded, Loss::Revoked] {
        let rig = Rig::new().await?;
        let (_, episode) = rig.seat(0x10, NODE).await?;
        rig.pane.hold_owner.store(true, Ordering::SeqCst);
        let answer = rig.refused(&episode, owner(), unavailable(), false);
        rig.lose_during(loss, answer).await??;
        rig.node_is_quiet().await;
        assert_eq!(*rig.events.lock().unwrap(), Vec::<Value>::new());
    }
    Ok(())
}

/// The front door runs a request inside its pool's fence capture. An answer admitted under one
/// lease is refused once that lease is gone, even when the daemon holds the next one.
#[tokio::test]
async fn an_answer_is_never_typed_under_the_next_lease() -> Result<()> {
    for machine in [LOCAL, NODE] {
        let rig = Rig::new().await?;
        let (_, episode) = rig.seat(0x10, machine).await?;
        let local = machine == LOCAL;
        let hold = if local {
            &rig.pane.hold
        } else {
            &rig.pane.hold_owner
        };
        hold.store(true, Ordering::SeqCst);
        let answer = rig.refused(&episode, owner(), unavailable(), local);
        let answer = rig.hub.pool.capture_fence().scope(answer);
        rig.lose_during(Loss::Regained, answer).await??;
        rig.node_is_quiet().await;
        assert_eq!(*rig.events.lock().unwrap(), Vec::<Value>::new());
    }
    Ok(())
}

/// The same for metadata and seen.
#[tokio::test]
async fn no_update_is_stored_under_the_next_lease() -> Result<()> {
    let rig = Rig::new().await?;
    let (_, episode) = rig.seat(0x10, LOCAL).await?;
    let admitted = rig.hub.pool.capture_fence();
    rig.lose(Loss::Regained).await?;
    let entry = &episode.entry_id;
    let seen = json!({"attention_id": episode.attention_id});
    let metadata = json!({"text": "working", "ttl_ms": 60_000});
    let mut answers = Vec::new();
    for (action, body) in [("seen", seen), ("metadata", metadata)] {
        let update = rig.post(entry, action, owner(), &body);
        answers.push((action, admitted.clone().scope(update).await?));
    }
    assert_eq!(
        answers,
        [("seen", unavailable()), ("metadata", unavailable())]
    );
    assert_eq!(rig.episode(entry).await?, episode);
    assert!(rig.store.get_metadata(entry).await.is_none());
    assert_eq!(*rig.events.lock().unwrap(), Vec::<Value>::new());
    Ok(())
}

/// R11, with the lease lost between the clear and the write. The clear was still allowed.
#[tokio::test]
async fn a_lease_lost_after_the_clear_types_no_answer() -> Result<()> {
    let rig = Rig::new().await?;
    let (_, episode) = rig.seat(0x10, LOCAL).await?;
    rig.on_clear("UPDATE deployment_runtime SET fencing_epoch = 2")
        .await?;
    let answer = rig.respond(&episode, owner(), json!({"option": 1})).await?;
    assert_eq!(answer, unavailable());
    assert_eq!(rig.pane.captures(), 1);
    assert_eq!(rig.pane.steps(), []);
    assert_eq!(rig.episode(&episode.entry_id).await?.state, None);
    Ok(())
}

/// R11 for metadata and seen.
#[tokio::test]
async fn a_lost_lease_stores_and_publishes_no_update() -> Result<()> {
    for loss in [Loss::Superseded, Loss::Revoked] {
        let rig = Rig::new().await?;
        let (_, episode) = rig.seat(0x10, LOCAL).await?;
        rig.lose(loss).await?;
        let entry = &episode.entry_id;
        let seen = json!({"attention_id": episode.attention_id});
        let metadata = json!({"text": "working", "ttl_ms": 60_000});
        for (action, body) in [("seen", seen), ("metadata", metadata)] {
            let answer = rig.post(entry, action, owner(), &body).await?;
            assert_eq!(answer, unavailable(), "{action} {loss:?}");
        }
        assert_eq!(rig.episode(entry).await?, episode);
        assert!(rig.store.get_metadata(entry).await.is_none());
        assert_eq!(*rig.events.lock().unwrap(), Vec::<Value>::new());
    }
    Ok(())
}

/// R15 for the host: without the terminal lease no owner can be proven.
#[tokio::test]
async fn an_answer_without_a_terminal_lease_is_unavailable() -> Result<()> {
    let rig = Rig::new().await?;
    let (_, control) = rig.seat(0x10, LOCAL).await?;
    let (_, episode) = rig.seat(0x20, LOCAL).await?;
    let answer = rig.respond(&control, owner(), json!({"option": 1})).await?;
    assert_eq!(answer, accepted(&control));
    rig.pane.typed.lock().unwrap().clear();
    rig.lease.retire();
    rig.refused(&episode, owner(), unavailable(), false).await
}

/// S4: every ASCII control byte except a newline is refused before the host is asked.
#[tokio::test]
async fn control_characters_never_reach_a_terminal() -> Result<()> {
    let rig = Rig::new().await?;
    for machine in [LOCAL, NODE] {
        let n = if machine == LOCAL { 0x10 } else { 0x20 };
        let (_, episode) = rig.seat(n, machine).await?;
        for byte in (0u8..32).chain([127]).filter(|byte| *byte != b'\n') {
            let text = format!("a{}b", char::from(byte));
            let (status, _) = rig
                .respond(&episode, owner(), json!({"text": text}))
                .await?;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "byte {byte}");
        }
        assert_eq!(rig.episode(&episode.entry_id).await?, episode);
    }
    rig.node_is_quiet().await;
    assert_eq!((rig.pane.captures(), rig.pane.steps().len()), (0, 0));
    Ok(())
}

/// A log sink the test reads back.
#[derive(Clone, Default)]
struct Logged(Arc<StdMutex<Vec<u8>>>);

impl std::io::Write for Logged {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// R16: the success, refusal and uncertain paths. This runtime's tasks all run on this thread.
#[tokio::test]
async fn no_log_or_error_quotes_the_pane_or_the_answer() -> Result<()> {
    let rig = Rig::new().await?;
    let logged = Logged::default();
    let writer = logged.clone();
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish(),
    );
    tracing::info!(target: "gobby.attention", "the sink records");
    let cases = [
        (PROMPT, Ok(Delivery::Delivered), StatusCode::OK),
        (CHANGED, Ok(Delivery::Delivered), StatusCode::CONFLICT),
        (
            PROMPT,
            Err(WriteFailure {
                stage: Stage::None,
                code: "refused".into(),
                detail: ANSWER.into(),
            }),
            StatusCode::BAD_GATEWAY,
        ),
        (
            PROMPT,
            Ok(Delivery::Uncertain {
                detail: PROMPT.into(),
            }),
            StatusCode::BAD_GATEWAY,
        ),
    ];
    for (n, (screen, delivery, expected)) in (1u128..).zip(cases) {
        let (_, episode) = rig.seat(n * 0x10, LOCAL).await?;
        *rig.pane.screen.lock().unwrap() = screen.into();
        *rig.pane.delivery.lock().unwrap() = delivery;
        let (status, body) = rig
            .respond(&episode, owner(), json!({"text": ANSWER}))
            .await?;
        assert_eq!(status, expected, "case {n}");
        let body = body.to_string();
        assert!(!body.contains("secret"), "case {n} body");
    }
    let logged = String::from_utf8(logged.0.lock().unwrap().clone())?;
    assert!(logged.contains("the sink records"));
    assert!(
        !logged.contains("secret"),
        "the log quotes the pane or the answer"
    );
    Ok(())
}

#[test]
fn a_failed_terminal_read_logs_a_class_without_the_error_text() -> Result<()> {
    use gobby_core::postgres_pool::{PoolError, TransactionError};

    const MARKER: &str = "synthetic-private-error-text";
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("attention.log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(StdMutex::new(std::fs::File::create_new(&path)?))
        .finish();
    let error = TransactionError::from(PoolError::InvalidApplicationName(MARKER.to_owned()));
    tracing::subscriber::with_default(subscriber, || super::unavailable(&error.into()));

    let log = std::fs::read_to_string(&path)?;
    assert!(log.contains("attention terminal read failed"), "{log}");
    assert!(log.contains("error_class=\"pool\""), "{log}");
    assert!(!log.contains(MARKER), "{log}");
    Ok(())
}

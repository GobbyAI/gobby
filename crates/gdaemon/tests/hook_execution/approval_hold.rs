//! A hook that waits for a person: what its wait may hold up, and what may end it.
//!
//! Python: src/gobby/servers/routes/mcp/hooks.py:607-646. Every row posts to the HTTP door, which
//! owns the adapter deadline, the envelope claim and the per-session admission. Production binds
//! no Interactions yet, so a double stands in for the person.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::body::Body;
use axum::http::Request;
use gobby_core::family::ConfigEpoch;
use gobby_core::hook_ledger::{ENVELOPE_PROCESSING_LEASE_TTL_SECONDS, Ledger};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::FrontDoor;
use gobby_daemon::front_door::hook_execution::lanes::{HoldAdmission, Interactions};
use gobby_daemon::front_door::hook_runtime::hold_open::{Hook, Interaction};
use gobby_workflows::definitions::PermissionDecision;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::event::{HookDecision, HookResponse};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use uuid::Uuid;

use super::{
    DENY_REASON, EXTERNAL, HUB, Home, Hub, PEER, PROJECT, Parts, Recorder, Reply, SESSION, allow,
    binding, claude_render_for, delivery, deny, observe, scripted_door, session_post,
};

/// How long an expected step may take. It stays well under the default adapter timeout (26 s).
const STEP: Duration = Duration::from_secs(5);
/// The injected adapter timeout of the row that outlasts it.
const ADAPTER_TIMEOUT: Duration = Duration::from_secs(2);

/// The time within which a held claim is renewed once, a third of its lease.
const RENEWAL: Duration = Duration::from_secs(5);

/// What the door asked the person's side for.
#[derive(Debug, PartialEq, Eq)]
enum Asked {
    /// A web-chat approval.
    Approval,
    /// A terminal question, by the hook that carried it.
    Question(Hook),
}

/// Interactions whose waits all end with the one `answer`; `Null` is no answer. A PostToolUse
/// ends the wait with no answer, as a question settled elsewhere does.
struct Person {
    asked: mpsc::UnboundedSender<Asked>,
    answer: watch::Sender<Option<Value>>,
    /// Whether the PostToolUse of a terminal question fails to end its wait.
    settling_fails: bool,
}

impl Person {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<Asked>) {
        Self::settling(false)
    }

    fn settling(settling_fails: bool) -> (Arc<Self>, mpsc::UnboundedReceiver<Asked>) {
        let (asked, seen) = mpsc::unbounded_channel();
        let answer = watch::Sender::new(None);
        let person = Self {
            asked,
            answer,
            settling_fails,
        };
        (Arc::new(person), seen)
    }

    fn answers(&self, answer: Value) {
        self.answer.send_replace(Some(answer));
    }

    async fn wait(&self) -> Result<Value> {
        let mut answer = self.answer.subscribe();
        let answered = answer.wait_for(Option::is_some).await?.clone();
        Ok(answered.unwrap_or_default())
    }
}

impl Interactions for Person {
    fn pending_count(&self, _: Uuid) -> BoxFut<'_, Result<usize>> {
        Box::pin(async { Ok(0) })
    }

    fn resolve<'a>(
        &'a self,
        _: Uuid,
        _: &'a str,
        _: Interaction<'a>,
        _: Option<&'a gobby_ingress::adapter_execution::InteractionAuthority>,
        _: tokio::time::Instant,
        _: std::time::Duration,
    ) -> BoxFut<'a, Result<Value>> {
        Box::pin(async {
            self.asked.send(Asked::Approval)?;
            self.wait().await
        })
    }

    fn terminal_question<'a>(
        &'a self,
        _: Uuid,
        hook: Hook,
        _: &'a str,
        _: &'a Map<String, Value>,
        _: HoldAdmission<'a>,
    ) -> BoxFut<'a, Result<Option<Value>>> {
        Box::pin(async move {
            self.asked.send(Asked::Question(hook))?;
            if hook == Hook::AfterTool {
                ensure!(!self.settling_fails, "the synthetic settlement fails");
                self.answers(Value::Null);
                return Ok(None);
            }
            let answer = self.wait().await?;
            Ok((!answer.is_null()).then_some(answer))
        })
    }
}

/// One hub and door home, with the fixture session as `session_type`.
struct World {
    hub: Hub,
    home: Home,
    peer: SocketAddr,
}

impl World {
    fn new(session_type: &str) -> Result<Self> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
        connect_readwrite_without_grant(hub.database.url())?.execute(
            "UPDATE sessions SET session_type = $2 WHERE id = $1::text::uuid",
            &[&SESSION, &session_type],
        )?;
        Ok(Self {
            hub,
            home: Home::new(Some(HUB)),
            peer: PEER.parse()?,
        })
    }

    /// A door whose rule pass answers `reply` and whose waits `person` ends. The pass releases
    /// its admission when it ends, as the native driver does. The binding reads the same config
    /// `values` as the door.
    fn door(&self, person: &Arc<Person>, reply: Reply, values: Value) -> FrontDoor {
        let parts = Parts {
            config: ConfigEpoch {
                revision: 1,
                active_values: Arc::new(values.as_object().cloned().unwrap_or_default()),
            },
            interactions: Some(Arc::clone(person) as Arc<dyn Interactions>),
            ..Parts::with(&Recorder::releasing(reply))
        };
        scripted_door(&self.home.path, Arc::new(binding(&self.hub, parts)), values)
    }

    /// One hook of the fixture session.
    fn post(&self, envelope: &str, hook_type: &str, event: &str, tool: &str) -> Request<Body> {
        let input = json!({
            "session_id": EXTERNAL,
            "cwd": self.hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": event,
            "tool_name": tool,
            "tool_use_id": "toolu-synthetic-1",
            "tool_input": {},
        });
        session_post(envelope, &delivery("claude", hook_type, input), SESSION)
    }

    /// The PermissionRequest of a terminal question.
    fn question(&self, envelope: &str) -> Request<Body> {
        self.post(
            envelope,
            "permission-request",
            "PermissionRequest",
            "AskUserQuestion",
        )
    }

    async fn send(&self, door: &FrontDoor, request: Request<Body>) -> Value {
        observe(door.handle(request, self.peer, false).await).await
    }
}

type Answering<'a> = Pin<Box<dyn Future<Output = Value> + 'a>>;

/// Runs `first` until the door asks for `want`; an answer before that fails the row.
async fn until_asked(
    first: &mut Answering<'_>,
    seen: &mut mpsc::UnboundedReceiver<Asked>,
    want: Asked,
) -> Result<()> {
    tokio::select! {
        biased;
        asked = seen.recv() => assert_eq!(asked, Some(want)),
        answer = first => bail!("the hook answered without waiting: {answer}"),
        () = tokio::time::sleep(STEP) => bail!("the hook never asked"),
    }
    Ok(())
}

/// What `beside` answers while `first` still waits; an answer from `first` fails the row.
async fn beside<T>(first: &mut Answering<'_>, beside: impl Future<Output = T>) -> Result<T> {
    tokio::select! {
        biased;
        answer = first => bail!("the waiting hook answered early: {answer}"),
        answered = timeout(STEP, beside) => {
            answered.context("a step beside the waiting hook never ended")
        }
    }
}

/// Waits until the claim of `envelope` is renewed twice on the paused clock: one renewal may have
/// been under way when the wait began.
async fn renews(ledger: &Ledger, envelope: &str) -> Result<()> {
    let renewed_at = || async {
        let marker = ledger.marker(envelope).await?.context("no marker")?;
        anyhow::Ok(marker["renewed_at"].clone())
    };
    let mut last = renewed_at().await?;
    for _ in 0..2 {
        tokio::time::advance(RENEWAL).await;
        let begun = Instant::now();
        loop {
            let now = renewed_at().await?;
            if now != last {
                last = now;
                break;
            }
            ensure!(begun.elapsed() < STEP, "the waiting claim was not renewed");
        }
    }
    Ok(())
}

fn block_on<T>(row: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(row)
}

/// The door's 200 with Claude's rendering of `response` and `answer` merged over it.
fn rendered(hook_type: &str, response: HookResponse, answer: Value) -> Value {
    let mut body = claude_render_for(hook_type, response);
    if let Value::Object(answer) = answer {
        body.extend(answer);
    }
    json!({"status": 200, "body": body})
}

fn proceeds(hook_type: &str) -> Value {
    rendered(hook_type, HookResponse::default(), json!({}))
}

/// A person's answer to a terminal question, in Claude's own grammar.
fn chosen() -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PermissionRequest",
            "decision": {"behavior": "allow", "updatedInput": {"answers": {"Pick": "One"}}},
        },
    })
}

/// FAIL at RED: the door holds nothing. While a web-chat PreToolUse waits for its approval,
/// another hook of the same session runs and is answered. Then the approval is the first
/// hook's answer.
#[test]
fn a_web_chat_approval_holds_up_no_other_hook_of_its_session() -> Result<()> {
    let world = World::new("web_chat")?;
    let (person, mut seen) = Person::new();
    let door = world.door(&person, allow, json!({}));

    block_on(async {
        let held = world.post("n-1767225600000-held", "pre-tool-use", "PreToolUse", "Edit");
        let mut held: Answering<'_> = Box::pin(world.send(&door, held));
        until_asked(&mut held, &mut seen, Asked::Approval).await?;

        let next = world.post(
            "n-1767225600000-next",
            "post-tool-use",
            "PostToolUse",
            "Read",
        );
        let next = beside(&mut held, world.send(&door, next)).await?;
        assert_eq!(next, proceeds("post-tool-use"));

        person.answers(json!({"decision": "approve"}));
        let approved = HookResponse {
            decision: HookDecision::Allow,
            permission_decision: Some(PermissionDecision::Allow),
            ..HookResponse::default()
        };
        assert_eq!(
            timeout(STEP, held).await?,
            rendered("pre-tool-use", approved, json!({}))
        );
        assert!(seen.try_recv().is_err(), "one approval is asked once");
        Ok(())
    })
}

/// FAIL at RED: the door holds nothing. The PostToolUse of a question answered in the terminal
/// runs while that question's PermissionRequest waits, and ends the wait. The late end changes
/// neither answer. Native asks no Telegram question until COMMS-2, so only the double waits here.
#[test]
fn a_post_tool_use_ends_its_sessions_waiting_question() -> Result<()> {
    let world = World::new("terminal")?;
    let (person, mut seen) = Person::new();
    let door = world.door(&person, allow, json!({}));

    block_on(async {
        let mut held: Answering<'_> =
            Box::pin(world.send(&door, world.question("n-1767225600000-held")));
        until_asked(&mut held, &mut seen, Asked::Question(Hook::Permission)).await?;

        let after = world.post(
            "n-1767225600000-after",
            "post-tool-use",
            "PostToolUse",
            "AskUserQuestion",
        );
        let (held, after) = timeout(STEP, async { tokio::join!(held, world.send(&door, after)) })
            .await
            .context("the PostToolUse never ended the wait")?;

        assert_eq!(after, proceeds("post-tool-use"));
        assert_eq!(held, proceeds("permission-request"));
        assert_eq!(seen.try_recv().ok(), Some(Asked::Question(Hook::AfterTool)));
        assert!(seen.try_recv().is_err(), "nothing is asked again");
        Ok(())
    })
}

/// FAIL at RED: the door settles nothing. A PostToolUse that cannot end its question's wait
/// still returns its own answer and never a retry: the tool has already run (hooks.py:609-616).
#[test]
fn a_post_tool_use_whose_settlement_fails_still_answers() -> Result<()> {
    let world = World::new("terminal")?;
    let (person, mut seen) = Person::settling(true);
    let door = world.door(&person, allow, json!({}));
    let after = world.post(
        "n-1767225600000-after",
        "post-tool-use",
        "PostToolUse",
        "AskUserQuestion",
    );

    let answer = block_on(async { Ok(timeout(STEP, world.send(&door, after)).await?) })?;

    assert_eq!(seen.try_recv().ok(), Some(Asked::Question(Hook::AfterTool)));
    assert_eq!(answer, proceeds("post-tool-use"));
    Ok(())
}

/// FAIL at RED: the door holds nothing. A person may take longer than the adapter timeout: the
/// hook still answers what they chose, and never a retry.
#[test]
fn a_wait_past_the_adapter_timeout_still_returns_its_answer() -> Result<()> {
    let world = World::new("terminal")?;
    let (person, mut seen) = Person::new();
    // The default reserve is as long as this timeout and would refuse the tool at once.
    let values = json!({
        "hooks.adapter_timeout": ADAPTER_TIMEOUT.as_secs_f64(),
        "hooks.blocking_call_reserve": 0.5,
    });
    let door = world.door(&person, allow, values);

    block_on(async {
        let mut held: Answering<'_> =
            Box::pin(world.send(&door, world.question("n-1767225600000-held")));
        until_asked(&mut held, &mut seen, Asked::Question(Hook::Permission)).await?;

        // The deadline was set before the question was asked, so it has passed after this.
        beside(&mut held, tokio::time::sleep(ADAPTER_TIMEOUT)).await?;
        person.answers(chosen());

        assert_eq!(
            timeout(STEP, held).await?,
            rendered("permission-request", HookResponse::default(), chosen())
        );
        Ok(())
    })
}

/// PASS at RED, where nothing is ever held: a guard for GREEN. A PermissionRequest that a rule
/// denies, or whose rule pass fails closed, asks nobody and answers its denial unchanged.
#[test]
fn a_denied_permission_request_asks_nobody() -> Result<()> {
    let failed: Reply = || Err(DriverError::SeamUnavailable);
    for (name, reply, decision, reason) in [
        ("rule", deny as Reply, HookDecision::Deny, DENY_REASON),
        (
            "failed-pass",
            failed,
            HookDecision::Block,
            "Workflow evaluation failed; blocking tool call for safety: SeamUnavailable",
        ),
    ] {
        let world = World::new("terminal")?;
        let (person, mut seen) = Person::new();
        let door = world.door(&person, reply, json!({}));
        let request = world.question(&format!("n-1767225600000-{name}"));

        let answer = block_on(async {
            timeout(STEP, world.send(&door, request))
                .await
                .map_err(|_| anyhow!("{name}: the denied hook waited"))
        })?;

        let denial = HookResponse {
            decision,
            reason: Some(reason.to_owned()),
            ..HookResponse::default()
        };
        assert_eq!(
            answer,
            rendered("permission-request", denial, json!({})),
            "{name}"
        );
        assert!(seen.try_recv().is_err(), "{name}: a denial asks nobody");
    }
    Ok(())
}

/// FAIL at RED: the door holds nothing. The waiting delivery keeps renewing its envelope's claim,
/// and owns it past its lease too, so a redelivery runs nothing. It is processed only once the
/// person answers, and a redelivery then returns that answer.
#[test]
fn an_envelope_stays_claimed_until_its_question_is_answered() -> Result<()> {
    const ENVELOPE: &str = "n-1767225600000-held";
    let world = World::new("terminal")?;
    let (person, mut seen) = Person::new();
    let door = world.door(&person, allow, json!({}));
    let ledger = Ledger::new(world.home.path.join("hooks/inbox"));
    let marker = || async {
        let marker = ledger.marker(ENVELOPE).await?.context("no marker")?;
        anyhow::Ok((marker["status"].clone(), marker["owner_token"].clone()))
    };

    block_on(async {
        let mut held: Answering<'_> = Box::pin(world.send(&door, world.question(ENVELOPE)));
        until_asked(&mut held, &mut seen, Asked::Question(Hook::Permission)).await?;
        let claimed = marker().await?;
        assert_eq!(claimed.0, "processing");

        // The reclaim check a redelivery makes, with its clock a second past the lease.
        let expired = time::OffsetDateTime::now_utc()
            + Duration::from_secs_f64(ENVELOPE_PROCESSING_LEASE_TTL_SECONDS + 1.0);
        assert!(!ledger.clear_stale(ENVELOPE, Some(expired)).await?);
        let again = beside(&mut held, world.send(&door, world.question(ENVELOPE))).await?;
        assert_eq!(again["status"], 409, "{again}");
        assert_eq!(marker().await?, claimed, "the same delivery owns the claim");

        // A live process keeps its claim past the lease, so only the marker shows the renewal.
        tokio::time::pause();
        tokio::select! {
            biased;
            answer = &mut held => bail!("the waiting hook answered early: {answer}"),
            renewed = renews(&ledger, ENVELOPE) => renewed?,
        }
        tokio::time::resume();

        person.answers(chosen());
        let answer = timeout(STEP, held).await?;
        assert_eq!(
            answer,
            rendered("permission-request", HookResponse::default(), chosen())
        );
        assert_eq!(marker().await?.0, "processed");
        assert_eq!(world.send(&door, world.question(ENVELOPE)).await, answer);
        assert!(seen.try_recv().is_err(), "a redelivery asks nobody");
        Ok(())
    })
}

#[derive(Clone, Copy)]
enum LeaseCapture {
    Absent,
    Unarmed,
    WrongPool,
    Current,
    Replaced,
    WorkerMissing,
}

enum HoldRequest {
    Approval,
    Lookalike,
    NonHold,
    AdapterDeny,
}

struct PendingFrame(mpsc::UnboundedSender<Value>);

struct PausedAdapter {
    inner: gobby_daemon::front_door::hook_execution::HookExecution,
    arrived: tokio::sync::Notify,
    proceed: tokio::sync::Notify,
}

impl gobby_ingress::adapter_execution::AdapterExecution for PausedAdapter {
    fn execute(
        &self,
        delivery: gobby_ingress::adapter_execution::AdmittedDelivery,
    ) -> BoxFut<
        '_,
        std::result::Result<
            gobby_ingress::adapter_execution::AdapterOutcome,
            gobby_ingress::adapter_execution::AdapterExecutionError,
        >,
    > {
        Box::pin(async move {
            self.arrived.notify_one();
            self.proceed.notified().await;
            self.inner.execute(delivery).await
        })
    }
}

impl gobby_daemon::hold_open_interactions::ConnectionFrames for PendingFrame {
    fn publish_where(
        &self,
        frame: String,
        _: &dyn Fn(gobby_core::family::websocket::WsConnectionId) -> bool,
    ) -> std::result::Result<(), gobby_core::family::PublishRefused> {
        self.0
            .send(serde_json::from_str(&frame).expect("pending frame JSON"))
            .expect("pending frame receiver remains live");
        Ok(())
    }
}

impl gobby_daemon::hold_open_interactions::ConversationLookup for PendingFrame {
    fn conversation(&self, _: gobby_core::family::websocket::WsConnectionId) -> Option<String> {
        None
    }

    fn permits(&self, _: gobby_core::family::websocket::WsConnectionId, _: uuid::Uuid) -> bool {
        true
    }
}

fn native_hold_with_lease(capture: LeaseCapture, hook: HoldRequest) -> Result<()> {
    use crate::hooks_ingress::{DoorParts, context, door_over_form, unkeyed_resolver};
    use gobby_agents::turn::DatabaseTurnReducer;
    use gobby_core::family::{Extensions, StartForm};
    use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
    use gobby_core::write_fence::WriteFence;
    use gobby_daemon::hold_open_interactions::{
        NativeInteractions, PendingInteractionStore, PendingToolFrames,
    };
    use gobby_ingress::adapter_execution::AdapterExecutionPort;

    const DEPLOYMENT: &str = "approvalcapture01";
    let world = World::new("web_chat")?;
    let mut admin = connect_readwrite_without_grant(world.hub.database.url())?;
    admin.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) \
         VALUES ($1, 1, 'fixture-signing-placeholder')",
        &[&DEPLOYMENT],
    )?;
    let session = Uuid::parse_str(SESSION)?;
    admin.execute(
        "UPDATE sessions SET status = 'active' WHERE id = $1",
        &[&session],
    )?;
    drop(admin);
    let make_pool = || {
        Pool::build(
            world.hub.database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-test-native-approval".to_owned(),
                acquire_timeout: STEP,
            },
        )
    };
    let fence = WriteFence::new(DEPLOYMENT, 1);
    let pool = Arc::clone(&world.hub.pool);
    if matches!(
        capture,
        LeaseCapture::WrongPool
            | LeaseCapture::Current
            | LeaseCapture::Replaced
            | LeaseCapture::WorkerMissing
    ) {
        pool.rebind_fence(fence.clone());
    }
    let serve_pool = match capture {
        LeaseCapture::Absent => None,
        LeaseCapture::WrongPool => Some(Arc::new(make_pool()?.with_fence(fence.clone()))),
        LeaseCapture::Unarmed
        | LeaseCapture::Current
        | LeaseCapture::Replaced
        | LeaseCapture::WorkerMissing => Some(Arc::clone(&pool)),
    };
    let turns = Arc::new(DatabaseTurnReducer::new(
        make_pool()?.with_fence(fence),
        Arc::new(|_| {}),
    ));
    let store = PendingInteractionStore::new(Arc::clone(&pool), turns);
    let (frames, mut seen) = mpsc::unbounded_channel();
    let frames = Arc::new(PendingFrame(frames));
    let interactions = Arc::new(NativeInteractions::new(
        Arc::clone(&store),
        PendingToolFrames::new(frames.clone(), Some(frames)),
    ));
    let adapter_reply: Reply = if matches!(hook, HoldRequest::AdapterDeny) {
        deny
    } else {
        allow
    };
    let parts = Parts {
        interactions: Some(interactions),
        ..Parts::with(&Recorder::releasing(adapter_reply))
    };
    let mut extensions = Extensions::new();
    let execution = binding(&world.hub, parts);
    let paused = if matches!(capture, LeaseCapture::Replaced) {
        let paused = Arc::new(PausedAdapter {
            inner: execution,
            arrived: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        extensions.insert(AdapterExecutionPort(paused.clone()));
        Some(paused)
    } else {
        extensions.insert(AdapterExecutionPort(Arc::new(execution)));
        None
    };
    let context = context(
        &world.home.path,
        DoorParts {
            extensions,
            serve_pool,
            ..DoorParts::default()
        },
    );
    let form = if matches!(capture, LeaseCapture::WorkerMissing) {
        StartForm::Worker
    } else {
        StartForm::NoWorker
    };
    let door = door_over_form(
        &world.home.path,
        unkeyed_resolver(),
        Arc::new(context),
        form,
    );
    let envelope = "n-1767225600000-native-lease";
    let request = match hook {
        HoldRequest::Lookalike => {
            let mut request = session_post(
                envelope,
                &delivery(
                    "claude",
                    "pre-tool-use",
                    json!({
                        "session_id": EXTERNAL,
                        "cwd": world.hub.project_dir,
                        "machine_id": HUB,
                        "hook_event_name": "PreToolUse",
                        "tool_name": "Edit",
                        "tool_input": {},
                        "worker_generation": 1,
                    }),
                ),
                SESSION,
            );
            request
                .headers_mut()
                .insert("x-gobby-worker-generation", "1".parse()?);
            request
        }
        HoldRequest::NonHold => world.post(envelope, "post-tool-use", "PostToolUse", "Read"),
        HoldRequest::Approval | HoldRequest::AdapterDeny => {
            world.post(envelope, "pre-tool-use", "PreToolUse", "Edit")
        }
    };
    block_on(async {
        let rows_and_waits = || {
            pool.read_snapshot(async |tx| -> Result<_, TransactionError> {
            let rows = tx.query("SELECT id FROM pending_interactions WHERE session_id = $1", &[&session]).await?;
            let row = tx.query_one(
                "SELECT COALESCE((SELECT (payload->'turn_lifecycle'->'outstanding_wait_tokens')::text \
                 FROM attention_states WHERE entry_id = $1), '[]')",
                &[&format!("session:{session}")],
            ).await?;
            let ids: Vec<Uuid> = rows.iter().map(|row| row.get(0)).collect();
            let waits: String = row.get(0);
            Ok((ids, waits))
        })
        };
        let mut reply = Box::pin(world.send(&door, request));
        if let Some(paused) = paused {
            tokio::select! {
                reply = &mut reply => bail!("hook returned before the admission barrier: {reply}"),
                arrived = timeout(STEP, paused.arrived.notified()) => arrived?,
            }
            let connection: tokio_postgres::Config = world.hub.database.url().parse()?;
            let (admin, task) = connection.connect(tokio_postgres::NoTls).await?;
            tokio::spawn(async move {
                let _ = task.await;
            });
            let changed = admin
                .execute(
                    "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                    &[&DEPLOYMENT],
                )
                .await?;
            assert_eq!(changed, 1);
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
            paused.proceed.notify_one();
        }
        if matches!(capture, LeaseCapture::Current) {
            let frame = tokio::select! {
                reply = &mut reply => bail!("current lease must hold the approval, got {reply}"),
                frame = timeout(STEP, seen.recv()) => frame?.context("one pending frame")?,
            };
            let (rows, waits) = rows_and_waits().await?;
            assert_eq!(rows.len(), 1);
            let id = rows[0];
            assert_eq!(frame["status"], "pending_approval");
            assert_eq!(frame["tool_call_id"], id.to_string());
            let waits: Value = serde_json::from_str(&waits)?;
            assert_eq!(waits.as_array().context("wait array")?.len(), 1);
            assert_eq!(waits[0]["token"], id.to_string());
            assert!(store.resolve(id, "approve", None).await?);
            let result = timeout(STEP, reply).await?;
            assert_eq!(
                result,
                rendered(
                    "pre-tool-use",
                    HookResponse {
                        decision: HookDecision::Allow,
                        permission_decision: Some(PermissionDecision::Allow),
                        ..HookResponse::default()
                    },
                    json!({})
                )
            );
        } else {
            let result = tokio::select! {
                reply = timeout(STEP, &mut reply) => reply?,
                frame = seen.recv() => panic!("refused authority published a pending frame: {frame:?}"),
            };
            match hook {
                HoldRequest::NonHold => assert_eq!(result, proceeds("post-tool-use")),
                HoldRequest::AdapterDeny => assert_eq!(
                    result,
                    rendered(
                        "pre-tool-use",
                        HookResponse {
                            decision: HookDecision::Deny,
                            reason: Some(DENY_REASON.to_owned()),
                            ..HookResponse::default()
                        },
                        json!({})
                    )
                ),
                HoldRequest::Approval if matches!(capture, LeaseCapture::Replaced) => {
                    assert_eq!(result["status"], 503);
                    assert_eq!(
                        result["body"],
                        json!({"status": "retry", "retry_kind": "authority_ended"})
                    );
                }
                HoldRequest::Approval | HoldRequest::Lookalike => {
                    assert_eq!(result["status"], 200);
                    assert_eq!(
                        result["body"]["hookSpecificOutput"],
                        json!({
                            "hookEventName": "PreToolUse",
                            "permissionDecision": "deny",
                            "permissionDecisionReason": "Hold-open approval authority is unavailable.",
                        })
                    );
                }
            }
            let (rows, waits) = rows_and_waits().await?;
            assert!(rows.is_empty());
            assert_eq!(waits, "[]");
        }
        assert!(seen.try_recv().is_err());
        Ok(())
    })
}

#[test]
fn real_hold_denies_an_absent_lease_capture() -> Result<()> {
    native_hold_with_lease(LeaseCapture::Absent, HoldRequest::Approval)
}

#[test]
fn real_hold_denies_an_unarmed_lease_capture() -> Result<()> {
    native_hold_with_lease(LeaseCapture::Unarmed, HoldRequest::Approval)
}

#[test]
fn real_hold_denies_a_lease_capture_from_another_pool() -> Result<()> {
    native_hold_with_lease(LeaseCapture::WrongPool, HoldRequest::Approval)
}

#[test]
fn real_hold_with_a_current_native_capture_creates_one_row_frame_and_wait() -> Result<()> {
    native_hold_with_lease(LeaseCapture::Current, HoldRequest::Approval)
}

#[test]
fn real_hold_retries_a_lease_replaced_after_ingress() -> Result<()> {
    native_hold_with_lease(LeaseCapture::Replaced, HoldRequest::Approval)
}

#[test]
fn real_hold_denies_missing_worker_authority_even_with_an_armed_lease() -> Result<()> {
    native_hold_with_lease(LeaseCapture::WorkerMissing, HoldRequest::Approval)
}

#[test]
fn real_hold_ignores_a_caller_supplied_authority_lookalike() -> Result<()> {
    native_hold_with_lease(LeaseCapture::WorkerMissing, HoldRequest::Lookalike)
}

#[test]
fn non_hold_runs_without_hold_authority() -> Result<()> {
    native_hold_with_lease(LeaseCapture::Absent, HoldRequest::NonHold)
}

#[test]
fn an_adapter_denial_survives_missing_hold_authority() -> Result<()> {
    native_hold_with_lease(LeaseCapture::Absent, HoldRequest::AdapterDeny)
}

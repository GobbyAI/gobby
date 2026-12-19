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
use gobby_core::hook_ledger::{ENVELOPE_PROCESSING_LEASE_TTL_SECONDS, Ledger};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::FrontDoor;
use gobby_daemon::front_door::hook_execution::lanes::Interactions;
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

    fn resolve<'a>(&'a self, _: Uuid, _: &'a str, _: Interaction<'a>) -> BoxFut<'a, Result<Value>> {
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
    /// its admission when it ends, as the native driver does.
    fn door(&self, person: &Arc<Person>, reply: Reply, values: Value) -> FrontDoor {
        let parts = Parts {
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
    let values = json!({"hooks.adapter_timeout": ADAPTER_TIMEOUT.as_secs_f64()});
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

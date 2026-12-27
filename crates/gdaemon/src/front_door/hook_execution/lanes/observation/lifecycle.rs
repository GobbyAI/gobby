//! The native web-chat lifecycle port: each web-chat lifecycle moment the chat runtime owns runs
//! as one hook through the door's own bound pass, under the runtime's trusted session identity
//! (Python's `_fire_lifecycle`, servers/websocket/chat/_lifecycle.py:119-494).
//!
//! A BeforeAgent pass that allows hands its staged effects back to the port, which issues them
//! as one prompt delivery and settles them once the prompt ships (`acknowledge_prompt`,
//! _lifecycle.py:440-476). Settlement is bound to what this port issued: the session, the
//! delivery, the staged payload and its message set, and the hub that issued it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_chat::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptAcknowledgement, PromptDelivery,
};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::session_variables::SessionVariableMutation;
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdmittedDelivery, LifecycleIdentity, LifecycleRun,
};
use gobby_ingress::envelope::Envelope;
use gobby_ingress::receipt_settlement::acknowledge_locked;
use gobby_workflows::engine::driver::AdmissionRelease;
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::HookEventType;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use uuid::Uuid;

/// Python blocks a tool whose lifecycle failed (_lifecycle.py:483-490), as the worker port does.
const BLOCKED: &str = "Web-chat lifecycle evaluation failed. The tool did not run.";
/// How long an issued delivery stays owed, and a settled one answers its replay: the hook
/// receipt idempotency window (`HOOK_RECEIPT_RETENTION`, 24 hours).
const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
/// The most deliveries one port keeps. Past it the oldest that are not settling are dropped.
const CAPACITY: usize = 1024;

/// A delivery's identity: the session it was issued for, and its id.
type Key = (Uuid, Uuid);

/// How one settlement transaction ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Committed,
    /// The settlement checks refused it, and nothing was written.
    Refused,
    /// A known rollback: the delivery stays owed and a retry may settle it.
    RolledBack,
    /// The COMMIT outcome was not observed. Its effects are never applied again.
    Indeterminate,
}

enum State {
    Pending,
    /// One settlement runs; every retry awaits its outcome.
    Settling(watch::Receiver<Option<Outcome>>),
    Settled,
    Indeterminate,
}

/// One issued delivery.
struct Issued {
    staged: Map<String, Value>,
    messages: Vec<String>,
    /// The staged effects as the settlement commits them.
    payload: String,
    state: State,
    since: Instant,
}

type Registry = Arc<Mutex<HashMap<Key, Issued>>>;

/// A lifecycle delivery holds no session admission of its own.
struct Unheld;

impl AdmissionRelease for Unheld {
    fn release(&mut self) {}
}

/// The door's lifecycle port for the web-chat runtime.
pub struct DoorLifecycle {
    execution: Arc<dyn AdapterExecution>,
    pool: Arc<Pool>,
    hub: Uuid,
    issued: Registry,
}

impl DoorLifecycle {
    /// A port over the door's bound `execution`, settling prompt deliveries in `pool` for the
    /// `hub` machine.
    pub fn new(execution: Arc<dyn AdapterExecution>, pool: Arc<Pool>, hub: Uuid) -> Self {
        Self {
            execution,
            pool,
            hub,
            issued: Arc::default(),
        }
    }

    /// The settlement boundary: settles one receipt, which this port must have issued for that
    /// session with exactly this payload and message set, once by its (session, delivery)
    /// identity. The settlement runs as its own task, so `deadline` bounds only this wait and
    /// never the commit; a retry while it runs awaits the same outcome.
    pub fn settle<'a>(
        &'a self,
        acknowledgement: &'a PromptAcknowledgement,
        deadline: Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async move {
            let Some(mut completion) = self.begin(acknowledgement)? else {
                return Ok(());
            };
            let waited = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), async {
                completion.wait_for(Option::is_some).await.map(|done| *done)
            })
            .await;
            match waited {
                Err(_) => Err(LifecycleError::Deadline),
                Ok(Ok(Some(Outcome::Committed))) => Ok(()),
                Ok(_) => Err(LifecycleError::Unavailable),
            }
        })
    }

    /// Checks `acknowledgement` against what was issued before any row is read, then answers
    /// `None` for a settled delivery, or the completion of the one settlement that runs.
    fn begin(
        &self,
        acknowledgement: &PromptAcknowledgement,
    ) -> Result<Option<watch::Receiver<Option<Outcome>>>, LifecycleError> {
        let key = (acknowledgement.session_id, acknowledgement.delivery_id);
        let claimed = {
            let mut issued = self
                .issued
                .lock()
                .map_err(|_| LifecycleError::Unavailable)?;
            claim(&mut issued, acknowledgement, Instant::now())?
        };
        Ok(match claimed {
            Claim::Settled => None,
            Claim::Await(completion) => Some(completion),
            Claim::Start {
                done,
                completion,
                payload,
            } => {
                tokio::spawn(settle_owned(
                    Arc::clone(&self.pool),
                    self.hub,
                    Arc::clone(&self.issued),
                    key,
                    payload,
                    done,
                ));
                Some(completion)
            }
        })
    }

    /// Issues `effects` as `session`'s prompt delivery. With no room under [`CAPACITY`] nothing
    /// is issued: the prompt ships without the payload, and its messages stay undelivered for a
    /// later turn.
    fn issue(&self, session: Uuid, effects: &StagedEffects) -> Option<PromptDelivery> {
        let Ok(Value::Object(staged)) = serde_json::to_value(effects) else {
            return None;
        };
        let payload = serde_json::to_string(effects).ok()?;
        let messages = message_ids(effects);
        let delivery = PromptDelivery::new(session, staged.clone(), messages.clone());
        let key = (session, delivery.pending()?.delivery_id);
        let now = Instant::now();
        let mut issued = self.issued.lock().ok()?;
        let recorded = record(
            &mut issued,
            key,
            Issued {
                staged,
                messages,
                payload,
                state: State::Pending,
                since: now,
            },
            now,
        );
        recorded.then_some(delivery)
    }
}

impl LifecyclePort for DoorLifecycle {
    fn evaluate<'a>(
        &'a self,
        session: &'a LifecycleSession,
        event: LifecycleEvent,
        mut data: Map<String, Value>,
        deadline: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async move {
            if !event.is_owned_by_web_chat(session) {
                return without_prompt(LifecycleDecision::NoDecision);
            }
            // A failed, unbound or late tool lifecycle blocks the tool; any other answers nothing.
            let failed = || {
                without_prompt(if event == LifecycleEvent::BeforeTool {
                    LifecycleDecision::Blocked { reason: BLOCKED }
                } else {
                    LifecycleDecision::NoDecision
                })
            };
            if Instant::now() >= deadline {
                return failed();
            }
            // The runtime's identity alone names the session, project and provider.
            for key in ["session_id", "project_id", "source", "provider", "cwd"] {
                data.remove(key);
            }
            if let Some(path) = &session.project_path {
                data.insert("cwd".to_owned(), json!(path));
            }
            let delivery = AdmittedDelivery {
                envelope: Envelope {
                    hook_type: hook_type(event).as_str().to_owned(),
                    source: session.provider.clone(),
                    input_data: Value::Object(data),
                    critical: false,
                    enqueued_at: None,
                    response_capability: json!(1),
                },
                admitted_header: None,
                live_decision_id: None,
                platform_session_id: Some(session.session_id.to_string()),
                verified_agent: None,
                key_machine: None,
                agent_run: false,
                replayed: false,
                interaction_authority: None,
                peer: None,
                scope: EpochScope::Local,
                hub: Some(self.hub),
                deadline,
                admission: Box::new(Unheld),
            };
            let trusted = LifecycleIdentity {
                session: session.session_id,
                chat_mode: session.chat_mode.clone(),
            };
            let run = self.execution.execute_lifecycle(delivery, trusted);
            let Ok(Ok(LifecycleRun {
                outcome,
                staged,
                plan_write,
            })) = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), run).await
            else {
                return failed();
            };
            if outcome.response.is_empty() {
                return without_prompt(LifecycleDecision::NoDecision);
            }
            // Only BeforeAgent owes a payload, as in Python (_lifecycle.py:437-475); no other
            // lifecycle event commits staged effects.
            let prompt_delivery = match staged {
                Some(effects) if event == LifecycleEvent::BeforeAgent => {
                    self.issue(session.session_id, &effects)
                }
                _ => None,
            };
            LifecyclePass {
                decision: LifecycleDecision::Response(outcome.response),
                prompt_delivery,
                plan_write,
            }
        })
    }

    /// Settles the delivery through `settle`, and clears it only once that answers Ok.
    fn acknowledge_prompt<'a>(
        &'a self,
        delivery: &'a mut PromptDelivery,
        deadline: Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async move {
            let Some(acknowledgement) = delivery.pending() else {
                return Ok(());
            };
            self.settle(acknowledgement, deadline).await?;
            delivery.mark_acknowledged();
            Ok(())
        })
    }
}

/// The hook event each lifecycle moment runs as (the `_fire_lifecycle` callers).
fn hook_type(event: LifecycleEvent) -> HookEventType {
    match event {
        LifecycleEvent::SessionStart => HookEventType::SessionStart,
        LifecycleEvent::BeforeAgent => HookEventType::BeforeAgent,
        LifecycleEvent::BeforeTool => HookEventType::BeforeTool,
        LifecycleEvent::AfterTool => HookEventType::AfterTool,
        LifecycleEvent::PlanPermissionRequest | LifecycleEvent::ToolPermissionRequest => {
            HookEventType::PermissionRequest
        }
        LifecycleEvent::PreCompact => HookEventType::PreCompact,
        LifecycleEvent::Stop => HookEventType::Stop,
        LifecycleEvent::SessionEnd => HookEventType::SessionEnd,
        LifecycleEvent::Interrupt => HookEventType::Interrupt,
        LifecycleEvent::PlanResolutionNotification
        | LifecycleEvent::AskUserNotification
        | LifecycleEvent::ToolApprovalNotification => HookEventType::Notification,
    }
}

fn without_prompt(decision: LifecycleDecision) -> LifecyclePass {
    LifecyclePass {
        decision,
        prompt_delivery: None,
        plan_write: None,
    }
}

/// The message ids `effects` owe.
fn message_ids(effects: &StagedEffects) -> Vec<String> {
    effects
        .pending_message_ids
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// What a presented receipt goes on to do.
enum Claim {
    /// It settled inside its window: it answers Ok and writes nothing.
    Settled,
    /// Its one settlement runs: it awaits that outcome.
    Await(watch::Receiver<Option<Outcome>>),
    /// It starts the one settlement of `payload`, which publishes through `done`.
    Start {
        done: watch::Sender<Option<Outcome>>,
        completion: watch::Receiver<Option<Outcome>>,
        payload: String,
    },
}

/// Admits `acknowledgement` only as the receipt this port issued, with its exact payload and
/// message set, inside its window. A settlement already running finishes whatever its age; any
/// other delivery past its window is dropped and refused.
fn claim(
    issued: &mut HashMap<Key, Issued>,
    acknowledgement: &PromptAcknowledgement,
    now: Instant,
) -> Result<Claim, LifecycleError> {
    let key = (acknowledgement.session_id, acknowledgement.delivery_id);
    let Some(delivery) = issued.get(&key) else {
        return Err(LifecycleError::Unavailable);
    };
    if delivery.staged != acknowledgement.staged
        || delivery.messages != acknowledgement.pending_message_ids
    {
        return Err(LifecycleError::Unavailable);
    }
    if !retained(delivery, now) {
        issued.remove(&key);
        return Err(LifecycleError::Unavailable);
    }
    let Some(delivery) = issued.get_mut(&key) else {
        return Err(LifecycleError::Unavailable);
    };
    match &delivery.state {
        State::Settled => Ok(Claim::Settled),
        State::Indeterminate => Err(LifecycleError::Unavailable),
        State::Settling(completion) => Ok(Claim::Await(completion.clone())),
        State::Pending => {
            let (done, completion) = watch::channel(None);
            delivery.state = State::Settling(completion.clone());
            Ok(Claim::Start {
                done,
                completion,
                payload: delivery.payload.clone(),
            })
        }
    }
}

/// Whether `delivery` is still kept at `now`: inside its window, or settling.
fn retained(delivery: &Issued, now: Instant) -> bool {
    matches!(delivery.state, State::Settling(_)) || now.duration_since(delivery.since) < RETENTION
}

/// Records `delivery` as issued at `now` after pruning, and refuses it when the prune leaves no
/// room under [`CAPACITY`], as when every kept delivery is settling.
fn record(issued: &mut HashMap<Key, Issued>, key: Key, delivery: Issued, now: Instant) -> bool {
    prune(issued, now);
    if issued.len() >= CAPACITY {
        return false;
    }
    issued.insert(key, delivery);
    true
}

/// Drops deliveries past their window, then the oldest that are not settling until one more
/// fits. A settling delivery stays until its task publishes.
fn prune(issued: &mut HashMap<Key, Issued>, now: Instant) {
    issued.retain(|_, delivery| retained(delivery, now));
    while issued.len() >= CAPACITY {
        let oldest = issued
            .iter()
            .filter(|(_, delivery)| !matches!(delivery.state, State::Settling(_)))
            .min_by_key(|(_, delivery)| delivery.since)
            .map(|(key, _)| *key);
        let Some(oldest) = oldest else { break };
        issued.remove(&oldest);
    }
}

/// Runs one settlement to its end, publishes its state, then wakes its waiters. It owns
/// everything it touches, so no caller's deadline can drop it between COMMIT and publication.
async fn settle_owned(
    pool: Arc<Pool>,
    hub: Uuid,
    issued: Registry,
    key: Key,
    payload: String,
    done: watch::Sender<Option<Outcome>>,
) {
    let outcome = commit(&pool, hub, key, &payload).await;
    if let Ok(mut issued) = issued.lock() {
        publish(&mut issued, key, outcome, Instant::now());
    }
    let _ = done.send(Some(outcome));
}

/// Records how `key`'s settlement ended at `now`. A settling delivery is never pruned, so it is
/// still here, however long the commit took. Only a commit starts the replay window; any other
/// outcome keeps the issued time, so a failed attempt never extends the delivery's window.
fn publish(issued: &mut HashMap<Key, Issued>, key: Key, outcome: Outcome, now: Instant) {
    if let Some(delivery) = issued.get_mut(&key) {
        delivery.state = match outcome {
            Outcome::Committed => {
                delivery.since = now;
                State::Settled
            }
            Outcome::Indeterminate => State::Indeterminate,
            Outcome::Refused | Outcome::RolledBack => State::Pending,
        };
    }
}

/// Commits one delivery's staged effects, then marks its messages delivered, under its
/// session's variable lock (the fence hook settlement shares) and through hook settlement's
/// own checks. The issuing node holds: only a session that is still this hub's own settles.
async fn commit(pool: &Pool, hub: Uuid, (session, delivery): Key, payload: &str) -> Outcome {
    let lock = SessionVariableMutation {
        session_id: session,
    };
    let settled: anyhow::Result<bool> = pool
        .transaction(Some(&lock), async |tx| {
            let owned = tx
                .query_opt(
                    "SELECT 1 FROM sessions WHERE id = $1 AND machine_id = $2 FOR UPDATE",
                    &[&session, &hub],
                )
                .await?;
            if owned.is_none() {
                return Ok(false);
            }
            acknowledge_locked(tx, session, delivery, payload).await
        })
        .await;
    match settled {
        Ok(true) => Outcome::Committed,
        Ok(false) => Outcome::Refused,
        Err(error)
            if matches!(
                error.downcast_ref::<TransactionError>(),
                Some(TransactionError::IndeterminateCommit(_))
            ) =>
        {
            Outcome::Indeterminate
        }
        Err(_) => Outcome::RolledBack,
    }
}

#[cfg(test)]
mod tests;

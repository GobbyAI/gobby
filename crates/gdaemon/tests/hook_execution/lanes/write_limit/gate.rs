//! A before-tool or permission hook refuses when the database holds up or fails a step before its
//! decision. Every such step ends `hooks.blocking_call_reserve` before the delivery's deadline, so
//! the refusal is the daemon's answer. The session is one nobody spawned: its client lets the tool
//! run on an adapter timeout.

use std::net::SocketAddr;

use gobby_core::admission::AgentClaims;
use gobby_daemon::front_door::FrontDoor;
use gobby_ingress::adapter_execution::AdmittedDelivery;
use gobby_ingress::encodes_denial;
use gobby_ingress::receipt_store::HubReceiptPreparation;
use gobby_workflows::engine::driver::PassProject;
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{HookDecision, HookResponse};

use crate::hooks_ingress::{
    Home, PEER, delivery as http_delivery, live_post, observe, scripted_door,
};

use super::super::super::{
    DENY_REASON, DROID_SESSION, Logs, NODE_PROJECT, Receipts, bound, carrying, claims,
    claude_render, deny, hub_tool_call, no_receipt, prepared, staging, two_pages, uuid,
};
use super::super::compaction::door::installed_pass;
use super::super::hold_open::Scripted;
use super::super::tool::{edit, git};
use super::super::tool_attribution::{
    UNKNOWN_SKILL, git_operation, may_exclude_the_skill, other_task_edits,
};
use super::*;

const RESERVE: Duration = Duration::from_secs(1);
/// What a wait may differ from its limit on a busy machine.
const SLACK: Duration = Duration::from_millis(600);
/// Each hook's type and the event name in its body.
const BEFORE_TOOL: (&str, &str) = ("pre-tool-use", "PreToolUse");
const PERMISSION: (&str, &str) = ("permission-request", "PermissionRequest");
const REFUSED: [(&str, bool); 2] = [("PreToolUse", false), ("PermissionRequest", false)];

const VARIABLES: &str = "LOCK TABLE session_variables IN ACCESS EXCLUSIVE MODE";
const VARIABLE_WRITES: &str = "LOCK TABLE session_variables IN SHARE MODE";
const NO_VARIABLES: &str = "ALTER TABLE session_variables RENAME TO session_variables_gone";
/// Matches the stored variables of a session with an edit reservation.
const RESERVED: &str = "%\"edit:%";

const RECEIPTS: &str = "LOCK TABLE hook_receipt_effects IN ACCESS EXCLUSIVE MODE";
const RECEIPT_WRITES: &str = "LOCK TABLE hook_receipt_effects IN SHARE MODE";
const NO_RECEIPTS: &str = "ALTER TABLE hook_receipt_effects RENAME TO hook_receipt_effects_gone";
const RECEIPTS_BACK: &str = "ALTER TABLE hook_receipt_effects_gone RENAME TO hook_receipt_effects";
/// The response field that names a stored receipt.
const RECEIPT: &str = "_gobby_delivery_receipt";
const MESSAGE: &str = "33333333-3333-4333-8444-555555555555";
const MAIL: &str = "synthetic owed message";
const REWRITTEN: &str = "rewritten.md";

/// Another session of the same project.
const NEIGHBOR: &str = "22222222-2222-4333-8444-555555555555";
const NEIGHBOR_EXTERNAL: &str = "claude-external-2";

fn config() -> ConfigEpoch {
    ConfigEpoch {
        revision: 1,
        active_values: Arc::new(Map::from_iter([
            (
                "hooks.adapter_timeout".to_owned(),
                json!(LIMIT.as_secs_f64()),
            ),
            (
                "hooks.blocking_call_reserve".to_owned(),
                json!(RESERVE.as_secs_f64()),
            ),
        ])),
    }
}

/// The defaults of `hooks.adapter_timeout` and `hooks.blocking_call_reserve`, which
/// `default_config` leaves in force.
const DEFAULT_LIMIT: Duration = Duration::from_secs(26);
const DEFAULT_RESERVE: Duration = Duration::from_secs(2);

fn default_config() -> ConfigEpoch {
    ConfigEpoch {
        revision: 1,
        active_values: Arc::default(),
    }
}

fn parts<D>(driver: &Arc<D>) -> Parts<D> {
    Parts {
        config: config(),
        ..Parts::with(driver)
    }
}

fn unhurried<D>(driver: &Arc<D>) -> Parts<D> {
    Parts {
        config: default_config(),
        ..Parts::with(driver)
    }
}

fn recorded(hub: &Hub, reply: fn() -> Result<DriverOutcome, DriverError>) -> HookExecution {
    binding(hub, parts(&Recorder::new(reply)))
}

/// The door with the production rule pass.
fn installed(hub: &Hub) -> Result<HookExecution> {
    Ok(binding(hub, parts(&installed_pass(hub, config())?)))
}

fn body(claimed: &Claimed, hook: (&str, &str), tool: &str, input: Value, call: &str) -> Value {
    let mut body = claimed.claude(hook.1, tool, input, Some(call));
    if let Some(body) = body.as_object_mut() {
        body.remove("tool_response");
    }
    body
}

/// A delivery whose budget starts now, so build it after the lock is taken.
fn gate(hook: (&'static str, &str), body: Value) -> Delivery {
    delivery(hook.0, body, "n-1766200000200-gate").deadline(Instant::now() + LIMIT)
}

fn read(claimed: &Claimed, hook: (&'static str, &str)) -> Delivery {
    let input = json!({"file_path": "README.md"});
    gate(hook, body(claimed, hook, "Read", input, CALL))
}

/// The door's answer, if it came before the ingress gives up at the delivery's deadline.
async fn answered(door: &HookExecution, delivery: &Delivery) -> Option<Answer> {
    tokio::time::timeout_at(delivery.deadline.into(), door.execute(delivery.admitted()))
        .await
        .ok()
}

/// What the client does with it (crates/ghook/src/dispatch.rs): a denial and an unusable verdict
/// stop the tool, and an adapter timeout lets it run.
fn runs(answer: Option<&Answer>) -> bool {
    match answer {
        Some(Ok(outcome)) => !encodes_denial(&outcome.response),
        Some(Err(AdapterExecutionError::Unavailable { .. })) => false,
        Some(Err(_)) | None => true,
    }
}

async fn lets_run(door: &HookExecution, delivery: &Delivery) -> bool {
    runs(answered(door, delivery).await.as_ref())
}

/// Asserts that a call which nothing holds up may run its tool. It gets the default limit's time:
/// at `LIMIT` a slow machine refuses it for another reason. A refusal is printed.
async fn assert_runs(door: &HookExecution, delivery: Delivery, refused: &str) {
    let answer = answered(door, &delivery.deadline(Instant::now() + DEFAULT_LIMIT)).await;
    assert!(runs(answer.as_ref()), "{refused}: {answer:?}");
}

/// `row` for each of the two hooks, on a hub of its own.
fn both(
    row: impl Fn(&Claimed, (&'static str, &'static str)) -> Result<bool>,
) -> Result<Vec<(&'static str, bool)>> {
    [BEFORE_TOOL, PERMISSION]
        .into_iter()
        .map(|hook| Ok((hook.1, row(&Claimed::new("claude")?, hook)?)))
        .collect()
}

/// Whether the tool runs while `lock` holds up a read of the production path.
fn runs_while_held(lock: &'static str) -> Result<Vec<(&'static str, bool)>> {
    both(|claimed, hook| {
        let door = installed(&claimed.hub)?;
        let held = Held::new(claimed, lock)?;
        let delivery = read(claimed, hook);
        let started = Instant::now();
        let ran = block_on(async { Ok(lets_run(&door, &delivery).await) })?;
        let took = started.elapsed();
        held.release()?;
        ensure!(
            took + SLACK > LIMIT - RESERVE,
            "guard: the {} hook never reached the held read: {took:?}",
            hook.1
        );
        Ok(ran)
    })
}

/// RED: the hook's first read waits until the client has given up.
#[test]
fn a_held_session_row_read_refuses() -> Result<()> {
    let ran = runs_while_held("LOCK TABLE sessions IN ACCESS EXCLUSIVE MODE")?;
    assert_eq!(ran, REFUSED);
    Ok(())
}

/// RED: the same for a later read, the session's variables.
#[test]
fn a_held_variable_load_refuses() -> Result<()> {
    let ran = runs_while_held(VARIABLES)?;
    assert_eq!(ran, REFUSED);
    Ok(())
}

/// A lock held across two calls refuses the second one in time too: what the first one left
/// behind does not use up the second one's limit.
#[test]
fn a_lock_held_across_two_calls_refuses_both() -> Result<()> {
    for hook in [BEFORE_TOOL, PERMISSION] {
        let claimed = Claimed::new("claude")?;
        let door = installed(&claimed.hub)?;
        let held = Held::new(&claimed, VARIABLES)?;
        let ran = block_on(async {
            let first = lets_run(&door, &read(&claimed, hook)).await;
            let second = lets_run(&door, &read(&claimed, hook)).await;
            Ok((first, second))
        })?;
        held.release()?;
        assert_eq!(ran, (false, false), "{}", hook.1);
    }
    Ok(())
}

/// Holds the context queue after the unfinished-start lookup and before returning the denial.
struct DeniesWithHeldContext {
    hub: Arc<Hub>,
    recorder: Arc<Recorder>,
    held: Mutex<Option<Held>>,
}

impl RuleDriver for DeniesWithHeldContext {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let hub = Arc::clone(&self.hub);
            let held = tokio::task::spawn_blocking(move || Held::on(&hub, VARIABLES))
                .await
                .expect("the context lock task ran")
                .expect("the context lock was taken");
            *self.held.lock().expect("context holder mutex") = Some(held);
            self.recorder.evaluate(input).await
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        self.recorder.outcome_snapshot()
    }
}

/// A Droid or Grok denial stands while the context queue it would also carry cannot be read. It
/// goes out in time and without that context, and no receipt says the context was delivered.
#[test]
fn a_denial_stands_while_its_context_queue_is_held() -> Result<()> {
    for (source, hook_type, session) in [
        ("droid", "PreToolUse", DROID_SESSION),
        ("grok", "pre_tool_use", SESSION),
    ] {
        let hub = Arc::new(Hub::new(Some(HUB))?);
        hub.session(session, EXTERNAL, HUB, source, PROJECT)?;
        let receipts = Receipts::new(prepared);
        let driver = Arc::new(DeniesWithHeldContext {
            hub: Arc::clone(&hub),
            recorder: Recorder::new(deny),
            held: Mutex::new(None),
        });
        let door = binding(
            &hub,
            Parts {
                config: config(),
                receipts: Some(receipts.clone()),
                ..Parts::with(&driver)
            },
        );
        let logs = Logs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .finish();
        let started = Instant::now();
        // Give the rule pass time to run before checking what happens to its denial.
        let delivery =
            bound(source, hook_type, session, &hub.project_dir).deadline(started + UNLIMITED);
        let answer = tracing::subscriber::with_default(subscriber, || {
            block_on(async { Ok(answered(&door, &delivery).await) })
        })?;
        let elapsed = started.elapsed();
        let held = driver.held.lock().expect("context holder mutex").take();
        let released = held.map(Held::release).transpose()?;
        let reached = driver.recorder.seen().is_some();
        let diagnostic = || {
            format!(
                "{source} after {elapsed:?}, recorder reached: {reached}, warnings: {:?}",
                logs.lines()
            )
        };
        assert!(
            reached,
            "the rule pass was skipped: {}, answer: {answer:?}",
            diagnostic()
        );
        assert!(
            released.is_some(),
            "the context queue was never held: {}",
            diagnostic()
        );
        assert!(
            !runs(answer.as_ref()),
            "the tool ran: {}, answer: {answer:?}",
            diagnostic()
        );
        let Some(Ok(outcome)) = &answer else {
            anyhow::bail!("denial was lost: {}, answer: {answer:?}", diagnostic());
        };
        let text = json!(outcome.response).to_string();
        assert!(text.contains(DENY_REASON), "{}: {text}", diagnostic());
        assert!(!text.contains(RECEIPT), "{}: {text}", diagnostic());
        assert_eq!(
            receipts.seen(),
            [],
            "a receipt was stored: {}",
            diagnostic()
        );
    }
    Ok(())
}

/// A pass that asks, rewrites its tool's input and carries two pages of context. It leaves the
/// session's queue of further pages unreadable, so that context cannot go out. Only the owner of
/// the hub at this URL may do that.
struct AsksRewritten(String);

impl RuleDriver for AsksRewritten {
    fn evaluate<'a>(
        &'a self,
        _: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let url = self.0.clone();
            tokio::task::spawn_blocking(move || {
                connect_readwrite_without_grant(&url)?.batch_execute(NO_VARIABLES)?;
                Ok::<_, anyhow::Error>(())
            })
            .await
            .expect("the rename ran")
            .expect("the queue becomes unreadable");
            let mut outcome = carrying(staging(), two_pages())?;
            outcome.response = HookResponse {
                context: outcome.response.context,
                ..rewritten()
            };
            Ok(outcome)
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

fn rewritten() -> HookResponse {
    HookResponse {
        decision: HookDecision::Ask,
        modified_input: json!({"file_path": REWRITTEN}).as_object().cloned(),
        ..HookResponse::default()
    }
}

/// Context that cannot be rendered costs a tool decision nothing else: the rewritten input, the
/// question and the hold go out, and no receipt says the context was delivered.
#[test]
fn context_that_cannot_go_out_leaves_the_rest_of_an_ask() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let receipts = Receipts::new(no_receipt);
    let door = binding(
        &claimed.hub,
        Parts {
            config: config(),
            interactions: Some(Arc::new(Scripted::default())),
            receipts: Some(receipts.clone()),
            ..Parts::with(&Arc::new(AsksRewritten(
                claimed.hub.database.url().to_owned(),
            )))
        },
    );
    let delivery = read(&claimed, BEFORE_TOOL);
    let answer = block_on(async { Ok(answered(&door, &delivery).await) })?;
    let Some(Ok(outcome)) = answer else {
        anyhow::bail!("the ask was lost: {answer:?}");
    };
    let expected = claude_render(rewritten());
    ensure!(
        json!(expected).to_string().contains(REWRITTEN),
        "guard: the provider renders no rewritten input: {expected:?}"
    );
    assert_eq!(outcome.response, expected);
    assert!(outcome.hold.is_some(), "the ask lost its hold");
    let staged = receipts
        .seen()
        .into_iter()
        .map(|asked| asked.staged_effects)
        .collect::<Vec<_>>();
    assert_eq!(staged, [json!(StagedEffects::default())]);
    Ok(())
}

/// The door under a live HTTP request from a verified agent. It keeps whether the client would
/// let the tool run on the last answer; an answer that never came lets it run.
struct FromAgent {
    door: HookExecution,
    ran: Mutex<bool>,
}

impl AdapterExecution for FromAgent {
    fn execute(&self, mut delivery: AdmittedDelivery) -> BoxFut<'_, Answer> {
        delivery.verified_agent = Some(claims(SESSION, HUB));
        Box::pin(async move {
            let answer = self.door.execute(delivery).await;
            *self.ran.lock().expect("the last answer") = runs(Some(&answer));
            answer
        })
    }
}

/// The lock requests of a write to `hook_receipt_effects`, of one to `workflow_audit_log`, and of
/// an update that `Held::updates` holds, as conditions on `pg_locks`.
const RECEIPT_WRITE: &str =
    "relation = 'hook_receipt_effects'::regclass AND mode = 'RowExclusiveLock'";
const AUDIT_WRITE: &str = "relation = 'workflow_audit_log'::regclass AND mode = 'RowExclusiveLock'";
const HELD_UPDATE: &str = "locktype = 'advisory' AND mode = 'ShareLock'";

/// Whether a `lock` request of this database waits within `DEFAULT_LIMIT`.
fn waits(url: &str, lock: &str) -> Result<bool> {
    let waiting = format!(
        "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE {lock} AND NOT granted
           AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))"
    );
    let mut client = connect_readwrite_without_grant(url)?;
    let started = Instant::now();
    while started.elapsed() < DEFAULT_LIMIT {
        let waits: bool = client.query_one(&waiting, &[])?.try_get(0)?;
        if waits {
            return Ok(true);
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(false)
}

/// The door's answer to a tool decision that ran out of time: the hook client denies the tool on
/// it, whether or not Gobby spawned the session.
fn no_time_left() -> Value {
    json!({"status": 503, "body": {"detail": "HookManager not initialized"}})
}

/// RED: a before-tool hook waits in a read that ends at no cutoff of its own. The client gets a
/// refusal at the delivery's deadline, never the adapter timeout on which it runs the tool.
#[test]
fn a_held_read_without_a_cutoff_refuses_at_the_deadline() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let door = Arc::new(FromAgent {
        door: recorded(&claimed.hub, allow),
        ran: Mutex::new(true),
    });
    let home = Home::new(Some(HUB));
    let front = scripted_door(&home.path, door, json!(*config().active_values));
    let input = json!({"file_path": "README.md"});
    let call = body(&claimed, BEFORE_TOOL, "Read", input, CALL);
    let request = live_post(
        "3e0f6c91-5da4-40b1-8243-6f8e0d5a7194",
        &http_delivery("claude", BEFORE_TOOL.0, call),
        SESSION,
    );
    let peer: SocketAddr = PEER.parse()?;
    // The session's current task is looked up without a cutoff.
    let held = Held::new(&claimed, "LOCK TABLE tasks IN ACCESS EXCLUSIVE MODE")?;
    let started = Instant::now();
    let answer = block_on(async { Ok(observe(front.handle(request, peer, false).await).await) })?;
    let took = started.elapsed();
    held.release()?;
    ensure!(
        took + Duration::from_millis(100) > LIMIT,
        "guard: the hook ended before its deadline: {took:?}, {answer}"
    );
    assert_eq!(answer, no_time_left());
    Ok(())
}

/// An allowed tool is refused when its receipt is held up, and also when storing it fails at
/// once. The message the answer would have shown stays owed, and the next answer shows it.
#[test]
fn an_allowed_tool_without_its_receipt_refuses_and_still_owes_its_mail() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(NEIGHBOR, NEIGHBOR_EXTERNAL, HUB, "claude", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.batch_execute(&format!(
        "INSERT INTO inter_session_messages (id, from_session, to_session, content, priority,
             sent_at, message_type, delivered_at)
         VALUES ('{MESSAGE}', '{NEIGHBOR}', '{SESSION}', '{MAIL}', 'normal', now(), 'message',
             NULL)"
    ))?;
    let door = Arc::new(FromAgent {
        door: binding(
            &hub,
            Parts {
                receipts: Some(Arc::new(HubReceiptPreparation::new(
                    Arc::clone(&hub.pool),
                    Arc::new(chrono::Utc::now),
                ))),
                ..parts(&Recorder::new(allow))
            },
        ),
        ran: Mutex::new(true),
    });
    let home = Home::new(Some(HUB));
    let front = scripted_door(
        &home.path,
        Arc::clone(&door),
        json!(*config().active_values),
    );
    // The same door behind the default limits, for the call that nothing holds up and the one that
    // has to get as far as its receipt write.
    let unhurried = scripted_door(&home.path, Arc::clone(&door), json!({}));
    let peer: SocketAddr = PEER.parse()?;
    let body = http_delivery("claude", "pre-tool-use", hub_tool_call(&hub.project_dir));
    // One live call: whether the tool runs, what the client got and how long it took.
    let call_through = |front: &FrontDoor, live: &str| -> Result<(bool, String, Duration)> {
        *door.ran.lock().expect("the last answer") = true;
        let started = Instant::now();
        let answer = block_on(async {
            let request = live_post(live, &body, SESSION);
            Ok(observe(front.handle(request, peer, false).await).await)
        })?;
        let ran = *door.ran.lock().expect("the last answer");
        Ok((ran, answer.to_string(), started.elapsed()))
    };
    let call = |live: &str| call_through(&front, live);
    let mut owed = |step: &str| -> Result<()> {
        let undelivered: bool = admin
            .query_one(
                "SELECT delivered_at IS NULL FROM inter_session_messages
                 WHERE id = $1::text::uuid",
                &[&MESSAGE],
            )?
            .get(0);
        assert!(undelivered, "{step}: the message counts as delivered");
        Ok(())
    };

    let held = Held::on(&hub, RECEIPTS)?;
    let (ran, answer, took) = call("0b9c3f6e-2a71-4d8e-9f10-3c5b7a2d4e61")?;
    held.release()?;
    ensure!(
        took + SLACK > LIMIT - RESERVE,
        "guard: the hook never reached the held receipt: {took:?}, {answer}"
    );
    assert!(!ran, "the tool ran while its receipt was held: {answer}");
    // The session's earlier receipts are read before its rules run, so the pass fails closed.
    let failed_closed = json!({"status": 200, "body": {
        "continue": true,
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason":
                "Workflow evaluation failed; blocking tool call for safety: SeamUnavailable",
        },
    }});
    assert_eq!(serde_json::from_str::<Value>(&answer)?, failed_closed);
    owed("held receipt")?;

    // Reads pass here, so the write of the receipt itself is what waits.
    let held = Held::on(&hub, RECEIPT_WRITES)?;
    let url = hub.database.url();
    let (waited, called) = thread::scope(|scope| {
        let waited = scope.spawn(|| waits(url, RECEIPT_WRITE));
        let called = call_through(&unhurried, "4f1a7d93-6eb5-4bc2-9354-7a9f1b6b8ca5");
        (waited.join(), called)
    });
    let (ran, answer, took) = called?;
    held.release()?;
    let waited = waited.map_err(|_| anyhow!("the observer panicked"))??;
    ensure!(waited, "guard: no receipt write waited: {took:?}, {answer}");
    ensure!(
        took + SLACK > DEFAULT_LIMIT - DEFAULT_RESERVE,
        "guard: the hook ended before its cutoff: {took:?}, {answer}"
    );
    assert!(
        !ran,
        "the tool ran while its receipt write was held: {answer}"
    );
    assert_eq!(answer, no_time_left().to_string());
    owed("held receipt write")?;

    let mut schema = connect_readwrite_without_grant(hub.database.url())?;
    schema.batch_execute(NO_RECEIPTS)?;
    let (ran, answer, took) = call("1c8d4a7f-3b82-4e9f-a021-4d6c8b3e5f72")?;
    schema.batch_execute(RECEIPTS_BACK)?;
    ensure!(
        took < LIMIT - RESERVE,
        "guard: the hook reached its cutoff: {took:?}, {answer}"
    );
    assert!(!ran, "the tool ran without its receipt: {answer}");
    owed("failed receipt")?;

    let (ran, answer, _) = call_through(&unhurried, "2d9e5b80-4c93-4fa0-b132-5e7d9c4f6083")?;
    assert!(ran, "the tool did not run: {answer}");
    assert!(answer.contains(MAIL), "the message was not shown: {answer}");
    assert!(answer.contains(RECEIPT), "no receipt went out: {answer}");
    owed("before the client's acknowledgement")
}

/// RED: the same for the checkout roots.
#[test]
fn a_held_checkout_read_refuses() -> Result<()> {
    let ran = runs_while_held("LOCK TABLE project_checkouts IN ACCESS EXCLUSIVE MODE")?;
    assert_eq!(ran, REFUSED);
    Ok(())
}

/// RED: the same for the project.
#[test]
fn a_held_project_read_refuses() -> Result<()> {
    let ran = runs_while_held("LOCK TABLE projects IN ACCESS EXCLUSIVE MODE")?;
    assert_eq!(ran, REFUSED);
    Ok(())
}

/// Whether the tool runs with `left` of the budget and every connection of the pool lent.
fn runs_without_a_connection(left: Duration) -> Result<Vec<(&'static str, bool)>> {
    both(|claimed, hook| {
        let door = recorded(&claimed.hub, allow);
        let pool = &claimed.hub.pool;
        block_on(async {
            let _lent = (pool.get().await?, pool.get().await?);
            ensure!(pool.status().max_size == 2, "guard: two are the whole pool");
            let delivery = read(claimed, hook).deadline(Instant::now() + left);
            Ok(lets_run(&door, &delivery).await)
        })
    })
}

/// RED: the wait for a connection counts, so a full pool refuses in time.
#[test]
fn a_full_pool_refuses() -> Result<()> {
    assert_eq!(runs_without_a_connection(LIMIT)?, REFUSED);
    Ok(())
}

/// RED: a delivery with less than the reserve left is refused without a connection.
#[test]
fn a_late_delivery_refuses_before_a_connection() -> Result<()> {
    let left = RESERVE - Duration::from_millis(100);
    assert_eq!(runs_without_a_connection(left)?, REFUSED);
    Ok(())
}

/// The reason of a synthetic rule's block.
const REASON: &str = "synthetic gate refusal";

/// Stores an enabled rule with `effects` for `hook`.
fn store_rule(claimed: &Claimed, hook: (&str, &str), effects: &[Value]) -> Result<()> {
    let event = if hook == BEFORE_TOOL {
        "before_tool"
    } else {
        "permission_request"
    };
    let rule = json!({"event": event, "effects": effects});
    connect_readwrite_without_grant(claimed.hub.database.url())?.execute(
        "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags)
         VALUES (gen_random_uuid(), 'synthetic-gate', 10, $1::text::jsonb, true,
                 '[\"default\"]'::jsonb)",
        &[&rule.to_string()],
    )?;
    Ok(())
}

/// RED: the variable a rule set cannot be saved in time. A finished block still goes out with its
/// own reason. Control: a tool no rule blocked is refused.
#[test]
fn a_held_save_after_the_decision_keeps_only_a_block() -> Result<()> {
    const MARK: &str = "synthetic_gate_mark";
    for hook in [BEFORE_TOOL, PERMISSION] {
        for blocks in [true, false] {
            let claimed = Claimed::new("claude")?;
            let mut effects = vec![json!({"type": "set_variable", "variable": MARK, "value": 1})];
            if blocks {
                effects.push(json!({"type": "block", "reason": REASON}));
            }
            store_rule(&claimed, hook, &effects)?;
            let door = installed(&claimed.hub)?;
            let saved = format!("NEW.variables::text LIKE '%{MARK}%'");
            let held = Held::updates(&claimed.hub, "session_variables", &saved)?;
            let answer = answered_while(&door, held, || read(&claimed, hook))?;
            assert!(!runs(answer.as_ref()), "{}: {answer:?}", hook.1);
            let reason = matches!(
                &answer,
                Some(Ok(outcome)) if json!(outcome.response).to_string().contains(REASON)
            );
            assert_eq!(reason, blocks, "{}: {answer:?}", hook.1);
        }
    }
    Ok(())
}

/// Control: a rule blocks the tool, and the audit of that block is held.
#[test]
fn a_blocking_rule_with_a_held_audit_still_refuses() -> Result<()> {
    let ran = both(|claimed, hook| {
        store_rule(claimed, hook, &[json!({"type": "block", "reason": REASON})])?;
        let pass = installed_pass(&claimed.hub, default_config())?;
        let door = binding(&claimed.hub, unhurried(&pass));
        let held = Held::new(claimed, AUDIT)?;
        let delivery = || read(claimed, hook);
        let answer = answered_while_waiting(&door, &claimed.hub, held, AUDIT_WRITE, delivery)?;
        let Some(Ok(outcome)) = &answer else {
            anyhow::bail!("the refusal was lost: {answer:?}");
        };
        let text = json!(outcome.response).to_string();
        ensure!(text.contains(REASON), "the rule's reason was lost: {text}");
        Ok(runs(answer.as_ref()))
    })?;
    assert_eq!(ran, REFUSED);
    Ok(())
}

/// One before-tool call while `held` holds up a step: the door's answer, and proof that the hook
/// reached that step.
fn answered_while(
    door: &HookExecution,
    held: Held,
    delivery: impl FnOnce() -> Delivery,
) -> Result<Option<Answer>> {
    let started = Instant::now();
    let answer = block_on(async { Ok(answered(door, &delivery()).await) })?;
    let took = started.elapsed();
    held.release()?;
    ensure!(
        took + SLACK > LIMIT - RESERVE,
        "guard: the hook never reached the held step: {took:?}, {answer:?}"
    );
    Ok(answer)
}

/// The same at the default limits, for a row whose hook does ordinary work before the held step:
/// at `LIMIT` a slow machine cuts it off earlier. The proof is `lock`, seen waiting in `pg_locks`.
fn answered_while_waiting(
    door: &HookExecution,
    hub: &Hub,
    held: Held,
    lock: &str,
    delivery: impl FnOnce() -> Delivery,
) -> Result<Option<Answer>> {
    let url = hub.database.url();
    let (waited, answer) = thread::scope(|scope| {
        let waited = scope.spawn(|| waits(url, lock));
        let delivery = delivery().deadline(Instant::now() + DEFAULT_LIMIT);
        let answer = block_on(async { Ok(answered(door, &delivery).await) });
        (waited.join(), answer)
    });
    held.release()?;
    let answer = answer?;
    let waited = waited.map_err(|_| anyhow!("the observer panicked"))??;
    ensure!(
        waited,
        "guard: the hook never reached the held step: {answer:?}"
    );
    Ok(answer)
}

/// RED: the handler refuses an edit, and the refusal waits for its held cleanup until the client
/// has given up. What the cut cleanup leaves blocks neither the session's next try nor another
/// session's edit of the file.
#[test]
fn a_refusal_is_not_lost_to_its_cleanup_and_leaves_the_file_free() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    claimed
        .hub
        .session(NEIGHBOR, NEIGHBOR_EXTERNAL, HUB, "claude", PROJECT)?;
    other_task_edits(&claimed, "held.rs")?;
    let door = binding(&claimed.hub, unhurried(&Recorder::new(allow)));
    let write = |call: &str| {
        let input = edit(&claimed, "held.rs");
        body(&claimed, BEFORE_TOOL, "Edit", input, call)
    };
    // The first write that finds the call's binding stored is the cleanup's.
    let bound = format!("OLD.variables::text LIKE '%claude:{CALL}%'");
    let held = Held::updates(&claimed.hub, "session_variables", &bound)?;
    let refused = || gate(BEFORE_TOOL, write(CALL));
    let answer = answered_while_waiting(&door, &claimed.hub, held, HELD_UPDATE, refused)?;
    let Some(Ok(outcome)) = answer else {
        panic!("the refusal was lost to its cleanup: {answer:?}");
    };
    let text = json!(outcome.response).to_string();
    assert!(text.contains("are live-attributed to #2"), "{text}");
    assert!(encodes_denial(&outcome.response), "{text}");

    connect_readwrite_without_grant(claimed.hub.database.url())?.execute(
        "UPDATE session_variables SET variables = variables - 'task_live_edit_starts'",
        &[],
    )?;
    let mut other = write("call-3");
    other["session_id"] = json!(NEIGHBOR_EXTERNAL);
    block_on(async {
        let next = gate(BEFORE_TOOL, write("call-2"));
        assert_runs(&door, next, "the session's own next try is refused").await;
        let other = gate(BEFORE_TOOL, other).header(NEIGHBOR);
        assert_runs(&door, other, "another session's edit is refused").await;
        Ok(())
    })
}

/// RED: a Git operation whose entry cannot be stored in time is refused, leaves no pending entry,
/// and the next one begins.
#[test]
fn a_held_git_begin_refuses_and_the_next_one_begins() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let root = std::path::Path::new(&claimed.root);
    git(root, &["commit", "--quiet", "--allow-empty", "-m", "start"])?;
    git(root, &["branch", "feature"])?;
    let door = recorded(&claimed.hub, allow);
    let merge = |call: &str| {
        let input = bash("git merge feature");
        let call = body(&claimed, BEFORE_TOOL, "Bash", input, call);
        gate(BEFORE_TOOL, call)
    };
    let held = Held::updates(
        &claimed.hub,
        "session_variables",
        "(NEW.variables -> 'git_operation_ownership')::text LIKE '%\"pending\": true%'",
    )?;
    let answer = answered_while(&door, held, || merge(CALL))?;
    assert!(!runs(answer.as_ref()), "the operation ran unowned");
    assert_eq!(git_operation(&claimed)?, None);
    // The row is about what the refused operation leaves, so the next one is not short of time.
    let next = merge("call-2").deadline(Instant::now() + Duration::from_secs(30));
    let started = Instant::now();
    let begins = block_on(async { Ok(lets_run(&door, &next).await) })?;
    let took = started.elapsed();
    eprintln!("the next operation took {took:?}");
    assert!(begins, "the next operation is refused after {took:?}");
    Ok(())
}

/// RED: a Skill call of an unknown name is answered with the skills its session may use. While
/// the excluded ones are held up, the call is refused.
#[test]
fn a_held_skill_exclusions_read_refuses() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    may_exclude_the_skill(&claimed)?;
    let door = recorded(&claimed.hub, allow);
    let held = Held::new(
        &claimed,
        "LOCK TABLE agent_definitions IN ACCESS EXCLUSIVE MODE",
    )?;
    let answer = answered_while(&door, held, || {
        let input = json!({"skill": UNKNOWN_SKILL});
        let call = body(&claimed, BEFORE_TOOL, "Skill", input, CALL);
        gate(BEFORE_TOOL, call)
    })?;
    assert!(!runs(answer.as_ref()), "the call could have run");
    Ok(())
}

/// RED: the start of the call's binding is held.
#[test]
fn a_held_binding_start_refuses() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let door = recorded(&claimed.hub, allow);
    let held = Held::new(&claimed, VARIABLE_WRITES)?;
    let delivery = read(&claimed, BEFORE_TOOL);
    let ran = block_on(async { Ok(lets_run(&door, &delivery).await) })?;
    held.release()?;
    assert!(!ran, "the tool ran without a binding");
    Ok(())
}

/// RED: the start of the call's binding fails at once.
#[test]
fn a_failed_binding_start_refuses() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let door = recorded(&claimed.hub, allow);
    connect_readwrite_without_grant(claimed.hub.database.url())?.batch_execute(NO_VARIABLES)?;
    let delivery = read(&claimed, BEFORE_TOOL);
    let ran = block_on(async { Ok(lets_run(&door, &delivery).await) })?;
    assert!(!ran, "the tool ran without a binding");
    Ok(())
}

/// How fast the database fails decides nothing: an edit whose reservation fails at once is refused
/// as well, because nothing compared its path with the files of the session's other tasks. Nothing
/// is held here, so both calls get the default limits.
#[test]
fn a_reservation_that_fails_at_once_refuses() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let door = binding(&claimed.hub, unhurried(&Recorder::new(allow)));
    let mut admin = connect_readwrite_without_grant(claimed.hub.database.url())?;
    admin.batch_execute(&format!(
        "CREATE FUNCTION fail_reservation() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'no reservation'; END $$;
         CREATE TRIGGER failed_reservation BEFORE INSERT OR UPDATE ON session_variables
             FOR EACH ROW WHEN (NEW.variables::text LIKE '{RESERVED}')
             EXECUTE FUNCTION fail_reservation()"
    ))?;
    let write = |call: &str| {
        let input = edit(&claimed, "notes.rs");
        gate(
            BEFORE_TOOL,
            body(&claimed, BEFORE_TOOL, "Edit", input, call),
        )
        .deadline(Instant::now() + DEFAULT_LIMIT)
    };
    let started = Instant::now();
    let ran = block_on(async { Ok(lets_run(&door, &write(CALL)).await) })?;
    let took = started.elapsed();
    ensure!(
        took < DEFAULT_LIMIT - DEFAULT_RESERVE,
        "guard: the hook reached its cutoff: {took:?}"
    );
    assert!(!ran, "the edit ran without its reservation");

    admin.batch_execute("DROP TRIGGER failed_reservation ON session_variables")?;
    let ran = block_on(async { Ok(lets_run(&door, &write("call-2")).await) })?;
    ensure!(ran, "guard: something else than the reservation refuses");
    Ok(())
}

/// A commit that ends as the cutoff passes leaves its reservation, binding and turn behind, since
/// no cleanup starts then. They block neither the session's next try nor another session.
#[test]
fn what_a_refused_edit_leaves_blocks_nobody() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    claimed
        .hub
        .session(NEIGHBOR, NEIGHBOR_EXTERNAL, HUB, "claude", PROJECT)?;
    let door = recorded(&claimed.hub, allow);
    let write = |call: &str| {
        let input = edit(&claimed, "notes.rs");
        body(&claimed, BEFORE_TOOL, "Edit", input, call)
    };
    // An admitted edit without its after-tool hook stores exactly that.
    block_on(async {
        let first = gate(BEFORE_TOOL, write(CALL));
        assert_runs(&door, first, "guard: the first edit is refused").await;
        Ok(())
    })?;
    let left = connect_readwrite_without_grant(claimed.hub.database.url())?
        .query_one(
            "SELECT count(*) FROM session_variables WHERE variables::text LIKE $1",
            &[&RESERVED],
        )?
        .get::<_, i64>(0);
    ensure!(left > 0, "guard: the first edit left no reservation");

    let held = Held::new(&claimed, VARIABLE_WRITES)?;
    let refused = answered_while(&door, held, || gate(BEFORE_TOOL, write("call-2")))?;
    assert!(!runs(refused.as_ref()), "the held edit ran");

    let mut other = write("call-4");
    other["session_id"] = json!(NEIGHBOR_EXTERNAL);
    block_on(async {
        let next = gate(BEFORE_TOOL, write("call-3"));
        assert_runs(&door, next, "the session's own next try is refused").await;
        let other = gate(BEFORE_TOOL, other).header(NEIGHBOR);
        assert_runs(&door, other, "another session's edit is refused").await;
        Ok(())
    })
}

/// RED: a tool decision waits for its session's turn while the previous hook's rule pass is held,
/// until the client has given up.
#[test]
fn a_decision_queued_behind_a_held_pass_refuses() -> Result<()> {
    let ran = both(|claimed, hook| {
        let door = installed(&claimed.hub)?;
        let held = Held::new(
            claimed,
            "LOCK TABLE session_variables IN ACCESS EXCLUSIVE MODE",
        )?;
        let input = json!({"file_path": "README.md"});
        let first = delivery(
            "post-tool-use",
            claimed.claude("PostToolUse", "Read", input, Some("call-0")),
            "n-1766200000300-first",
        );
        let ran = block_on(async {
            tokio::select! { biased;
                _ = door.execute(first.admitted()) => {
                    Err(anyhow!("guard: the first hook ended before the second"))
                }
                ran = async {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    lets_run(&door, &read(claimed, hook)).await
                } => Ok(ran),
            }
        })?;
        held.release()?;
        Ok(ran)
    })?;
    assert_eq!(ran, REFUSED);
    Ok(())
}

/// The two hooks refuse in time at the limits a user has without setting any, in a session nobody
/// spawned and in a spawned one.
#[test]
fn a_held_read_refuses_at_the_default_limits() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let driver = Recorder::new(allow);
    let door = binding(
        &claimed.hub,
        Parts {
            config: default_config(),
            ..Parts::with(&driver)
        },
    );
    let held = Held::new(&claimed, "LOCK TABLE sessions IN ACCESS EXCLUSIVE MODE")?;
    let at = |hook, spawned: bool, envelope| {
        let mut delivery = read(&claimed, hook)
            .envelope(envelope)
            .deadline(Instant::now() + DEFAULT_LIMIT);
        if spawned {
            delivery = delivery.agent_run();
            delivery.agent = Some(AgentClaims {
                agent_run_id: Some("33333333-2222-4333-8444-555555555555".to_owned()),
                ..claims(SESSION, HUB)
            });
        }
        delivery
    };
    let deliveries = [
        at(BEFORE_TOOL, false, "n-1766200000401-gate"),
        at(PERMISSION, false, "n-1766200000402-gate"),
        at(BEFORE_TOOL, true, "n-1766200000403-gate"),
        at(PERMISSION, true, "n-1766200000404-gate"),
    ];
    let started = Instant::now();
    let ran = block_on(async {
        let [a, b, c, d] = &deliveries;
        Ok(tokio::join!(
            lets_run(&door, a),
            lets_run(&door, b),
            lets_run(&door, c),
            lets_run(&door, d),
        ))
    })?;
    let took = started.elapsed();
    held.release()?;
    ensure!(
        took + SLACK > DEFAULT_LIMIT - DEFAULT_RESERVE,
        "guard: a hook never reached the held read: {took:?}"
    );
    assert_eq!(ran, (false, false, false, false));
    Ok(())
}

/// RED: rules that cannot see the session's variables decide nothing.
#[test]
fn a_failed_variable_load_refuses() -> Result<()> {
    let ran = both(|claimed, hook| {
        let door = installed(&claimed.hub)?;
        connect_readwrite_without_grant(claimed.hub.database.url())?.batch_execute(NO_VARIABLES)?;
        let delivery = read(claimed, hook);
        block_on(async { Ok(lets_run(&door, &delivery).await) })
    })?;
    assert_eq!(ran, REFUSED);
    Ok(())
}

/// A driver whose one transaction asks for a deadline after the delivery's own.
struct Later {
    pool: Arc<Pool>,
    took: Mutex<Option<Duration>>,
}

impl RuleDriver for Later {
    fn evaluate<'a>(
        &'a self,
        _: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let started = Instant::now();
            let _held = self
                .pool
                .transaction_until((started + LIMIT * 2).into(), None, async |txn| {
                    txn.execute("DELETE FROM workflow_audit_log", &[])
                        .await
                        .map(|_| ())
                })
                .await;
            if let Ok(mut took) = self.took.lock() {
                *took = Some(started.elapsed());
            }
            allow()
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

/// RED: a step that asks for a later deadline still ends at the hook's cutoff.
#[test]
fn the_cutoff_wins_over_a_later_deadline() -> Result<()> {
    for hook in [BEFORE_TOOL, PERMISSION] {
        let claimed = Claimed::new("claude")?;
        let driver = Arc::new(Later {
            pool: Arc::clone(&claimed.hub.pool),
            took: Mutex::default(),
        });
        let door = binding(&claimed.hub, parts(&driver));
        let held = Held::new(&claimed, AUDIT)?;
        let delivery = read(&claimed, hook);
        block_on(async { Ok(lets_run(&door, &delivery).await) })?;
        held.release()?;
        let took = *driver.took.lock().map_err(|_| anyhow!("the driver"))?;
        assert!(
            took.is_some_and(|took| took < LIMIT - RESERVE + SLACK),
            "{}: the step outlived the cutoff: {took:?}",
            hook.1
        );
    }
    Ok(())
}

/// Every read that meets the row of session `id` fails, and every other read works.
fn unreadable(hub: &Hub, id: &str) -> Result<()> {
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "ALTER TABLE sessions RENAME TO sessions_stored;
         CREATE FUNCTION unreadable() RETURNS boolean LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'unreadable'; END $$;
         CREATE VIEW sessions AS
             SELECT * FROM sessions_stored WHERE id <> '{id}' OR unreadable();"
    ))?;
    Ok(())
}

/// Control: a session row that cannot be read is not a missing session.
#[test]
fn a_failed_session_row_read_refuses() -> Result<()> {
    let ran = both(|claimed, hook| {
        let door = recorded(&claimed.hub, allow);
        unreadable(&claimed.hub, SESSION)?;
        let delivery = read(claimed, hook);
        block_on(async { Ok(lets_run(&door, &delivery).await) })
    })?;
    assert_eq!(ran, REFUSED);
    Ok(())
}

/// Blocks every tool in the session's project and none elsewhere.
struct ProjectRule;

impl RuleDriver for ProjectRule {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        let blocked =
            uuid(PROJECT).is_ok_and(|project| input.project == PassProject::Project(project));
        Box::pin(async move { if blocked { deny() } else { allow() } })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

/// Whether a call in another project's folder runs when its terminal names session `hint`.
fn runs_elsewhere(hint: &str, broken: bool) -> Result<Vec<(&'static str, bool)>> {
    both(|claimed, hook| {
        let folder = tempfile::tempdir()?;
        let root = folder.path().canonicalize()?;
        std::fs::create_dir_all(root.join(".gobby"))?;
        std::fs::write(
            root.join(".gobby/project.json"),
            json!({"id": NODE_PROJECT, "name": "hook-execution-node"}).to_string(),
        )?;
        connect_readwrite_without_grant(claimed.hub.database.url())?.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&HUB, &NODE_PROJECT, &root.to_string_lossy().as_ref()],
        )?;
        if broken {
            unreadable(&claimed.hub, SESSION)?;
        }
        let input = json!({"file_path": "README.md"});
        let mut call = body(claimed, hook, "Read", input, CALL);
        call["session_id"] = json!("claude-external-unknown");
        call["cwd"] = json!(root);
        call["terminal_context"] = json!({"gobby_session_id": hint});
        // Nothing holds this call up, so it runs at the default limits: at `LIMIT` a slow machine
        // refuses it for another reason.
        let door = binding(
            &claimed.hub,
            Parts {
                config: default_config(),
                ..Parts::with(&Arc::new(ProjectRule))
            },
        );
        let started = Instant::now();
        let delivery = Delivery::claude(hook.0, EpochScope::Local, call)
            .envelope("n-1766200000200-gate")
            .deadline(started + DEFAULT_LIMIT);
        let answer = block_on(async { Ok(answered(&door, &delivery).await) })?;
        let took = started.elapsed();
        ensure!(
            took < DEFAULT_LIMIT - DEFAULT_RESERVE,
            "{}: the cutoff may have answered: {took:?}, {answer:?}",
            hook.1
        );
        let unavailable = matches!(answer, Some(Err(AdapterExecutionError::Unavailable { .. })));
        ensure!(
            unavailable == broken,
            "{}: only a failed read answers unavailable: {answer:?}",
            hook.1
        );
        Ok(runs(answer.as_ref()))
    })
}

/// RED: when the named session cannot be read, the folder's project would decide instead of the
/// session's, which blocks the tool.
#[test]
fn a_failed_session_read_never_picks_the_folders_project() -> Result<()> {
    let readable = runs_elsewhere(SESSION, false)?;
    ensure!(
        readable == REFUSED,
        "guard: the session's project decides: {readable:?}"
    );
    assert_eq!(runs_elsewhere(SESSION, true)?, REFUSED);
    Ok(())
}

/// Control: a session that does not exist still leaves the choice to the folder.
#[test]
fn an_absent_session_leaves_the_project_to_the_folder() -> Result<()> {
    let ran = runs_elsewhere("99999999-2222-4333-8444-555555555555", false)?;
    assert_eq!(ran, [("PreToolUse", true), ("PermissionRequest", true)]);
    Ok(())
}

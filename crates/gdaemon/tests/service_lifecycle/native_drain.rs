//! Native counterparts of the worker-drain rows: the same lifecycle properties with the barrier's
//! inbox drain run by gdaemon's Native hooks backend.
//!
//! A Native drain cannot write the Python drain hold's marker. A row whose property needs the
//! barrier parked inside the Native drain parks it on the fixture's session row lock
//! (`auth::DrainLatch`). The Native barrier budget runs out about five seconds after the drain
//! starts, so a latched row reads only what its window must hold. gdaemon also runs the
//! classification itself, so no worker directive holds or fails it: a row that needs it held
//! keeps the run it fences locked (`barrier_fault::FenceLatch`, admission stays Pending), a row
//! that needs it to fail gives the run metadata that takes no fence
//! (`barrier_fault::spoil_fence`), and a row that needs a shut gate after it holds the worker's
//! session reconciliation (admission is Sealed). Native settlements are read from the
//! `gobby.hooks` log by exact envelope id and pass phase.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gobby_core::hook_ledger::Ledger;
use gobby_test_support::full_daemon::{FullDaemon, SeedContext};
use gobby_test_support::http_sender::agent;
use serde_json::{Value, json};

use super::super::common::barrier_fault::{FenceLatch, restore_fence};
use super::auth::{Credentials, DrainLatch, credentials, live_agent, native_hooks};
use super::serving::{
    a_worker_unbound, assert_stopped_on_the_signal_path, degraded, printed_incomplete,
    refused_for_an_earlier_worker, repeating_sealed_barrier,
};
use super::wakes::{
    CHANNEL, CHANNEL_TYPE, FETCHES, INBOUND_EVENTS, INBOUND_OPEN, RECEIVED, enqueue, envelope_id,
    notification, now_ms, pre_tool_use, seed_command,
};
use super::{
    BOOTED, BOOTS, BOOTSTRAP, Case, GDAEMON, REPO_ROOT, SESSION_STEP, UNRESOLVED, WAIT, admission,
    admission_state, assert_spoiled_generations, boots, classification_waits, database_url, gated,
    get, gobby_cli, held, hold_classification, home_of, json_lines, op_records, output_text,
    probe_write, read_json, release, rust_serve, seed, test_hub, unresolved_run, wait_open,
    wait_until,
};

const CLASSIFICATION: &str = "hook_barrier_classification";
const BARRIER_MARK: &str = "hook_replay_barrier";
const HOOK_LOG: &str = "logs/hooks.log";
const SETTLED: &str = "hook_inbox_dispatch_settled";
const PASS_COMPLETED: &str = "hook_inbox_periodic_pass_completed";
const RECOVERY: &str = "recovery";
const PERIODIC: &str = "periodic";
const ENVELOPE_HEADER: &str = "X-Gobby-Envelope-Id";

fn inbox_file(home: &Path, id: &str) -> PathBuf {
    home.join("hooks/inbox").join(format!("{id}.json"))
}

fn assert_native(home: &Path) {
    assert!(
        native_hooks(home),
        "the fixture serves the hooks family on the Native route"
    );
}

/// Starts the lifecycle daemon with `case` and the latch `hold` seeds before its first bind.
fn start_latched<L: 'static>(
    case: Case,
    hold: impl FnOnce(&SeedContext<'_>) -> Result<L, String> + 'static,
) -> (FullDaemon, L) {
    let latch = Arc::new(Mutex::new(None::<L>));
    let seeded = Arc::clone(&latch);
    let daemon = FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script(BOOTSTRAP)
        .ready_on_file(BOOTED)
        .serve_binary(&rust_serve())
        .seed(move |context| {
            let key = seed(case)(context)?;
            *seeded.lock().expect("fixture latch") = Some(hold(context)?);
            Ok(key)
        })
        .start()
        .expect("the Rust-mode daemon starts with the service lifecycle bootstrap");
    let latch = latch
        .lock()
        .expect("fixture latch")
        .take()
        .expect("the seed armed the latch");
    (daemon, latch)
}

/// Takes the unresolved run's envelope and its marker out of the inbox, so that a later drain
/// can settle all of its residue.
fn clear_unresolved(home: &Path) {
    let seeded = read_json(&home.join(UNRESOLVED));
    let id = seeded["envelope_id"]
        .as_str()
        .expect("the unresolved envelope's id");
    std::fs::remove_file(inbox_file(home, id)).expect("remove the unresolved envelope");
    let markers: Vec<PathBuf> = std::fs::read_dir(home.join("hooks/inbox/processed"))
        .expect("list the fixture ledger")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| read_json(path)["envelope_id"] == json!(id))
        .collect();
    assert_eq!(markers.len(), 1, "the unresolved envelope has one marker");
    std::fs::remove_file(&markers[0]).expect("remove the unresolved envelope's marker");
}

/// The envelopes still spooled in the inbox.
fn spooled(home: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(home.join("hooks/inbox"))
        .expect("list the fixture inbox")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect()
}

fn hook_log(home: &Path) -> Vec<String> {
    std::fs::read_to_string(home.join(HOOK_LOG))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let start = line.find(&format!("{name}="))? + name.len() + 1;
    line[start..].split_whitespace().next()
}

/// One Native settlement of an envelope: its log line, pass phase and pass id.
#[derive(Debug, PartialEq, Eq)]
struct Settlement {
    line: usize,
    phase: String,
    pass: String,
}

/// Every Native settlement of envelope `id`, in log order.
fn settlements(log: &[String], id: &str) -> Vec<Settlement> {
    log.iter()
        .enumerate()
        .filter(|(_, line)| line.contains(SETTLED) && field(line, "envelope_id") == Some(id))
        .map(|(line, text)| Settlement {
            line,
            phase: field(text, "phase").unwrap_or_default().to_owned(),
            pass: field(text, "pass_id").unwrap_or_default().to_owned(),
        })
        .collect()
}

fn phases(log: &[String], id: &str) -> Vec<String> {
    settlements(log, id)
        .into_iter()
        .map(|settlement| settlement.phase)
        .collect()
}

/// The pass ids of the periodic Native passes that completed at log line `from` or later.
fn periodic_passes_from(home: &Path, from: usize) -> Vec<String> {
    hook_log(home)
        .iter()
        .skip(from)
        .filter(|line| line.contains(PASS_COMPLETED) && field(line, "phase") == Some(PERIODIC))
        .filter_map(|line| field(line, "pass_id").map(str::to_owned))
        .collect()
}

/// Waits for a periodic pass other than `settling` to complete after the settlement. Passes hold
/// one pass lock, so that pass ran wholly after the settling pass.
fn a_later_periodic_pass(home: &Path, settled: &Settlement) -> bool {
    wait_until(WAIT, || {
        periodic_passes_from(home, settled.line + 1)
            .iter()
            .any(|pass| *pass != settled.pass)
    })
}

fn native_processed(home: &Path, id: &str) -> bool {
    let ledger = Ledger::new(home.join("hooks/inbox"));
    tokio::runtime::Runtime::new()
        .expect("read the fixture ledger")
        .block_on(ledger.is_processed(id))
        .expect("read the envelope's terminal record")
}

/// A live hook POST with the seeded agent's credentials, which the Native route admits once open.
fn hook_post(
    daemon: &FullDaemon,
    id: &str,
    envelope: &Value,
    credentials: &Credentials,
) -> Option<(u16, Value)> {
    let url = format!("{}/api/hooks/execute", daemon.front_door());
    let mut request = agent()
        .post(&url)
        .set(ENVELOPE_HEADER, id)
        .set("Content-Type", "application/json");
    for (name, value) in live_agent(credentials) {
        request = request.set(name, &value);
    }
    let response = match request.send_string(&envelope.to_string()) {
        Ok(response) => response,
        Err(error) => error.into_response()?,
    };
    let status = response.status();
    let body = response
        .into_string()
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    Some((status, body))
}

/// Native counterpart of `serving::a_repeating_sealed_barrier_refuses_a_plain_stop_and_a_forced_
/// stop_takes_the_signal_path`: the plain stop is refused while unbound, a generation bound after
/// the arming parks in its Native drain bound and Pending, and the forced stop takes the signal
/// path with that generation's barrier still waiting on a latched row.
#[test]
fn native_a_parked_drain_keeps_a_sealed_barrier_pending_and_a_forced_stop_takes_the_signal_path() {
    let Some(_url) = test_hub() else { return };
    let (daemon, _) = repeating_sealed_barrier(json!({}), Vec::new(), None);
    let home = home_of(&daemon);
    assert_native(&home);
    let state = a_worker_unbound(&daemon);
    assert_eq!(
        state.as_deref(),
        Some("unbound"),
        "a respawned worker's generation is unbound"
    );
    let plain = gobby_cli(&daemon, &["stop"]);
    assert!(
        refused_for_an_earlier_worker(&plain),
        "a plain gobby stop is refused for a possible earlier worker and names --force: {}",
        output_text(&plain)
    );
    let write = probe_write(&daemon);
    assert!(
        gated(&write),
        "the refused stop left the daemon gated: {write:?}"
    );
    // Once the drain's budget runs out, the classification waits on the run's row, so the parked
    // generation stays Pending however long the CLI calls below take.
    let fence = FenceLatch::hold(&database_url(&home), &unresolved_run(&home))
        .expect("hold the unresolved run's row");
    let mut latch = DrainLatch::after_start(&daemon);
    let parked = latch.parked(&daemon);
    let health = get(&daemon, "/api/health");
    assert!(
        parked,
        "a generation bound after the arming parked its Native drain on the latched row"
    );
    assert_eq!(
        health.as_ref().map(|(status, _)| *status),
        Some(200),
        "the bound generation parked in its Native drain forwards /api/health: {health:?}"
    );
    let block = health
        .as_ref()
        .map(|(_, body)| body["gdaemon"]["admission"].clone())
        .unwrap_or_default();
    assert_eq!(
        (&block["state"], &block["failing_slot"]),
        (&json!("pending"), &json!(CLASSIFICATION)),
        "the parked generation is pending and names the failing slot: {block}"
    );
    let write = probe_write(&daemon);
    assert!(gated(&write), "a write gets the gate's 503: {write:?}");
    let (_, body) = write.unwrap_or_default();
    let refused = &body["backend"]["admission"];
    assert_eq!(
        refused["failing_slot"],
        json!(CLASSIFICATION),
        "the gated 503 names the failing slot: {body}"
    );
    assert!(
        refused["incomplete_generations"].as_u64().unwrap_or(0) >= 2,
        "the gated 503 carries the count: {body}"
    );
    let status = gobby_cli(&daemon, &["status"]);
    let text = output_text(&status);
    assert!(status.status.success(), "gobby status completes: {text}");
    assert!(
        text.contains("Worker admission")
            && text.contains(&format!("failing slot {CLASSIFICATION}")),
        "gobby status prints the admission block: {text}"
    );
    assert!(
        printed_incomplete(&text).unwrap_or(0) >= 2,
        "gobby status prints the incomplete-generation count: {text}"
    );
    let forced = gobby_cli(&daemon, &["stop", "--force"]);
    assert_stopped_on_the_signal_path(&daemon, &forced);
    // The teardown drops the run database, closing the latches' connections with it.
    latch.release();
    fence.release();
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// Native counterpart of `serving::the_barrier_degraded_mark_names_only_the_incomplete_
/// generation`: the first generation cannot record its fence, and while the replacement's Native
/// drain is parked the mark, slot and count stay. The drain then settles all residue inside its
/// budget and the open clears the mark, which the end of the classification does.
#[test]
fn native_the_barrier_degraded_mark_names_only_the_incomplete_generation() {
    let Some(_url) = test_hub() else { return };
    let (daemon, mut latch) = start_latched(
        Case {
            spoil_fence: true,
            ..Case::default()
        },
        DrainLatch::seed,
    );
    let home = home_of(&daemon);
    assert_native(&home);
    let latched = latch.id.clone();
    let counted = |state: &str| {
        let block = admission(&daemon).unwrap_or(Value::Null);
        block["incomplete_generations"] == json!(1) && block["state"] == json!(state)
    };
    assert_spoiled_generations(&daemon, 1);
    restore_fence(&database_url(&home), &unresolved_run(&home)).expect("restore the run");
    clear_unresolved(&home);
    // The replacement seen parked in its drain after this restore had not begun to classify.
    let bound = wait_until(WAIT, || counted("pending"));
    let parked = latch.parked(&daemon);
    let during = degraded(&daemon);
    let retained = admission(&daemon);
    let parked_boots = boots(&home);
    latch.release();
    assert!(
        bound && parked && parked_boots == 2,
        "fixture: the run was restored before the replacement of the incomplete generation left \
         its Native drain; {BOOTS} holds {parked_boots} boot(s)"
    );
    assert!(
        during
            .as_ref()
            .is_some_and(|names| names.iter().any(|name| name == BARRIER_MARK)),
        "/api/health keeps the barrier mark until a complete barrier: {during:?}"
    );
    let retained = retained.unwrap_or(Value::Null);
    assert_eq!(
        (
            &retained["state"],
            &retained["failing_slot"],
            &retained["incomplete_generations"]
        ),
        (&json!("pending"), &json!(CLASSIFICATION), &json!(1)),
        "the replacement's pending admission keeps the failing slot and the count: {retained}"
    );
    assert!(wait_open(&daemon), "the complete replacement opened");
    // The periodic drain starts at the open, so what the recovery phase settled and what is no
    // longer spooled was drained by the barrier.
    let residue = spooled(&home);
    assert_eq!(
        phases(&hook_log(&home), &latched),
        vec![RECOVERY.to_owned()],
        "the replacement's barrier settled the latched envelope once"
    );
    assert_eq!(
        residue,
        Vec::<PathBuf>::new(),
        "the replacement's Native drain left no residue"
    );
    let after = degraded(&daemon);
    assert!(
        after
            .as_ref()
            .is_some_and(|names| !names.iter().any(|name| name == BARRIER_MARK)),
        "/api/health no longer names the barrier mark after the replacement opened: {after:?}"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// Holds the first generation's classification after its Native drain, refuses an admissible
/// live hook `envelope` builds, checks it stays spooled, then lets the generation open.
fn native_open_after_refusing(
    envelope: impl FnOnce(&FullDaemon, &Credentials) -> Value,
) -> (FullDaemon, String) {
    let (daemon, mut latch) = start_latched(Case::default(), hold_classification);
    let home = home_of(&daemon);
    assert_native(&home);
    assert!(
        classification_waits(&mut latch),
        "the generation's classification is held after its Native drain"
    );
    let credentials = credentials(&daemon);
    let id = envelope_id(now_ms());
    let envelope = envelope(&daemon, &credentials);
    enqueue(&home, &id, &envelope);
    let refused = hook_post(&daemon, &id, &envelope, &credentials);
    let state = admission_state(&daemon);
    let queued = inbox_file(&home, &id).exists();
    latch.release();
    assert!(
        gated(&refused),
        "the admissible live hook got the gate's 503: {refused:?}"
    );
    assert_eq!(
        state.as_deref(),
        Some("pending"),
        "the refusal came while Pending"
    );
    assert!(queued, "the refused hook stayed spooled before the release");
    assert!(wait_open(&daemon), "the generation opened");
    (daemon, id)
}

/// Native counterpart of `wakes::a_hook_refused_at_ingress_after_bind_is_dispatched_once_after_
/// the_open`: the refused hook is settled once, by a periodic Native pass, and a later periodic
/// pass settles it no more.
#[test]
fn native_a_hook_refused_at_ingress_after_bind_is_settled_once_after_the_open() {
    let Some(_url) = test_hub() else { return };
    let (daemon, id) = native_open_after_refusing(|daemon, _| notification(&home_of(daemon)));
    let home = home_of(&daemon);
    let mut first = None;
    let settled = wait_until(WAIT, || {
        first = settlements(&hook_log(&home), &id).into_iter().next();
        first.is_some()
    });
    assert!(
        settled,
        "a Native pass settled the refused hook after the open"
    );
    let first = first.expect("the first settlement");
    assert_eq!(
        first.phase, PERIODIC,
        "the refused hook, spooled after the barrier's pass, was settled by the periodic drain: \
         {first:?}"
    );
    assert!(
        a_later_periodic_pass(&home, &first),
        "a later periodic Native pass completed after the settlement"
    );
    assert_eq!(
        phases(&hook_log(&home), &id),
        vec![PERIODIC.to_owned()],
        "the refused hook was settled exactly once, a later pass replaying nothing"
    );
    assert!(native_processed(&home, &id), "the settlement is recorded");
    assert!(!inbox_file(&home, &id).exists(), "the hook left the inbox");
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// Native counterpart of `wakes::a_tool_decision_refused_at_ingress_after_bind_is_discarded_after_
/// the_open`: the refused tool decision leaves the inbox with no settlement, no processed record
/// and no quarantine through a periodic Native pass begun after it left.
#[test]
fn native_a_tool_decision_refused_at_ingress_after_bind_is_discarded_after_the_open() {
    let Some(_url) = test_hub() else { return };
    let (daemon, id) = native_open_after_refusing(|daemon, credentials| {
        pre_tool_use(daemon, &credentials.external_id)
    });
    let home = home_of(&daemon);
    assert!(
        wait_until(WAIT, || !inbox_file(&home, &id).exists()),
        "the refused tool decision left the inbox after the open"
    );
    let gone = hook_log(&home).len();
    // The first pass completing after the removal may be the discarding one; the second began
    // after it.
    assert!(
        wait_until(WAIT, || periodic_passes_from(&home, gone).len() >= 2),
        "a periodic Native pass ran after the discard"
    );
    // Native quarantine writes `{id}-{uuid}.json` and `.meta.json`; Python writes `{id}.json`.
    let quarantined: Vec<String> = std::fs::read_dir(home.join("hooks/inbox/quarantine"))
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with(&format!("{id}-")) || name.starts_with(&format!("{id}.")))
        .collect();
    assert_eq!(
        quarantined,
        Vec::<String>::new(),
        "the refused tool decision was not quarantined"
    );
    assert_eq!(
        settlements(&hook_log(&home), &id),
        Vec::new(),
        "the refused tool decision was never dispatched"
    );
    assert!(
        !native_processed(&home, &id),
        "the refused tool decision has no processed record"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// Native counterpart of `wakes::inbound_polling_waits_for_the_open_and_stores_one_message`: the
/// first generation's Native drain is parked on the latched row, and nothing is fetched, stored
/// or fanned out then or by that sealed generation at all; the replacement fetches only once its
/// inbound open has begun and stores the one message once through a later poll.
#[test]
fn native_inbound_polling_waits_for_the_open_and_stores_one_message() {
    let Some(_url) = test_hub() else { return };
    let (daemon, mut latch) = start_latched(
        Case {
            directives: json!({"inbound": {"channel_type": CHANNEL_TYPE}}),
            spoil_fence: true,
            seed_commands: vec![vec!["channel", CHANNEL_TYPE, CHANNEL]],
            ..Case::default()
        },
        DrainLatch::seed,
    );
    let home = home_of(&daemon);
    assert_native(&home);
    let stored = |daemon: &FullDaemon| {
        seed_command(daemon, &["inbound-state", CHANNEL])["stored"]
            .as_u64()
            .unwrap_or(0)
    };
    let received = |home: &Path| {
        json_lines(home, INBOUND_EVENTS)
            .into_iter()
            .filter(|event| event["event"] == json!(RECEIVED))
            .count()
    };
    let parked = latch.parked(&daemon);
    // These reads are negative. A read after the budget ran out still sees the first
    // generation's effects, which the full-lifetime check below holds at zero.
    let state = admission_state(&daemon);
    let parked_boots = boots(&home);
    let while_held = json_lines(&home, FETCHES);
    let received_while_held = received(&home);
    let stored_while_held = stored(&daemon);
    latch.release();
    assert!(
        parked && parked_boots == 1,
        "the first generation's Native drain waited on the latched row ({parked_boots} boot(s))"
    );
    assert_eq!(
        state.as_deref(),
        Some("pending"),
        "the parked generation was pending"
    );
    assert!(
        while_held.is_empty() && stored_while_held == 0 && received_while_held == 0,
        "nothing was fetched, stored or fanned out while the Native drain was parked: \
         {while_held:?}, {stored_while_held} stored, {received_while_held} event(s)"
    );
    let first = json_lines(&home, BOOTS)
        .first()
        .map(|boot| boot["pid"].clone())
        .unwrap_or_default();
    assert_spoiled_generations(&daemon, 1);
    restore_fence(&database_url(&home), &unresolved_run(&home)).expect("restore the run");
    // With no second worker yet, no second classification can have begun.
    assert_eq!(
        boots(&home),
        1,
        "fixture: the run was restored before the replacement booted"
    );
    assert!(
        wait_until(WAIT, || boots(&home) >= 2),
        "the incomplete generation was replaced"
    );
    assert!(wait_open(&daemon), "the replacement opened");
    let replacement = json_lines(&home, BOOTS)
        .get(1)
        .map(|boot| boot["pid"].clone())
        .unwrap_or_default();
    let fetched = wait_until(WAIT, || !json_lines(&home, FETCHES).is_empty());
    assert!(fetched, "the replacement's adapter fetched after the open");
    let opened_at = op_records(&home, INBOUND_OPEN)
        .iter()
        .filter(|record| record["pid"] == replacement)
        .find_map(|record| record["started_ms"].as_u64());
    let fetches = json_lines(&home, FETCHES);
    assert!(
        fetches.iter().all(|fetch| fetch["pid"] != first),
        "the generation sealed incomplete never fetched: {fetches:?}"
    );
    assert!(
        opened_at.is_some_and(|opened| fetches
            .iter()
            .all(|fetch| fetch["ms"].as_u64().is_some_and(|ms| ms >= opened))),
        "every fetch came once the replacement's inbound open had begun at {opened_at:?}: \
         {fetches:?}"
    );
    assert!(
        wait_until(WAIT, || stored(&daemon) >= 1),
        "the fetched message is stored"
    );
    let polled_again = wait_until(WAIT, || json_lines(&home, FETCHES).len() > fetches.len());
    assert!(polled_again, "the adapter polled again after the store");
    assert_eq!(stored(&daemon), 1, "the one fetched message is stored once");
    assert_eq!(
        received(&home),
        1,
        "the stored message's event is fanned out once: {:?}",
        json_lines(&home, INBOUND_EVENTS)
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// Native counterpart of `wakes::the_replacement_barrier_drains_only_envelopes_from_before_its_
/// bind`, for the replacement (`recovery_serve` covers the first generation's cutoff). The
/// replacement's Native drain parks on the latched row; an envelope stamped before its bind is
/// settled by its barrier, one spooled while it is parked and Pending is left to the periodic
/// drain and settled there once.
#[test]
fn native_the_replacement_barrier_drains_only_envelopes_from_before_its_bind() {
    let Some(_url) = test_hub() else { return };
    let (daemon, mut latch) = start_latched(
        Case {
            directives: json!({
                "fail_entry": "coordination_waits",
                "hold": {"step": SESSION_STEP, "boots": [2]},
            }),
            ..Case::default()
        },
        DrainLatch::seed,
    );
    let home = home_of(&daemon);
    assert_native(&home);
    let latched = latch.id.clone();
    let before = envelope_id(now_ms());
    enqueue(&home, &before, &notification(&home));
    let parked = latch.parked(&daemon);
    let parked_boots = boots(&home);
    let after = envelope_id(now_ms());
    enqueue(&home, &after, &notification(&home));
    let state = admission_state(&daemon);
    latch.release();
    assert!(
        parked && parked_boots == 2,
        "the replacement's Native drain waited on the latched row ({parked_boots} boot(s))"
    );
    assert_eq!(
        state.as_deref(),
        Some("pending"),
        "the replacement was bound and pending when the later envelope was spooled"
    );
    assert!(
        wait_until(WAIT, || held(&home, 2, SESSION_STEP).exists()),
        "the replacement's barrier ended and its next step is held"
    );
    let input = read_json(&home.join("service-held-session-input-2.json"));
    let log = hook_log(&home);
    let held_state = admission_state(&daemon);
    release(&home, 2, SESSION_STEP);
    assert_eq!(
        input,
        json!({"excluded_session_ids": [], "recovery_safe": true}),
        "the replacement's barrier was complete and left no session out"
    );
    assert_eq!(
        held_state.as_deref(),
        Some("sealed"),
        "the barrier ran before the open"
    );
    for (id, envelope) in [(&latched, "latched"), (&before, "pre-bind")] {
        assert_eq!(
            phases(&log, id),
            vec![RECOVERY.to_owned()],
            "the barrier settled the {envelope} envelope once"
        );
    }
    assert_eq!(
        settlements(&log, &after),
        Vec::new(),
        "the barrier left the envelope from after the bind"
    );
    assert!(wait_open(&daemon), "the replacement opened");
    let mut first = None;
    let settled = wait_until(WAIT, || {
        first = settlements(&hook_log(&home), &after).into_iter().next();
        first.is_some()
    });
    assert!(settled, "the later envelope was settled after the open");
    let first = first.expect("the first settlement");
    assert!(
        a_later_periodic_pass(&home, &first),
        "a later periodic Native pass completed after the settlement"
    );
    let log = hook_log(&home);
    assert_eq!(
        phases(&log, &after),
        vec![PERIODIC.to_owned()],
        "the later envelope was settled exactly once, by the periodic drain"
    );
    assert_eq!(
        phases(&log, &before),
        vec![RECOVERY.to_owned()],
        "the pre-bind envelope was never settled again"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

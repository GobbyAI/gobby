//! RED 5070: an envelope whose live claim was refused as another CLI's carries that refusal on
//! its ledger marker, and the drain quarantines it without dispatching it.
//!
//! Named difference (python-differences row 102): Python replays such an envelope, and a replay
//! answered 403 is quarantined as `hook_machine_mismatch` (inbox.py:706). Here the reason is
//! `session_claimant_mismatch`. Every unrecorded 403 keeps `hook_machine_mismatch`
//! (`dispatch_answers_retain_or_quarantine`).

use sha2::{Digest, Sha256};

use super::*;

/// The claim refusal of a hook another CLI sent (session_claimant.py `SESSION_CLAIMANT_MISMATCH`).
const MISMATCH: &str = "session_claimant_mismatch";

/// Writes the marker of `id` as the live door leaves it after a claimant refusal: the processing
/// claim replaced by its refusal, with `refused` as the recorded code.
fn refusal_record(inbox: &Inbox, id: &str, refused: Value) {
    let record = json!({
        "envelope_id": id,
        "status": "refused",
        "refused": refused,
        "owner_token": "00000000-0000-4000-8000-00000000f501",
    });
    fs::write(
        marker_file(inbox, id),
        serde_json::to_vec(&record).expect("the record bytes"),
    )
    .expect("the refusal record");
}

/// The path of `id`'s ledger marker, its folder created.
fn marker_file(inbox: &Inbox, id: &str) -> PathBuf {
    let digest = Sha256::digest(id.as_bytes());
    let name: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let folder = inbox.path().join("processed");
    fs::create_dir_all(&folder).expect("the marker folder");
    folder.join(format!("{name}.json"))
}

/// R3 (FAIL at RED: the drain reads no record, so it dispatches the envelope). An envelope whose
/// live claim was refused as another CLI's is quarantined as `session_claimant_mismatch` with no
/// dispatch, and its marker is released once the file has moved. The next pass dispatches
/// nothing and leaves the one quarantined file. Control: another envelope of the same session,
/// with no record, is dispatched once in the same pass.
#[test]
fn a_recorded_claimant_mismatch_is_quarantined_without_dispatch() {
    let hub = hub().expect("DATABASE_URL names the isolated test hub");
    let runtime = runtime();
    let inbox = Inbox::new();
    let (refused, plain) = (residue_id("refused"), residue_id("plain"));
    let path = inbox.put(&refused, &hook(LOCAL));
    inbox.put(&plain, &hook(LOCAL));
    refusal_record(&inbox, &refused, json!(MISMATCH));

    let first = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );

    assert_eq!(
        first.dispatched,
        vec![plain],
        "only the unrecorded envelope runs"
    );
    assert!(!path.exists(), "the refused envelope left the inbox");
    assert_eq!(inbox.quarantined(), vec![MISMATCH]);
    assert_eq!(
        marker(&runtime, &inbox, &refused),
        None,
        "its marker is released"
    );

    let second = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );

    assert!(second.dispatched.is_empty(), "nothing is drained again");
    assert_eq!(inbox.quarantined(), vec![MISMATCH], "one quarantined file");
}

/// R7 (FAIL at RED: the drain dispatches the envelope). A refusal record that names no single
/// code still stops its envelope: it is quarantined as `session_claimant_mismatch` with no
/// dispatch.
#[test]
fn a_malformed_refusal_record_is_quarantined_without_dispatch() {
    let hub = hub().expect("DATABASE_URL names the isolated test hub");
    let runtime = runtime();
    for refused in [Value::Null, json!(42), json!([MISMATCH]), json!("")] {
        let inbox = Inbox::new();
        let id = residue_id("malformed");
        let path = inbox.put(&id, &hook(LOCAL));
        refusal_record(&inbox, &id, refused.clone());

        let pass = pass(
            &runtime,
            hub.pool.clone(),
            &inbox,
            Dispatches::default(),
            no_acks(),
        );

        assert!(pass.dispatched.is_empty(), "{refused}: no dispatch");
        assert!(!path.exists(), "{refused}: the envelope left the inbox");
        assert_eq!(inbox.quarantined(), vec![MISMATCH], "{refused}");
    }
}

/// RED 5070a D1 (FAIL at RED: the drain dispatches the envelope; C5). The refusal record is
/// released only after the quarantine move is durable. While the move fails, the envelope stays
/// in the inbox with its record and nothing runs; once the move succeeds, the record goes.
#[test]
fn a_refusal_record_outlives_a_failed_quarantine_move() {
    let hub = hub().expect("DATABASE_URL names the isolated test hub");
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("unmoved");
    let path = inbox.put(&id, &hook(LOCAL));
    refusal_record(&inbox, &id, json!(MISMATCH));
    let recorded = marker(&runtime, &inbox, &id);
    let blocker = inbox.path().join("quarantine");
    fs::write(&blocker, b"").expect("a file where the quarantine folder goes");

    let blocked = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );

    assert!(blocked.dispatched.is_empty(), "no dispatch");
    assert!(path.exists(), "the envelope stays in the inbox");
    assert_eq!(marker(&runtime, &inbox, &id), recorded, "the record stays");

    fs::remove_file(&blocker).expect("the quarantine folder can be made");
    let moved = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );

    assert!(moved.dispatched.is_empty(), "no dispatch");
    assert!(!path.exists(), "the envelope left the inbox");
    assert_eq!(inbox.quarantined(), vec![MISMATCH]);
    assert_eq!(
        marker(&runtime, &inbox, &id),
        None,
        "the record is released"
    );
}

/// RED 5070a D2 (PASS, guard; 23402 P2 (a), limit L3). A refused envelope whose marker holds
/// bytes that are not JSON reads as processed: the file is unlinked with no dispatch and no
/// quarantine. Outside corruption of a refusal record loses the envelope; it never runs.
#[test]
fn a_garbled_refusal_record_is_unlinked_without_dispatch() {
    let hub = hub().expect("DATABASE_URL names the isolated test hub");
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("garbled");
    let path = inbox.put(&id, &hook(LOCAL));
    fs::write(marker_file(&inbox, &id), b"{\"status\":\"refused\",").expect("garbled marker");

    let pass = pass(
        &runtime,
        hub.pool.clone(),
        &inbox,
        Dispatches::default(),
        no_acks(),
    );

    assert!(pass.dispatched.is_empty(), "no dispatch");
    assert!(!path.exists(), "the envelope is unlinked");
    assert!(inbox.quarantined().is_empty(), "nothing is quarantined");
}

/// RED 5070a D3 (PASS, guard; 23402 P2). A marker the drain cannot read fails the pass closed:
/// the pass returns its error, nothing is dispatched, and the envelope and marker stay as they
/// were.
#[test]
fn an_unreadable_marker_fails_the_pass_without_dispatch() {
    let hub = hub().expect("DATABASE_URL names the isolated test hub");
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("unreadable");
    let path = inbox.put(&id, &hook(LOCAL));
    let unreadable = marker_file(&inbox, &id);
    fs::create_dir(&unreadable).expect("a folder where the marker goes");
    let dispatch = Arc::new(Dispatches::default());
    let drain = HubInboxDrain::new(
        hub.pool.clone(),
        inbox.home(),
        inbox.path(),
        dispatch.clone(),
        no_acks(),
    );

    let result = runtime.block_on(drain.drain_once(HORIZON_MS));

    assert!(result.is_err(), "the pass fails: {result:?}");
    assert!(dispatch.calls.lock().unwrap().is_empty(), "no dispatch");
    assert!(path.exists(), "the envelope stays in the inbox");
    assert!(unreadable.is_dir(), "the marker is untouched");
    assert!(inbox.quarantined().is_empty(), "nothing is quarantined");
}

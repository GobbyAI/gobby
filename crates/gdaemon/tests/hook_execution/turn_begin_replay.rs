use super::{
    AdapterExecution, Delivery, EXTERNAL, EpochScope, HUB, Hub, PROJECT, Receipts, Recorder, Reply,
    SESSION, allow, asked, binding, connect_readwrite_without_grant, no_receipt, staged, staging,
    with_receipts,
};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};

const BEGIN_TIME: &str = "2026-12-19T12:00:00Z";
const OLDER_TIME: &str = "2026-12-19T11:59:59Z";
const NEWER_TIME: &str = "2026-12-19T12:00:01Z";

fn hub() -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    Ok(hub)
}

pub(super) fn seed_live_effects(hub: &Hub, status: &str, turn_state: &str) -> Result<()> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let session = super::uuid(SESSION)?;
    let entry_id = format!("session:{session}");
    admin.execute(
        "UPDATE sessions SET status = $2 WHERE id = $1",
        &[&session, &status],
    )?;
    let lifecycle = json!({"turn_lifecycle": {
        "generation": 4, "turn_state": turn_state, "provider_turn_key": null,
        "started_at": BEGIN_TIME, "outstanding_wait_tokens": [], "open_tools": [],
    }})
    .to_string();
    admin.execute(
        "INSERT INTO attention_states (entry_id, session_id, attention_id, payload, since)
         VALUES ($1, $2, $1, $3::text::jsonb, now())",
        &[&entry_id, &SESSION, &lifecycle],
    )?;
    for (index, state) in [(1, "prepared"), (2, "released")] {
        let receipt = uuid::Uuid::from_u128(index);
        let envelope = format!("effect-{index}");
        admin.execute(
            "INSERT INTO hook_receipt_effects
                 (receipt_id, original_envelope_id, current_envelope_id, session_id,
                  delivery_generation, state)
             VALUES ($1, $2, $2, $3, 1, $4)",
            &[&receipt, &envelope, &session, &state],
        )?;
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
pub(super) struct Snapshot {
    status: String,
    pub(super) lifecycle: Value,
    effects: Value,
}

pub(super) fn snapshot(hub: &Hub) -> Result<Snapshot> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let session = super::uuid(SESSION)?;
    let row = admin.query_one(
        "SELECT s.status,
                (a.payload->'turn_lifecycle')::text,
                (SELECT COALESCE(jsonb_agg(to_jsonb(e) ORDER BY e.receipt_id), '[]'::jsonb)::text
                 FROM hook_receipt_effects e WHERE e.session_id = s.id)
         FROM sessions s JOIN attention_states a ON a.session_id = s.id::text
         WHERE s.id = $1 AND a.entry_id = 'session:' || s.id::text",
        &[&session],
    )?;
    let lifecycle: String = row.get(1);
    let effects: String = row.get(2);
    Ok(Snapshot {
        status: row.get(0),
        lifecycle: serde_json::from_str(&lifecycle)?,
        effects: serde_json::from_str(&effects)?,
    })
}

fn submit(
    hub: &Hub,
    envelope: &str,
    enqueued_at: Option<&str>,
    detached_replay: bool,
    receipts: &std::sync::Arc<Receipts>,
) -> Result<()> {
    submit_with_rules(hub, envelope, enqueued_at, detached_replay, receipts, allow)
}

fn submit_with_rules(
    hub: &Hub,
    envelope: &str,
    enqueued_at: Option<&str>,
    detached_replay: bool,
    receipts: &std::sync::Arc<Receipts>,
    rules: Reply,
) -> Result<()> {
    let pass = Recorder::new(rules);
    let execution = binding(hub, with_receipts(&pass, receipts));
    let mut delivery = Delivery::claude(
        "user-prompt-submit",
        EpochScope::Local,
        json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "UserPromptSubmit",
            "prompt": "Same prompt text",
            "replayed": true,
            "_enqueued_at": OLDER_TIME,
        }),
    )
    .header(SESSION)
    .envelope(envelope)
    .admitted();
    delivery.replayed = detached_replay;
    delivery.envelope.enqueued_at = enqueued_at.map(str::to_owned);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime
        .block_on(execution.execute(delivery))
        .map_err(|error| anyhow!("admitted prompt failed: {error:?}"))?;
    Ok(())
}

fn assert_stale_replay(status: &str, turn_state: &str, enqueued_at: Option<&str>) -> Result<()> {
    let hub = hub()?;
    seed_live_effects(&hub, status, turn_state)?;
    let before = snapshot(&hub)?;
    let receipts = Receipts::new(no_receipt);

    submit(
        &hub,
        "n-1766160000000-prompt-replay",
        enqueued_at,
        true,
        &receipts,
    )?;

    let after = snapshot(&hub)?;
    assert_eq!(
        after.lifecycle["generation"], 4,
        "late replay opened a second turn"
    );
    assert_eq!(
        after, before,
        "late replay changed the live lifecycle or effect rows"
    );
    assert!(
        receipts.seen().is_empty(),
        "late replay attempted to prepare an effect receipt"
    );
    Ok(())
}

#[test]
fn keyless_late_begin_replay_preserves_turn_and_effects() -> Result<()> {
    assert_stale_replay("idle", "closed", Some(BEGIN_TIME))
}

#[test]
fn keyless_older_begin_replay_preserves_a_newer_turn() -> Result<()> {
    // The drain normally catches older envelopes. Exercise the admitted caller
    // after that read so the reducer still handles a turn advancing before the write.

    assert_stale_replay("active", "open", Some(OLDER_TIME))
}

#[test]
fn keyless_untimed_begin_replay_preserves_an_existing_turn() -> Result<()> {
    assert_stale_replay("active", "open", None)
}

#[test]
fn genuinely_new_keyless_begin_still_opens_a_turn() -> Result<()> {
    let hub = hub()?;
    let receipts = Receipts::new(no_receipt);
    submit(&hub, "n-1766160000000-prompt-first", None, false, &receipts)?;
    let first = snapshot(&hub)?;
    assert_eq!(first.lifecycle["generation"], 1);
    submit(&hub, "n-1766160000001-prompt-next", None, false, &receipts)?;
    let second = snapshot(&hub)?;
    assert_eq!(second.lifecycle["generation"], 2);
    assert_eq!(second.status, "active");
    assert_eq!(receipts.seen().len(), 2);
    Ok(())
}

#[test]
fn newer_keyless_begin_replay_can_open_the_next_turn() -> Result<()> {
    let hub = hub()?;
    seed_live_effects(&hub, "idle", "closed")?;
    let receipts = Receipts::new(no_receipt);
    submit(
        &hub,
        "n-1766160001000-prompt-newer",
        Some(NEWER_TIME),
        true,
        &receipts,
    )?;
    let after = snapshot(&hub)?;
    assert_eq!(after.lifecycle["generation"], 5);
    assert_eq!(after.status, "active");
    Ok(())
}

#[test]
fn stale_keyless_begin_replay_preserves_independent_rule_effects() -> Result<()> {
    const ENVELOPE: &str = "n-1766160000000-prompt-with-rule-effects";
    let hub = hub()?;
    seed_live_effects(&hub, "idle", "closed")?;
    let before = snapshot(&hub)?;
    let receipts = Receipts::new(no_receipt);

    submit_with_rules(&hub, ENVELOPE, Some(BEGIN_TIME), true, &receipts, staging)?;

    assert_eq!(snapshot(&hub)?, before);
    assert_eq!(
        receipts.seen(),
        vec![asked(
            SESSION,
            ENVELOPE,
            serde_json::to_value(staged())?,
            false
        )],
        "the stale prompt still settles its independent rule effects for the admitted session"
    );
    Ok(())
}

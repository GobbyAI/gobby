//! The issued registry's bounds: a delivery is refused past its window unless its settlement is
//! already running, and nothing is issued past [`CAPACITY`].

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use gobby_chat::lifecycle::{LifecycleError, PromptAcknowledgement};
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::{CAPACITY, Claim, Issued, Key, Outcome, RETENTION, State, claim, publish, record};

fn staged() -> Map<String, Value> {
    Map::from_iter([(
        "session_variables".to_owned(),
        json!({"synthetic_flag": "on"}),
    )])
}

fn receipt() -> PromptAcknowledgement {
    PromptAcknowledgement {
        session_id: Uuid::new_v4(),
        delivery_id: Uuid::new_v4(),
        staged: staged(),
        pending_message_ids: vec!["synthetic-message".to_owned()],
    }
}

fn key(receipt: &PromptAcknowledgement) -> Key {
    (receipt.session_id, receipt.delivery_id)
}

/// `receipt` as issued at `since`, in `state`.
fn issued(receipt: &PromptAcknowledgement, state: State, since: Instant) -> Issued {
    Issued {
        staged: receipt.staged.clone(),
        messages: receipt.pending_message_ids.clone(),
        payload: "{}".to_owned(),
        state,
        since,
    }
}

fn settling() -> (watch::Sender<Option<Outcome>>, State) {
    let (done, completion) = watch::channel(None);
    (done, State::Settling(completion))
}

/// On a quiet port nothing prunes, so the window holds at the settlement boundary itself: a
/// pending receipt presented at its window's end is refused and dropped, and one presented just
/// inside it starts its settlement.
#[test]
fn a_pending_receipt_past_its_window_is_refused_at_begin() -> Result<()> {
    let start = Instant::now();
    let late = receipt();
    let timely = receipt();
    let mut registry = HashMap::from([
        (key(&late), issued(&late, State::Pending, start)),
        (key(&timely), issued(&timely, State::Pending, start)),
    ]);

    let refused = claim(&mut registry, &late, start + RETENTION);
    assert!(
        matches!(refused, Err(LifecycleError::Unavailable)),
        "an expired receipt is refused"
    );
    assert!(
        !registry.contains_key(&key(&late)),
        "the expired delivery is dropped"
    );

    let admitted = claim(
        &mut registry,
        &timely,
        start + RETENTION - Duration::from_secs(1),
    );
    assert!(
        matches!(admitted, Ok(Claim::Start { .. })),
        "a receipt inside its window starts its settlement"
    );
    Ok(())
}

/// A settled receipt answers its replay only inside its window.
#[test]
fn a_settled_receipt_past_its_window_is_refused() -> Result<()> {
    let start = Instant::now();
    let settled = receipt();
    let mut registry = HashMap::from([(key(&settled), issued(&settled, State::Settled, start))]);

    assert!(matches!(
        claim(
            &mut registry,
            &settled,
            start + RETENTION - Duration::from_secs(1)
        ),
        Ok(Claim::Settled)
    ));
    assert!(matches!(
        claim(&mut registry, &settled, start + RETENTION),
        Err(LifecycleError::Unavailable)
    ));
    Ok(())
}

/// With every kept delivery settling, pruning frees nothing, so a new delivery is refused and
/// the registry stays at its cap.
#[test]
fn an_all_settling_registry_at_capacity_refuses_new_issuance() -> Result<()> {
    let start = Instant::now();
    let mut registry = HashMap::new();
    let mut held = Vec::with_capacity(CAPACITY);
    for _ in 0..CAPACITY {
        let each = receipt();
        let (done, state) = settling();
        held.push(done);
        registry.insert(key(&each), issued(&each, state, start));
    }

    let fresh = receipt();
    let recorded = record(
        &mut registry,
        key(&fresh),
        issued(&fresh, State::Pending, start),
        start + RETENTION,
    );
    assert!(!recorded, "no room under the cap: nothing is issued");
    assert_eq!(registry.len(), CAPACITY, "never past the cap");
    assert!(!registry.contains_key(&key(&fresh)));
    Ok(())
}

/// At the cap, the oldest delivery that is not settling makes room, and a settling one is kept.
#[test]
fn a_full_registry_drops_its_oldest_idle_delivery_to_issue() -> Result<()> {
    let start = Instant::now();
    let mut registry = HashMap::new();
    let oldest = receipt();
    registry.insert(key(&oldest), issued(&oldest, State::Pending, start));
    let running = receipt();
    let (_done, state) = settling();
    registry.insert(key(&running), issued(&running, state, start));
    for step in 2..CAPACITY {
        let each = receipt();
        let since = start + Duration::from_millis(u64::try_from(step)?);
        registry.insert(key(&each), issued(&each, State::Pending, since));
    }

    let fresh = receipt();
    let now = start + Duration::from_secs(1);
    assert!(record(
        &mut registry,
        key(&fresh),
        issued(&fresh, State::Pending, now),
        now,
    ));
    assert_eq!(registry.len(), CAPACITY);
    assert!(
        !registry.contains_key(&key(&oldest)),
        "the oldest idle delivery is dropped"
    );
    assert!(
        registry.contains_key(&key(&running)),
        "a settling delivery is kept"
    );
    Ok(())
}

/// A settlement that outlives the window is never pruned, a retry awaits it, and its outcome is
/// still published: the in-flight receipt settles.
#[test]
fn an_in_flight_settlement_past_its_window_still_settles() -> Result<()> {
    let start = Instant::now();
    let running = receipt();
    let (done, state) = settling();
    let mut registry = HashMap::from([(key(&running), issued(&running, state, start))]);
    let late = start + RETENTION + RETENTION;

    // Issuing another delivery prunes, and the settling one survives it.
    let other = receipt();
    assert!(record(
        &mut registry,
        key(&other),
        issued(&other, State::Pending, late),
        late,
    ));
    let Ok(Claim::Await(mut completion)) = claim(&mut registry, &running, late) else {
        return Err(anyhow!("a retry awaits the running settlement"));
    };

    publish(&mut registry, key(&running), Outcome::Committed, late);
    done.send(Some(Outcome::Committed))?;
    assert_eq!(*completion.borrow_and_update(), Some(Outcome::Committed));
    assert!(
        matches!(claim(&mut registry, &running, late), Ok(Claim::Settled)),
        "the receipt settled, and its replay answers Ok"
    );
    Ok(())
}

/// A failed settlement keeps the issued time: a receipt that started near its window's end and
/// rolled back is refused at that end, and one whose settlement outlived the window and then
/// failed is refused at once. Only a commit starts a fresh (replay) window.
#[test]
fn a_failed_settlement_keeps_the_issued_window() -> Result<()> {
    let start = Instant::now();
    let near = receipt();
    let aged = receipt();
    let mut registry = HashMap::from([
        (key(&near), issued(&near, State::Pending, start)),
        (key(&aged), issued(&aged, State::Pending, start)),
    ]);
    let almost = start + RETENTION - Duration::from_secs(1);

    for (receipt, outcome) in [(&near, Outcome::RolledBack), (&aged, Outcome::Refused)] {
        let Ok(Claim::Start { .. }) = claim(&mut registry, receipt, almost) else {
            return Err(anyhow!("a receipt inside its window starts its settlement"));
        };
        let ended = if outcome == Outcome::RolledBack {
            almost
        } else {
            start + RETENTION + RETENTION
        };
        publish(&mut registry, key(receipt), outcome, ended);
    }

    assert!(
        matches!(
            claim(&mut registry, &near, start + RETENTION),
            Err(LifecycleError::Unavailable)
        ),
        "a rollback does not extend the window"
    );
    assert!(
        matches!(
            claim(&mut registry, &aged, start + RETENTION + RETENTION),
            Err(LifecycleError::Unavailable)
        ),
        "a failure after the window leaves the receipt expired"
    );
    Ok(())
}

/// An unknown COMMIT outcome is terminal: the receipt is refused from then on, inside its
/// window, and never starts a second settlement.
#[test]
fn an_indeterminate_settlement_is_never_started_again() -> Result<()> {
    let start = Instant::now();
    let unknown = receipt();
    let (_done, state) = settling();
    let mut registry = HashMap::from([(key(&unknown), issued(&unknown, state, start))]);

    publish(&mut registry, key(&unknown), Outcome::Indeterminate, start);
    assert!(matches!(
        claim(&mut registry, &unknown, start),
        Err(LifecycleError::Unavailable)
    ));
    assert!(matches!(
        registry.get(&key(&unknown)).map(|delivery| &delivery.state),
        Some(State::Indeterminate)
    ));
    Ok(())
}

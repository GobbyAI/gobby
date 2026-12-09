use super::PendingMessageReservations;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn set(values: &[&str]) -> BTreeSet<String> {
    ids(values).into_iter().collect()
}

#[test]
fn pending_message_reservation_excludes_concurrent_readers_and_releases() {
    let reservations = PendingMessageReservations::default();
    let now = Instant::now();
    let first = reservations
        .reserve("session", &ids(&["a", "b"]), now)
        .unwrap();
    assert_eq!(first.message_ids, set(&["a", "b"]));
    let second = reservations
        .reserve("session", &ids(&["b", "c"]), now)
        .unwrap();
    assert_eq!(second.message_ids, set(&["c"]));
    reservations
        .release("session", &first, &ids(&["b"]))
        .unwrap();
    let third = reservations
        .reserve("session", &ids(&["a", "b", "c"]), now)
        .unwrap();
    assert_eq!(third.message_ids, set(&["b"]));
    let other = reservations
        .reserve("other-session", &ids(&["a"]), now)
        .unwrap();
    assert_eq!(other.message_ids, set(&["a"]));
}

#[test]
fn pending_message_reservation_expiry_fences_stale_release() {
    let reservations = PendingMessageReservations::default();
    let now = Instant::now();
    let old = reservations.reserve("session", &ids(&["a"]), now).unwrap();
    let after_expiry = now + Duration::from_secs(15);
    let renewed = reservations
        .reserve("session", &ids(&["a"]), after_expiry)
        .unwrap();
    assert_eq!(renewed.message_ids, set(&["a"]));
    assert_ne!(renewed.token, old.token);
    reservations.release("session", &old, &ids(&["a"])).unwrap();
    let competitor = reservations
        .reserve("session", &ids(&["a"]), after_expiry)
        .unwrap();
    assert!(competitor.message_ids.is_empty());
}

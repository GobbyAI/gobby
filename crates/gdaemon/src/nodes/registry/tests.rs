use chrono::{DateTime, Utc};

use crate::nodes::release_frames::{Refusal, RefusalReason};

use super::*;

#[tokio::test]
async fn registry_shares_the_release_target_within_one_hub() {
    let registry = Registry::default();
    let other_hub = Registry::default();
    let target = semver::Version::new(1, 2, 3);

    assert_eq!(registry.release_target_cache().current(), None);
    registry
        .release_target_cache()
        .refresh(async || Ok::<_, std::convert::Infallible>(Some(target.clone())))
        .await
        .unwrap();

    assert_eq!(registry.release_target_cache().current(), Some(target));
    assert_eq!(other_hub.release_target_cache().current(), None);
}

#[test]
fn refusal_tracks_the_machine_until_its_current_channel_is_live() {
    let registry = Registry::default();
    let machine = Uuid::new_v4();
    let other = Uuid::new_v4();
    let refusal = Refusal {
        reason: RefusalReason::NodeTooOld,
        hub_contract: 2,
        node_contract: Some(1),
        target_release: Some("1.2.3".to_owned()),
        message: "Update the node to 1.2.3.".to_owned(),
    };
    let at = DateTime::<Utc>::from_timestamp(1, 0).unwrap();
    registry.record_refusal(machine, refusal.clone(), "1.1.0".to_owned(), at);

    let status = registry.readiness(machine);
    assert!(!status.connected);
    let recorded = status.refusal.unwrap();
    assert_eq!(recorded.refusal, refusal);
    assert_eq!(recorded.node_version, "1.1.0");
    assert_eq!(recorded.at, at);
    assert!(registry.readiness(other).refusal.is_none());

    let (stale, _, _) = registry.register(machine);
    let (current, _, _) = registry.register(machine);
    assert!(!registry.mark_live(machine, stale));
    assert!(registry.readiness(machine).refusal.is_some());
    assert!(registry.mark_live(machine, current));
    assert!(registry.readiness(machine).connected);
    assert!(registry.readiness(machine).refusal.is_none());

    registry.record_refusal(machine, refusal, "1.1.0".to_owned(), at);
    registry.remove(machine, current);
    let disconnected = registry.readiness(machine);
    assert!(!disconnected.connected);
    assert!(disconnected.refusal.is_none());
}

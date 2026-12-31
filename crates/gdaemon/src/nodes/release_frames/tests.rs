use serde_json::json;

use super::{Contract, HubReleaseFrame, NodeContract, RefusalReason, admit};

const HUB: Contract<'_> = Contract {
    version: "1.2.3",
    contract: 4,
};

fn node(contract: Option<u64>) -> NodeContract<'static> {
    NodeContract {
        version: "1.3.0",
        contract,
        hostname: "test-node",
    }
}

#[test]
fn admits_matching_contracts_even_when_versions_differ() {
    assert!(admit(HUB, node(Some(4)), None).is_ok());
}

#[test]
fn describes_skew_in_both_directions_with_the_target() {
    let old_node = admit(HUB, node(Some(3)), Some("1.2.2")).unwrap_err();
    assert_eq!(old_node.reason, RefusalReason::NodeTooOld);
    assert!(old_node.message.contains("node gdaemon 1.3.0"));
    assert!(old_node.message.contains("hub gdaemon 1.2.3"));
    assert!(
        old_node
            .message
            .contains("moves to gdaemon 1.2.2 automatically")
    );

    let old_hub = admit(HUB, node(Some(5)), Some("1.2.2")).unwrap_err();
    assert_eq!(old_hub.reason, RefusalReason::HubTooOld);
    assert!(old_hub.message.contains("Upgrade the hub first"));
    assert!(old_hub.message.contains("moves down to gdaemon 1.2.2"));
    assert_eq!(old_hub.hub_contract, 4);
    assert_eq!(old_hub.node_contract, Some(5));
}

#[test]
fn legacy_hello_suggests_reinstall_and_an_unpublished_contract_suggests_publication() {
    let legacy = admit(HUB, node(None), None).unwrap_err();
    assert_eq!(legacy.reason, RefusalReason::NodeTooOld);
    assert_eq!(legacy.node_contract, None);
    assert!(legacy.message.contains("Re-run the node install command"));
    assert!(legacy.message.contains("test-node"));

    for contract in [3, 5] {
        let refusal = admit(HUB, node(Some(contract)), None).unwrap_err();
        assert_eq!(refusal.target_release, None);
        assert!(
            refusal
                .message
                .contains("No published gdaemon release speaks contract 4")
        );
    }
}

#[test]
fn refusal_encodes_the_flat_channel_frame() {
    let refusal = admit(HUB, node(Some(5)), Some("1.2.2")).unwrap_err();
    let frame = HubReleaseFrame::Refuse(refusal.clone());
    let encoded = serde_json::to_value(&frame).unwrap();
    assert_eq!(
        encoded,
        json!({
            "type": "refuse",
            "reason": "hub_too_old",
            "hub_contract": 4,
            "node_contract": 5,
            "target_release": "1.2.2",
            "message": refusal.message,
        })
    );
    assert_eq!(
        serde_json::from_value::<HubReleaseFrame>(encoded).unwrap(),
        frame
    );
}

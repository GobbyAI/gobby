//! Release negotiation frames and the node channel's compatibility rule.

use std::cmp::Ordering;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[cfg(test)]
mod tests;

/// An incompatible contract is refused before registering the node channel.
pub const REFUSAL_CLOSE_CODE: u16 = 4426;

#[derive(Clone, Copy, Debug)]
pub struct Contract<'a> {
    pub version: &'a str,
    pub contract: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct NodeContract<'a> {
    pub version: &'a str,
    pub contract: Option<u64>,
    pub hostname: &'a str,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    NodeTooOld,
    HubTooOld,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Refusal {
    pub reason: RefusalReason,
    pub hub_contract: u64,
    pub node_contract: Option<u64>,
    pub target_release: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubReleaseFrame {
    Ack {
        machine_id: Uuid,
        target_release: Option<String>,
    },
    Refuse(Refusal),
    Release {
        target_release: String,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeReleaseFrame {
    ReleaseStatus {
        staged: Option<String>,
        error: Option<String>,
    },
}

/// Admit only equal protocol contracts. A hello from before contract reporting
/// receives the legacy reinstall instruction.
pub fn admit(
    hub: Contract<'_>,
    node: NodeContract<'_>,
    target: Option<&str>,
) -> Result<(), Refusal> {
    let (reason, older) = match node.contract.cmp(&Some(hub.contract)) {
        Ordering::Equal => return Ok(()),
        Ordering::Less => (RefusalReason::NodeTooOld, "node"),
        Ordering::Greater => (RefusalReason::HubTooOld, "hub"),
    };
    let node_contract = node
        .contract
        .map_or_else(|| "unknown".to_owned(), |value| value.to_string());
    let guidance = refusal_guidance(hub, node, reason, target);
    let message = format!(
        "The {older} is older: node gdaemon {} (contract {node_contract}), hub gdaemon {} (contract {}). {guidance}",
        node.version.escape_debug(),
        hub.version.escape_debug(),
        hub.contract,
    );
    Err(Refusal {
        reason,
        hub_contract: hub.contract,
        node_contract: node.contract,
        target_release: target.map(str::to_owned),
        message,
    })
}

fn refusal_guidance(
    hub: Contract<'_>,
    node: NodeContract<'_>,
    reason: RefusalReason,
    target: Option<&str>,
) -> String {
    if node.contract.is_none() {
        return format!(
            "Re-run the node install command (docs/guides/node-setup.md) on {}.",
            node.hostname.escape_debug(),
        );
    }
    let unpublished = || {
        format!(
            "No published gdaemon release speaks contract {} yet; publish one (docs/guides/release-guide.md).",
            hub.contract,
        )
    };
    match (reason, target) {
        (RefusalReason::NodeTooOld, Some(target)) => {
            format!(
                "The node moves to gdaemon {} automatically.",
                target.escape_debug()
            )
        }
        (RefusalReason::HubTooOld, Some(target)) => format!(
            "Upgrade the hub first to keep this node on gdaemon {}; until then the node moves down to gdaemon {}.",
            node.version.escape_debug(),
            target.escape_debug(),
        ),
        (RefusalReason::NodeTooOld, None) => unpublished(),
        (RefusalReason::HubTooOld, None) => format!(
            "Upgrade the hub first to keep this node on gdaemon {}. {}",
            node.version.escape_debug(),
            unpublished(),
        ),
    }
}

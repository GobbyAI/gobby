//! Translate the node receiver's outcome without treating an uncertain reply as a refusal.

use serde_json::json;
use uuid::Uuid;

use super::{Outcome, refusal};
use crate::effects::{DeliveryStage, MachineEffects, RemoveOutcome, WorkspaceRemove};

pub(super) async fn remove(
    effects: &dyn MachineEffects,
    machine: Uuid,
    request: WorkspaceRemove,
) -> Option<Outcome> {
    match effects.workspace_remove(machine, request).await {
        Ok(RemoveOutcome::Removed) => None,
        Ok(RemoveOutcome::Dirty) => Some(Outcome::Refused(refusal("dirty"))),
        Ok(RemoveOutcome::Unmerged) => Some(Outcome::Refused(refusal("unmerged"))),
        Ok(RemoveOutcome::Busy) => Some(Outcome::Refused(refusal("workspace_busy"))),
        Err(err) => {
            let refused = err.stage == Some(DeliveryStage::None);
            let stage = err.stage.map(|stage| match stage {
                DeliveryStage::None => "none",
                DeliveryStage::Partial => "partial",
            });
            let error = if err.code == "node_offline" {
                "Target has no live channel"
            } else {
                err.code.as_str()
            };
            let reply = json!({"success":false,"error":error,"error_code":err.code,"stage":stage});
            Some(if refused {
                Outcome::Refused(reply)
            } else {
                Outcome::Incomplete(reply)
            })
        }
    }
}

//! Dormant broker admission for native hook frames.

use gobby_core::{admission::Confinement, hook_ledger::EpochScope};
use gobby_ingress::sessions::lookup::BoundSession;
use gobby_sessions::model::SessionRow;
use uuid::Uuid;

use super::{
    Batch, BroadcastBroker, Entry, FramePublisher, PublishRefused, Registration, Value, owned,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct HookObservationScope {
    project_id: Uuid,
    session_id: Uuid,
}

impl HookObservationScope {
    fn from_confinement(confinement: &Confinement) -> Option<Self> {
        Some(Self {
            project_id: Uuid::try_parse(&confinement.project_id).ok()?,
            session_id: Uuid::try_parse(confinement.session_id.as_deref()?).ok()?,
        })
    }

    fn from_admitted_row(
        scope: EpochScope,
        hub_machine: Uuid,
        binding: &BoundSession,
        row: &SessionRow,
    ) -> Option<Self> {
        let bound = binding.row();
        if scope != EpochScope::Local
            || row.machine_id != hub_machine
            || bound
                .machine_id
                .as_deref()
                .and_then(|machine| Uuid::try_parse(machine).ok())
                != Some(hub_machine)
            || Uuid::try_parse(&bound.id).ok() != Some(row.id)
        {
            return None;
        }
        Some(Self {
            project_id: row.project_id,
            session_id: row.id,
        })
    }
}

/// A hook publisher whose confined recipients can only match trusted row identities.
pub struct HookEventPublisher<'a> {
    broker: &'a BroadcastBroker,
    scope: Option<HookObservationScope>,
}

impl BroadcastBroker {
    /// Prepare a publisher for a hook. The owner supplies the admitted binding and persisted row.
    pub fn hook_event_publisher(
        &self,
        scope: EpochScope,
        hub_machine: Uuid,
        admission: Option<(&BoundSession, &SessionRow)>,
    ) -> HookEventPublisher<'_> {
        let scope = admission.and_then(|(binding, row)| {
            HookObservationScope::from_admitted_row(scope, hub_machine, binding, row)
        });
        HookEventPublisher {
            broker: self,
            scope,
        }
    }

    /// Admit hook observation for the verified cookie's exact project and session.
    pub fn subscribe_confined_hook_observation(
        &self,
        registration: &Registration,
        confinement: &Confinement,
    ) -> Result<(), PublishRefused> {
        let scope = HookObservationScope::from_confinement(confinement).ok_or(PublishRefused)?;
        let mut entries = self.entries();
        let entry = owned(&mut entries, registration)
            .filter(|entry| entry.confined)
            .ok_or(PublishRefused)?;
        entry.hook_observation = Some(scope);
        Ok(())
    }
}

impl FramePublisher for HookEventPublisher<'_> {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        if filter.get("type").and_then(Value::as_str) != Some("hook_event") {
            return Err(PublishRefused);
        }
        let batch = Batch::new(frames).map_err(|_| PublishRefused)?;
        self.broker
            .publish_selected(&batch, |entry| selects_hook(entry, self.scope, filter));
        Ok(())
    }
}

fn selects_hook(entry: &Entry, scope: Option<HookObservationScope>, filter: &Value) -> bool {
    if entry.confined {
        // Python's exact observer also receives nothing when payload is omitted.
        filter.get("session_id").and_then(Value::as_str).is_some()
            && scope.is_some()
            && entry.hook_observation == scope
    } else {
        entry.state.matches_broadcast(filter)
    }
}

#[cfg(test)]
mod tests;

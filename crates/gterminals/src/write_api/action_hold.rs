use super::{
    ADMIT_POLL, ActionGate, Admitted, Arc, Coordinator, HeldAction, HoldError, HoldToken, Instant,
    LeaseClaim, Ordering, Origin, Pending, PoisonError, QUEUE_MAX_AGE, Refusal, Route, Stage, Uuid,
    Value, encode_refusal, hold_refusal, json, lock, pump, refused, release_reserved,
};
use crate::repository::Terminal;
use tokio::runtime::Handle;

/// A failure to acquire, renew, or release terminal action custody.
#[derive(Debug, thiserror::Error)]
pub enum ActionHoldError {
    #[error("the write token was retired")]
    RetiredToken,
    #[error(transparent)]
    Gate(#[from] HoldError),
    #[error(transparent)]
    Refused(#[from] Refusal),
}

impl ActionHoldError {
    pub(super) fn into_reply(self) -> Value {
        match self {
            Self::RetiredToken => refused(Stage::None, "retired_token", self.to_string()),
            Self::Gate(error) => hold_refusal(error),
            Self::Refused(error) => encode_refusal(&error),
        }
    }
}

/// In-process custody on the route's per-terminal action gate.
pub struct ActionHold {
    route: Route,
    held: Option<HeldAction>,
    runtime: Handle,
}

impl ActionHold {
    pub(crate) async fn validate_verified(
        &self,
        coordinator: &Coordinator,
        terminal_id: Uuid,
    ) -> Result<(), ActionHoldError> {
        let held = self.held.as_ref().ok_or(HoldError::SupersededToken)?;
        if terminal_id != held.terminal_id
            || !std::ptr::eq(coordinator, self.route.shared.coordinator.as_ref())
        {
            return Err(Refusal::StaleLease.into());
        }
        self.route.validate_bound(held).await?;
        self.route.with_bound_gate(held, ActionGate::validate)
    }

    pub(crate) async fn validate_write(&self, terminal: &Terminal) -> Result<(), ActionHoldError> {
        let held = self.held.as_ref().ok_or(HoldError::SupersededToken)?;
        if terminal.id != held.terminal_id
            || terminal.attempt_generation != held.attempt_generation
            || terminal.host_epoch != held.host_epoch
        {
            return Err(Refusal::StaleLease.into());
        }
        self.route.validate_bound(held).await
    }

    // Call after validate_write and the final composer guard, without yielding.
    // Control and lease need no recheck here: the verified submit lease holds the
    // registry's per-terminal lock, which every control transition takes first.
    pub(crate) fn begin_verified(&self) -> Result<Admitted, ActionHoldError> {
        let held = self.held.as_ref().ok_or(HoldError::SupersededToken)?;
        let effect = self.route.with_bound_gate(held, ActionGate::begin)?;
        let shared = Arc::clone(&self.route.shared);
        shared.active.fetch_add(1, Ordering::SeqCst);
        Ok(Admitted {
            shared,
            terminal: held.terminal_id,
            effect: Some(effect),
        })
    }

    pub(crate) fn runtime(&self) -> &Handle {
        &self.runtime
    }

    /// Extend the idle hold under the original token and terminal binding.
    pub async fn renew(&self) -> Result<(), ActionHoldError> {
        let held = self.held.as_ref().ok_or(HoldError::SupersededToken)?;
        self.route.renew_bound(held, &held.token).await
    }

    /// End custody and let queued operations proceed.
    pub fn release(mut self) -> Result<(), ActionHoldError> {
        let held = self.held.take().ok_or(HoldError::SupersededToken)?;
        let _runtime = self.runtime.enter();
        self.route.release_bound(&held)
    }
}

impl Drop for ActionHold {
    fn drop(&mut self) {
        if let Some(held) = self.held.take() {
            let _runtime = self.runtime.enter();
            let _ = self.route.release_bound(&held);
        }
    }
}

impl Route {
    /// Acquire custody on the same gate the write route uses. The typed
    /// handle is owned by its caller and never enters the wire hold map. The
    /// route and handle must stay within the lifetime of the acquiring runtime.
    pub async fn acquire_action_hold(
        &self,
        terminal_id: Uuid,
        lease: Option<LeaseClaim>,
        authority: &Arc<str>,
    ) -> Result<ActionHold, ActionHoldError> {
        let runtime = Handle::current();
        let held = self.acquire_bound(terminal_id, lease, authority).await?;
        Ok(ActionHold {
            route: Route {
                token: self.token.clone(),
                shared: Arc::clone(&self.shared),
            },
            held: Some(held),
            runtime,
        })
    }

    pub(super) async fn validate_held(&self, held: &HeldAction) -> Result<(), ActionHoldError> {
        let coordinator = &self.shared.coordinator;
        let row = coordinator.require(held.terminal_id).await?;
        if row.attempt_generation != held.attempt_generation || row.host_epoch != held.host_epoch {
            return Err(HoldError::SupersededToken.into());
        }
        if coordinator.control(held.terminal_id).await != held.control {
            return Err(Refusal::StaleLease.into());
        }
        Ok(())
    }

    async fn renew_bound(
        &self,
        held: &HeldAction,
        token: &Arc<str>,
    ) -> Result<(), ActionHoldError> {
        if !Arc::ptr_eq(token, &held.token) {
            return Err(HoldError::SupersededToken.into());
        }
        self.validate_bound(held).await?;
        self.with_bound_gate(held, ActionGate::renew)
    }

    async fn validate_bound(&self, held: &HeldAction) -> Result<(), ActionHoldError> {
        if !self.token_is(&held.token) {
            return Err(HoldError::SupersededToken.into());
        }
        self.validate_held(held).await?;
        if let Some(lease) = held.lease {
            self.shared
                .coordinator
                .revalidate(held.terminal_id, Origin::Operator, Some(lease))
                .await?;
        }
        Ok(())
    }

    fn with_bound_gate<T>(
        &self,
        held: &HeldAction,
        apply: impl FnOnce(&mut ActionGate<Pending>, HoldToken, Instant) -> Result<T, HoldError>,
    ) -> Result<T, ActionHoldError> {
        // Serialize the gate operation with write-token rotation.
        let current = self
            .token
            .current
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if !current
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, &held.token))
        {
            return Err(HoldError::SupersededToken.into());
        }
        let mut gates = lock(&self.shared.gates);
        let gate = gates
            .get_mut(&held.terminal_id)
            .ok_or(HoldError::SupersededToken)?;
        Ok(apply(gate, held.hold, Instant::now())?)
    }

    async fn acquire_bound(
        &self,
        terminal: Uuid,
        lease: Option<LeaseClaim>,
        token: &Arc<str>,
    ) -> Result<HeldAction, ActionHoldError> {
        if !self.token_is(token) {
            return Err(ActionHoldError::RetiredToken);
        }
        let coordinator = &self.shared.coordinator;
        // Read before the lease is revalidated and before any wait, so the hold
        // never binds a control state newer than the lease it was checked under.
        let control = coordinator.control(terminal).await;
        if let Some(claim) = lease {
            coordinator
                .revalidate(terminal, Origin::Operator, Some(claim))
                .await?;
        }
        let row = coordinator.require(terminal).await?;
        // Unheld work in flight or queued, and an active hold, make acquire wait
        // for them to drain or lapse. An uncertain effect that only proof can
        // settle refuses at once.
        let deadline = Instant::now() + QUEUE_MAX_AGE;
        let hold = loop {
            // Every attempt revalidates the token, so a waiter whose token
            // retired during the wait takes no hold.
            if !self.token_is(token) {
                return Err(ActionHoldError::RetiredToken);
            }
            let taken = {
                let mut gates = lock(&self.shared.gates);
                let gate = gates.entry(terminal).or_default();
                gate.acquire(Instant::now())
                    .map_err(|error| (error, gate.uncertainty().is_none()))
            };
            match taken {
                Ok(hold) => break hold,
                Err((HoldError::Busy, true)) if Instant::now() < deadline => {
                    self.shared.busy_waits.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(ADMIT_POLL).await;
                    pump(&self.shared, terminal);
                }
                Err((error, _)) => return Err(error.into()),
            }
        };
        // The token may have retired around the grant. A hold it no longer
        // owns is released at once, so it never blocks the replacement's writes.
        if !self.token_is(token) {
            release_reserved(&self.shared, vec![(terminal, hold)]);
            return Err(ActionHoldError::RetiredToken);
        }
        Ok(HeldAction {
            terminal_id: terminal,
            lease,
            control,
            token: Arc::clone(token),
            attempt_generation: row.attempt_generation,
            host_epoch: row.host_epoch,
            hold,
        })
    }

    fn release_bound(&self, held: &HeldAction) -> Result<(), ActionHoldError> {
        let released = lock(&self.shared.gates)
            .get_mut(&held.terminal_id)
            .ok_or(HoldError::SupersededToken)
            .and_then(|gate| gate.release(held.hold, Instant::now()));
        pump(&self.shared, held.terminal_id);
        released?;
        if !self.token_is(&held.token) {
            return Err(HoldError::SupersededToken.into());
        }
        Ok(())
    }

    pub(super) async fn acquire(
        &self,
        terminal: Uuid,
        lease: Option<LeaseClaim>,
        token: &Arc<str>,
    ) -> Value {
        match self.acquire_bound(terminal, lease, token).await {
            Ok(held) => {
                let id = Uuid::new_v4();
                lock(&self.shared.holds).insert(id, held);
                json!({"status": "held", "hold": {"id": id}})
            }
            Err(error) => error.into_reply(),
        }
    }

    pub(super) async fn renew(&self, id: Uuid, token: &Arc<str>) -> Value {
        let held = lock(&self.shared.holds).get(&id).cloned();
        let Some(held) = held else {
            return hold_refusal(HoldError::SupersededToken);
        };
        match self.renew_bound(&held, token).await {
            Ok(()) => json!({"status": "renewed"}),
            Err(error) => error.into_reply(),
        }
    }

    pub(super) fn release(&self, id: Uuid) -> Value {
        let held = lock(&self.shared.holds).remove(&id);
        let Some(held) = held else {
            return hold_refusal(HoldError::SupersededToken);
        };
        match self.release_bound(&held) {
            Ok(()) => json!({"status": "released"}),
            Err(error) => error.into_reply(),
        }
    }
}

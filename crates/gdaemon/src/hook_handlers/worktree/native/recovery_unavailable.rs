//! The checkout recovery witness requires a held filesystem identity and durable publication.

use std::convert::Infallible;

use uuid::Uuid;

use super::{
    LocalScope, LocalWorktrees, Registry, launch_git, refusal, require_checkout_lock_provider,
};
use crate::hook_handlers::worktree::{
    CreateCheckout, Effect, Recovery, Stage, WitnessUpdate, WorktreeFailure,
};
use crate::nodes::agents::removal_lock::RemovalLock;

pub struct Stages {
    pub row: bool,
    pub setup: bool,
    pub pin: bool,
}

pub struct Recovering {
    unavailable: Infallible,
}

impl Recovering {
    pub fn stages(&self) -> Stages {
        match self.unavailable {}
    }

    pub fn prove(&self) -> Effect<()> {
        match self.unavailable {}
    }

    pub fn mark(&mut self, _stage: Stage) -> Effect<()> {
        match self.unavailable {}
    }

    pub fn setup_present(&self, _request: &CreateCheckout<'_>) -> bool {
        match self.unavailable {}
    }

    pub fn consume(self) -> Effect<()> {
        match self.unavailable {}
    }
}

impl LocalScope<'_> {
    pub(crate) fn create_witnessed_checkout(
        &self,
        request: &CreateCheckout<'_>,
        recovery: Option<&Recovery<'_>>,
        _lock: RemovalLock,
    ) -> Effect<()> {
        if recovery.is_some() {
            return Err(unavailable());
        }
        require_checkout_lock_provider()?;
        self.create_checkout_with(request, launch_git, |repo, reference| {
            Self::verify_created(repo, request, reference)
        })
    }
}

impl<R: Registry> LocalWorktrees<'_, R> {
    pub fn create_witnessed_checkout(
        &self,
        request: &CreateCheckout<'_>,
        recovery: Option<&Recovery<'_>>,
    ) -> Effect<()> {
        if recovery.is_some() {
            return Err(unavailable());
        }
        let lock = self.scope.lock_for_create(request)?;
        self.scope
            .create_witnessed_checkout(request, recovery, lock)
    }

    pub fn record_witness(
        &self,
        _request: &CreateCheckout<'_>,
        _recovery: &Recovery<'_>,
        _update: WitnessUpdate,
    ) -> Effect<()> {
        Err(unavailable())
    }

    pub fn open_recovery(
        &self,
        _request: &CreateCheckout<'_>,
        recovery: &Recovery<'_>,
    ) -> Effect<Option<Recovering>> {
        if !recovery.detached_replay || self.scope.owner.session.is_none() {
            return Ok(None);
        }
        Err(unavailable())
    }

    pub fn adopt(&self, held: &Recovering, _request: &CreateCheckout<'_>) -> Effect<Uuid> {
        match held.unavailable {}
    }
}

fn unavailable() -> WorktreeFailure {
    refusal("Checkout recovery witnesses are unavailable on this platform")
}

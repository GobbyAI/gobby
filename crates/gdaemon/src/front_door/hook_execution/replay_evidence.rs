//! Delivery facts supplied by the admitted door, independent of the translated event.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_agents::turn::KeylessBeginReplay;
use gobby_codeindex::jobs::trigger::EditTrigger;
use gobby_core::admission::VerifiedSocketPeer;
use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::{
    adapters::{agy::start_clears_help_deferral, parse_enqueued_at},
    envelope::EnvelopeKey,
    pipeline::{
        DispatchError,
        compaction::HookRoute,
        receipt::{AgyTurnBudget, ReceiptRequest},
    },
    sessions::cli_claim::ProvenCli,
};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_workflows::{
    engine::{driver::DriverError, receipt_effects::StagedEffects},
    event::HookResponse,
};
use serde_json::json;
use uuid::Uuid;

use super::lanes::ClearScan;
use super::session_claim::ProvenClaim;
use super::steps::Translator;
use crate::codex_thread_seat::ThreadSeat;

/// The kernel-verified socket peer of a delivery, and the CLI its claim proved to own the
/// session it names. Neither is ever read from the payload.
#[derive(Clone, Default)]
pub(in crate::front_door::hook_execution) struct DeliveryCaller {
    pub peer: Option<VerifiedSocketPeer>,
    pub claim: Option<ProvenCli>,
    pub cli_launch_run: Option<AdmittedLaunchRun>,
    pub launch_run: Option<AdmittedLaunchRun>,
    /// The claim brought the session back.
    pub revived: bool,
    /// What the claim decided about the TUI of a thread on a shared Codex host.
    pub seat: Option<ThreadSeat>,
    /// The process capture that decision may rest on.
    pub scan: ClearScan,
}

#[derive(Clone)]
pub(in crate::front_door::hook_execution) struct AdmittedLaunchRun {
    pub run: Uuid,
    pub session: Uuid,
    pub machine: Uuid,
    pub project: Uuid,
    pub source: String,
}

impl AdmittedLaunchRun {
    pub(in crate::front_door::hook_execution) fn matches_row(
        &self,
        row: &gobby_sessions::model::SessionRow,
    ) -> bool {
        row.agent_run_id == Some(self.run)
            && row.id == self.session
            && row.machine_id == self.machine
            && row.project_id == self.project
            && row.source == self.source
    }
}

impl DeliveryCaller {
    pub(in crate::front_door::hook_execution) fn matches_launch_start(
        &self,
        row: &gobby_sessions::model::SessionRow,
        bound: Option<Uuid>,
    ) -> bool {
        if self.launch_run.is_some() {
            return bound == Some(row.id);
        }
        self.cli_launch_run
            .as_ref()
            .is_some_and(|claim| claim.matches_row(row))
    }

    pub(super) fn new(
        peer: Option<VerifiedSocketPeer>,
        proven: Option<&ProvenClaim>,
        seat: Option<ThreadSeat>,
        scan: ClearScan,
    ) -> Self {
        Self {
            peer,
            claim: proven.and_then(ProvenClaim::owner),
            cli_launch_run: None,
            launch_run: None,
            revived: proven.is_some_and(ProvenClaim::revived),
            seat,
            scan,
        }
    }
}

pub(in crate::front_door::hook_execution) struct AdmittedHookDelivery {
    pub(super) route: HookRoute,
    spool_key: Option<EnvelopeKey>,
    detached_replay: bool,
    replay: KeylessBeginReplay,
    caller: DeliveryCaller,
    receipt_id: Option<String>,
    pub(super) mutation_scope: Option<(Uuid, HookMutationScope)>,
    pub(super) edit_trigger: Option<Arc<EditTrigger>>,
}

impl AdmittedHookDelivery {
    /// An in-process delivery of a chat host: no spool key and never a detached replay, so no
    /// begin is skipped. No kernel proved a caller and no receipt addresses it.
    pub(super) fn in_process() -> Self {
        Self {
            route: HookRoute::Chat,
            spool_key: None,
            detached_replay: false,
            replay: KeylessBeginReplay { enqueued_at: None },
            caller: DeliveryCaller::default(),
            receipt_id: None,
            mutation_scope: None,
            edit_trigger: None,
        }
    }

    pub(super) fn project(adapter: &Translator, detached_replay: bool) -> (Self, Option<String>) {
        let delivery = adapter.delivery();
        let mut provenance = Self {
            route: HookRoute::Terminal,
            spool_key: delivery.key,
            detached_replay,
            replay: KeylessBeginReplay {
                enqueued_at: delivery
                    .enqueued_at
                    .as_deref()
                    .and_then(parse_enqueued_at)
                    .map(|time| time.to_utc()),
            },
            caller: adapter.caller.clone(),
            receipt_id: None,
            mutation_scope: None,
            edit_trigger: None,
        };
        // Receipts address the live decision when present, while replay consumers always
        // receive the canonical spool key. No receipt ID was projected for a non-object body.
        let receipt_id = if !delivery.input_data.is_object() {
            None
        } else if adapter
            .live_decision_id
            .as_ref()
            .is_some_and(|id| !id.is_empty())
        {
            delivery.input_data["source_event_id"]
                .as_str()
                .map(str::to_owned)
        } else {
            provenance.spool_key().map(|key| key.as_str().to_owned())
        };
        provenance.receipt_id.clone_from(&receipt_id);
        (provenance, receipt_id)
    }

    pub(in crate::front_door::hook_execution) fn spool_key(&self) -> Option<&EnvelopeKey> {
        self.spool_key.as_ref()
    }

    pub(in crate::front_door::hook_execution) fn caller(&self) -> &DeliveryCaller {
        &self.caller
    }

    pub(in crate::front_door::hook_execution) fn live_prompt_occurrence(
        &self,
    ) -> Option<DateTime<Utc>> {
        if self.detached_replay || self.route != HookRoute::Terminal || self.caller.peer.is_none() {
            return None;
        }
        self.replay.enqueued_at.filter(|time| *time <= Utc::now())
    }

    /// The id the delivery's receipt goes under, when it has one.
    pub(in crate::front_door::hook_execution) fn receipt_id(&self) -> Option<&str> {
        self.receipt_id.as_deref()
    }

    pub(in crate::front_door::hook_execution) fn is_detached_replay(&self) -> bool {
        self.detached_replay
    }

    pub(in crate::front_door::hook_execution) fn turn_replay(&self) -> Option<KeylessBeginReplay> {
        self.is_detached_replay().then_some(self.replay)
    }
}

/// The session a delivery's one receipt goes to: its live pass's, or that of the deferred start
/// that ended the delivery before it (hook_manager.py:484-506). Two sessions in one delivery, or
/// startup effects no receipt would carry, refuse it, so nothing staged is dropped.
pub(super) fn receipt_session(
    live: Option<Uuid>,
    start: Option<Uuid>,
    carried: &StagedEffects,
) -> Result<Option<Uuid>, DispatchError> {
    let session = match (live, start) {
        (Some(live), Some(start)) if live != start => None,
        (live, start) => Some(live.or(start)),
    };
    match session {
        Some(None) if *carried != StagedEffects::default() => None,
        session => session,
    }
    .ok_or(DispatchError::Rule(DriverError::SeamUnavailable))
}

/// AGY's paired start carries independent effects into the original delivery's receipt.
pub(super) fn carry_paired_start(
    live_session: Option<Uuid>,
    start_session: Option<Uuid>,
    start: &HookResponse,
    mut start_effects: StagedEffects,
    live_effects: &mut StagedEffects,
) -> Result<Option<Uuid>, DispatchError> {
    if start_session.is_some() && start_clears_help_deferral(start) {
        // agy.py:178-187: clear the help deferral with the receipt.
        start_effects = start_effects.merge(&StagedEffects {
            session_variables: Some(json!({"_help_deferred_activation": false})),
            ..StagedEffects::default()
        });
    }
    let owner = receipt_session(live_session, start_session, &start_effects)?;
    if start_effects == StagedEffects::default() {
        return Ok(live_session);
    }
    *live_effects = start_effects.merge(live_effects);
    Ok(owner)
}

pub(super) fn receipt_request<'a>(
    scope: EpochScope,
    ids: Option<(&'a str, &'a str)>,
    agy_turn_budget: Option<AgyTurnBudget>,
    staged_effects: &'a StagedEffects,
    tool_decision: bool,
    skipped_begin: bool,
    finished_start: Option<&'a str>,
) -> Option<ReceiptRequest<'a>> {
    let (session_id, envelope_id) = ids?;
    if skipped_begin && *staged_effects == StagedEffects::default() {
        return None;
    }
    Some(ReceiptRequest {
        scope,
        session_id,
        envelope_id,
        agy_turn_budget,
        staged_effects,
        skip_empty_receipt: tool_decision,
        finished_start,
    })
}

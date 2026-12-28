//! The door's session end: the ended row within the admitted machine and project, and the run
//! its event names, over the end lane's services.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use gobby_agents::runs::completion::CompletionDelivery;
use gobby_agents::runs::store::HubRuns;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_ingress::sessions::lookup::BoundSession;
use gobby_ingress::sessions::managed::{ManagedIdentity, admit_session_end_run};
use gobby_sessions::status_sink_from;
use gobby_workflows::event::{HookEvent, HookResponse, SessionSource};
use uuid::Uuid;

use super::{DoorHandlers, unbound, wake_binding};
use crate::front_door::hook_execution::answer::bound_session;
use crate::front_door::hook_execution::lanes::LaneHandles;
use crate::hook_handlers::composer::end_ports::{
    EndDecision, EndDecisionError, EndRun, EndServices, NativeEnd,
};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::session_end::{
    SessionEndBinding, SessionEndStep, SessionEndTerminal, session_end,
};
use crate::hook_resume_finalize::ManagedResumeOwner;
use crate::hook_session_end::{OwnerSessionEndReleases, SessionEndScope};
use crate::nodes::agents::sandbox::reaper::SandboxReaper;

mod durable;

/// The lane's end services, with the run admitted from this delivery's event.
struct DoorEnd<'d> {
    lane: &'d (dyn EndServices + Send + Sync),
    handles: &'d LaneHandles,
    delivery: Option<&'d dyn CompletionDelivery>,
    event: &'d HookEvent,
    session: Option<&'d BoundSession>,
    run_id: Option<&'d str>,
    sandbox: &'d SandboxReaper,
    admissions: &'d crate::hook_session_end::durable::Admissions,
    releases: OnceLock<OwnerSessionEndReleases<'d>>,
}

impl EndServices for DoorEnd<'_> {
    fn apply<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        step: SessionEndStep<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        self.lane.apply(owner, step)
    }

    fn attested_turns<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<u32, HandlerError>> {
        self.lane.attested_turns(owner)
    }

    fn workflow_cleanup_available(&self) -> Result<bool, HandlerError> {
        self.lane.workflow_cleanup_available()
    }

    fn wait_cutoff(&self) -> Option<Instant> {
        self.lane.wait_cutoff()
    }

    fn release_speech(&self, session: Uuid) {
        self.lane.release_speech(session);
    }

    fn live_terminal<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<SessionEndTerminal>, HandlerError>> {
        self.lane.live_terminal(owner)
    }

    /// The preparation's own gate, read again: the event's run must be the bound row's.
    fn admit_run<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<EndRun<'a>>, HandlerError>> {
        Box::pin(async move {
            let delivery = self
                .delivery
                .ok_or_else(|| unbound("the completion delivery"))?;
            let identity = self
                .session
                .zip(self.run_id)
                .map(|(session, expected_run_id)| ManagedIdentity {
                    session,
                    expected_run_id,
                });
            let pool = &self.handles.pool;
            let runs = ManagedResumeOwner::new(pool, &HubRuns, &self.handles.worker_ops);
            let Some(admission) = admit_session_end_run(self.event, identity, &runs)
                .await
                .map_err(|_| unbound("the ended run"))?
            else {
                return Ok(None);
            };
            let releases = self.releases.get_or_init(|| {
                let scope = SessionEndScope {
                    machine_id: owner.scope.machine_id,
                    project_id: owner.scope.project_id,
                };
                OwnerSessionEndReleases::new(pool, scope, &admission, self.sandbox)
            });
            Ok(Some(EndRun {
                admission,
                delivery,
                releases,
            }))
        })
    }

    fn decision<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        run_id: Uuid,
        attested_turns: Option<u32>,
    ) -> BoxFut<'a, Result<EndDecision, EndDecisionError>> {
        self.lane.decision(owner, run_id, attested_turns)
    }
}

impl DoorHandlers<'_> {
    /// Preparation has already skipped a native child, a live CLI, and a stale or ambiguous run.
    pub(super) async fn session_end(
        &self,
        event: &mut HookEvent,
    ) -> Result<HookResponse, HandlerError> {
        let handles = &self.lanes.handles;
        let machine = match self.scope {
            EpochScope::Local => handles.hub,
            EpochScope::Remote(machine) => machine,
        };
        let row = self.row().filter(|row| {
            let admitted = row.machine_id == machine && row.project_id == self.project;
            if !admitted {
                tracing::warn!(session = %row.id, "SessionEnd is outside the admitted scope");
            }
            admitted
        });
        let binding = row.and_then(|row| {
            let binding = SessionEndBinding {
                session_id: row.id,
                source: SessionSource::from_wire(&row.source)?,
                session_type: row.session_type.clone(),
                previous_status: row.status.clone(),
                native_child: false,
                live_cli: false,
                hub_local: row.machine_id == handles.hub,
                spawned: row.agent_run_id.is_some()
                    || row.agent_depth.is_some_and(|depth| depth > 0),
                has_admitted_run: row.agent_run_id.is_some(),
            };
            Some((wake_binding(row), binding))
        });
        let run_id = row.and_then(|row| row.agent_run_id.map(|id| id.to_string()));
        let session = bound_session(self.scope, handles.hub, row, event);
        let ended = event.clone();
        let environment: BTreeMap<String, String> = std::env::vars().collect();
        let sandbox = SandboxReaper::new(handles.home.clone(), &environment);
        let services = DoorEnd {
            lane: self.lanes.end_services(),
            handles,
            delivery: self.completion,
            event: &ended,
            session: session.as_ref(),
            run_id: run_id.as_deref(),
            sandbox: &sandbox,
            admissions: &self.lanes.end_admissions,
            releases: OnceLock::new(),
        };
        let status = status_sink_from(
            Arc::clone(&handles.publisher),
            Some(Arc::clone(&handles.status)),
            Some(Arc::clone(&handles.activity)),
        );
        let owners = binding
            .as_ref()
            .map(|(owner, _)| self.lanes.tool_attribution(owner.scope));
        let ports = NativeEnd {
            pool: &handles.pool,
            status: &status,
            processor: self
                .lanes
                .processor()
                .ok_or_else(|| unbound("the session processor"))?,
            services: &services,
            receipts: owners.as_ref().map(|owners| &owners.receipts),
            binding,
        };
        let replay_key = crate::front_door::hook_execution::replay::replay_spool_key();
        let live_key = self.delivery.spool_key().map(|key| key.as_str());
        if let Some(response) =
            durable::end(&ports, &services, event, replay_key.as_deref(), live_key).await?
        {
            return Ok(response);
        }
        session_end(event, &ports).await
    }
}

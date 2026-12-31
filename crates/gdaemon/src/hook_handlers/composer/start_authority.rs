use std::path::Path;

use gobby_core::{
    admission::VerifiedSocketPeer, hook_ledger::EpochScope, postgres_pool::Pool,
    route_family::BoxFut,
};
use gobby_ingress::{
    seams::HandlerError,
    sessions::{
        cli_claim::{ProvenCli, create_time_matches},
        coordinator::StartupRegistration,
        seat_search::{Seat, SeatProcess},
        verified_identity::VerifiedSession,
    },
};
use gobby_sessions::hook_rows::{
    HookLaunchBinding, HookLaunchRowKind, HookMutationScope, HookRows,
};
use gobby_workflows::event::{HookEvent, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    codex_thread_seat::is_running,
    hook_clear_seat::{ClearSeatOutcome, ClearSeatRequest, ClearSeatWitness, HubClearSeat},
    hook_handlers::session_start::{
        admission::{
            ClearSeat, StartRow, StartRowKind, StartTerminal,
            native::{LaunchBinding, StartAuthority},
        },
        terminal_owner::LocalCliProof,
    },
    hook_process_liveness::SystemLiveness,
};

/// Terminal and clear state supplied by the admitted caller and the native seat owner.
pub struct NativeStartAuthority<'a> {
    machine: Uuid,
    project: Uuid,
    verified_session: Option<VerifiedSession>,
    cli: Option<LocalCliProof>,
    /// The process the start records: the CLI, or the proven TUI of a shared host's thread.
    seat: Option<Seat>,
    clear: Option<(String, ClearSeatOutcome)>,
    pub owner_context: &'a Map<String, Value>,
}

pub struct LocalStartCaller<'a> {
    pub peer: &'a VerifiedSocketPeer,
    pub claim: Option<ProvenCli>,
    /// The Codex TUI the claim proved for a thread on a shared host, which has no CLI of its own.
    pub seat: Option<Seat>,
    pub source: SessionSource,
    pub external_id: &'a str,
    /// A resume-mode start, which may also prove a row whose CLI ended.
    pub resume: bool,
}

pub struct ClearStartLookup<'a> {
    pub owner: &'a HubClearSeat<'a>,
    pub marks: &'a dyn StartupRegistration,
    pub processes: &'a [SeatProcess<'a>],
    pub rollout_path: &'a Path,
    pub cwd: &'a Path,
}

impl<'a> NativeStartAuthority<'a> {
    pub fn project(machine: Uuid, project: Uuid, owner_context: &'a Map<String, Value>) -> Self {
        Self {
            machine,
            project,
            verified_session: None,
            cli: None,
            seat: None,
            clear: None,
            owner_context,
        }
    }

    pub(crate) fn with_held_seat(mut self, seat: Seat) -> Result<Self, HandlerError> {
        if !is_running(seat) {
            return Err(HandlerError::Ingress {
                reason: "Held compact start no longer has its verified caller".into(),
            });
        }
        self.seat = Some(seat);
        Ok(self)
    }

    /// Only the fresh verified local CLI route can supply terminal process authority. A proven
    /// TUI of a shared host's thread supplies its process identity alone, and no pane.
    pub async fn prove_local_cli(
        mut self,
        pool: &Pool,
        caller: LocalStartCaller<'_>,
        clear: Option<ClearStartLookup<'_>>,
    ) -> Result<Self, HandlerError> {
        let external_id = caller.external_id.trim();
        self.cli = LocalCliProof::from_verified_peer(caller.peer).await;
        let (seat, witness) = if let Some(cli) = &self.cli {
            let seat = Seat {
                pid: cli.pid,
                create_time: cli.birth.created_at,
            };
            (seat, ClearSeatWitness::Caller(seat))
        } else if let Some(seat) = caller.seat.filter(|seat| is_running(*seat)) {
            (seat, ClearSeatWitness::SharedHost(seat))
        } else {
            return Ok(self);
        };
        self.seat = Some(seat);
        if let Some(claim) = caller.claim.filter(|claim| {
            self.cli.is_some()
                && claim.cli_pid() == seat.pid
                && create_time_matches(seat.create_time, claim.create_time())
        }) {
            let verified = if caller.resume {
                VerifiedSession::from_cli_resume(
                    pool,
                    self.machine,
                    self.project,
                    caller.source,
                    external_id,
                    claim,
                    &SystemLiveness,
                )
                .await
            } else {
                VerifiedSession::from_cli_claim(
                    pool,
                    self.machine,
                    caller.source,
                    external_id,
                    claim,
                )
                .await
            };
            self.verified_session = verified
                .map_err(|_| authority_unavailable())?
                .filter(|session| session.project_id() == self.project);
        }
        if let Some(clear) = clear.filter(|_| caller.source == SessionSource::Codex) {
            let outcome = clear
                .owner
                .resolve(
                    ClearSeatRequest {
                        scope: EpochScope::Local,
                        machine_id: self.machine,
                        source: caller.source,
                        thread_id: external_id,
                        rollout_path: Some(clear.rollout_path),
                        cwd: Some(clear.cwd),
                        witness: Some(witness),
                        reported_predecessor: None,
                    },
                    clear.marks,
                    clear.processes,
                )
                .await
                .map_err(|_| authority_unavailable())?;
            self.clear = Some((external_id.to_owned(), outcome));
        }
        Ok(self)
    }

    /// Whether no predecessor, and no headless thread, is proved for a clear.
    pub fn clear_pending(&self) -> bool {
        matches!(self.clear, None | Some((_, ClearSeatOutcome::Pending)))
    }
    pub fn verified_session(&self) -> Option<&VerifiedSession> {
        self.verified_session.as_ref()
    }
    pub fn cli(&self) -> Option<LocalCliProof> {
        self.cli.clone()
    }
}

impl StartAuthority for NativeStartAuthority<'_> {
    fn search_clear_seat<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ClearSeat, HandlerError>> {
        Box::pin(async move {
            let mut result = ClearSeat::default();
            if event.source != SessionSource::Codex {
                return Ok(result);
            }
            let outcome = self
                .clear
                .as_ref()
                .filter(|(thread, _)| thread == event.session_id.trim())
                .map(|(_, outcome)| outcome);
            match outcome {
                Some(ClearSeatOutcome::Verified { predecessor, .. }) => {
                    result.thread_id = Some(event.session_id.trim().to_owned());
                    result.owner = Some(*predecessor);
                    result.origin = Some("codex-tui".into());
                }
                Some(ClearSeatOutcome::Headless { originator }) => {
                    result.thread_id = Some(event.session_id.trim().to_owned());
                    result.origin = Some(originator.clone());
                }
                Some(ClearSeatOutcome::Pending) | None => {}
            }
            Ok(result)
        })
    }

    fn enrich_terminal<'a>(
        &'a self,
        event: &'a HookEvent,
        clear: Option<&'a ClearSeat>,
    ) -> BoxFut<'a, StartTerminal> {
        Box::pin(async move {
            let mut context = self.owner_context.clone();
            context.remove("gobby_session_id");
            if let Some(seat) = self.seat {
                context.insert("parent_pid".into(), json!(seat.pid));
                context.insert("parent_create_time".into(), json!(seat.create_time));
            } else {
                context.remove("parent_pid");
                context.remove("parent_create_time");
            }
            let verified_owner = if let Some(clear) = clear {
                clear.owner
            } else {
                self.verified_session
                    .as_ref()
                    .filter(|proof| {
                        proof.hub_machine() == self.machine
                            && proof.project_id() == self.project
                            && proof.source() == event.source
                            && proof.external_id() == event.session_id.trim()
                    })
                    .map(VerifiedSession::session_id)
            };
            StartTerminal {
                context,
                verified_owner,
            }
        })
    }
}

impl LaunchBinding for HookRows<'_> {
    fn bind_launch<'a>(
        &'a self,
        row: &'a StartRow,
        observed_external_id: &'a str,
    ) -> BoxFut<'a, Result<bool, gobby_core::domain_error::DomainError>> {
        Box::pin(self.bind_launch(HookLaunchBinding {
            session_id: row.id,
            scope: HookMutationScope {
                machine_id: row.machine_id,
                project_id: row.project_id,
            },
            source: row.source.as_str(),
            kind: match row.kind {
                StartRowKind::Terminal => HookLaunchRowKind::Terminal,
                StartRowKind::WebChat => HookLaunchRowKind::WebChat,
            },
            expected_external_id: &row.external_id,
            observed_external_id,
        }))
    }
}

fn authority_unavailable() -> HandlerError {
    HandlerError::SeamUnavailable {
        message: "SessionStart authority unavailable".into(),
    }
}

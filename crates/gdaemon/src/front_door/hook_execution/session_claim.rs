//! Who may act for a hook's session: the claim an API-key caller must prove before any rule
//! runs, its settlement once the hook has run, and the session a run's credential speaks for
//! (Python's `routes/mcp/session_claim.py` and `hooks.py:97-127`).

use std::path::Path;

use gobby_core::admission::{AgentClaims, PeerClaimant, VerifiedSocketPeer};
use gobby_core::capability_signing_key::read_capability_signing_key;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::session_credential::SessionCredential;
use gobby_core::session_lineage::current_run_session_id;
use gobby_ingress::adapter_execution::AdapterExecutionError;
use gobby_ingress::encodes_denial;
use gobby_ingress::envelope::Envelope;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::sessions::claim_hook::{ClaimHookInput, ClaimPorts, claim_hook};
use gobby_ingress::sessions::cli_claim::{
    ClaimDecision, ClaimRefusal, Claimant, ProvenCli, SessionRevival, StartupPin,
};
use gobby_ingress::sessions::credential_settlement::{
    is_session_end_hook, is_session_start_hook, settle_claim,
};
use gobby_sessions::hook_rows::HookRows;
use gobby_workflows::event::SessionSource;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::unavailable;
use crate::codex_thread_credential::SessionCredentialStore;
use crate::codex_thread_hosts::{ThreadHost, ThreadHosts};
use crate::hook_cli_claim_store::HookCliClaimStore;
use crate::hook_inbox_drain::{PROVIDER_SESSION_KEYS, provider_session_id};
use crate::hook_process_liveness::SystemLiveness;

/// The `terminal_context` fields that name a hook's owner process.
const OWNER_FIELDS: [&str; 3] = ["parent_pid", "parent_create_time", "parent_name"];

/// What the front door verified about the caller of one delivery.
pub(super) struct HookCaller<'a> {
    pub scope: EpochScope,
    /// The machine of the caller's API key; without one a hook claims nothing.
    pub key_machine: Option<&'a str>,
    /// The agent-run header arrived with a value.
    pub agent_run: bool,
    /// The front door verified the agent run this delivery acts for.
    pub verified_run: bool,
    /// The delivery names a session by header.
    pub names_session: bool,
    pub peer: Option<&'a VerifiedSocketPeer>,
}

/// A proven CLI's claim, settled once its hook has run.
pub(super) struct ProvenClaim {
    machine: String,
    source: String,
    hook_type: String,
    external_id: String,
    owner: ProvenCli,
}

/// No revival is bound: an expired row stays expired.
struct UnboundRevival;

impl SessionRevival for UnboundRevival {
    fn revive<'a>(&'a self, _session_id: &'a str) -> BoxFut<'a, Result<bool, DispatchError>> {
        Box::pin(async { Ok(false) })
    }
}

/// The kernel-proven claimant. No socket proof crosses machines, so a node's hook has none, and
/// neither has a shared app-server host, whose thread registration is not bound.
fn claimant(caller: &HookCaller<'_>) -> Option<Claimant> {
    let peer = caller.peer.filter(|_| caller.scope == EpochScope::Local)?;
    if peer.pid() == std::process::id() {
        return Some(Claimant::Daemon);
    }
    match peer.claimant() {
        None => Some(Claimant::NoCli),
        Some(PeerClaimant::Cli { cli_pid, start, .. }) => Some(Claimant::Cli(StartupPin {
            cli_pid: *cli_pid,
            cli_create_time: start.legacy_seconds(),
        })),
        Some(PeerClaimant::SharedHost { .. }) => None,
    }
}

/// Whether a hub hook comes from a shared app-server worker that no registration ties to the
/// session it names, by conversation or by header. Python lets one without an API key through;
/// here it is refused with or without one. A verified run is owned by its run, and the Git guard
/// is no CLI.
fn unregistered_worker(caller: &HookCaller<'_>, git: bool, conversation: Option<&str>) -> bool {
    let shared = caller
        .peer
        .and_then(VerifiedSocketPeer::claimant)
        .is_some_and(|claimant| matches!(claimant, PeerClaimant::SharedHost { .. }));
    shared
        && caller.scope == EpochScope::Local
        && !caller.verified_run
        && !git
        && (conversation.is_some() || caller.names_session)
}

/// Decides the claim of one delivery and puts the proven owner, or none, into its body. A
/// refusal is a 403 with the claim's code alone.
pub(super) async fn claim(
    pool: &Pool,
    caller: &HookCaller<'_>,
    envelope: &mut Envelope,
) -> Result<Option<ProvenClaim>, AdapterExecutionError> {
    // A node's process ids mean nothing on the hub.
    if caller.scope != EpochScope::Local
        && let Some(context) = envelope
            .input_data
            .get_mut("terminal_context")
            .and_then(Value::as_object_mut)
    {
        for field in OWNER_FIELDS {
            context.remove(field);
        }
    }
    let external_id = provider_session_id(Some(&envelope.input_data)).map(str::to_owned);
    let (source, hook_type) = (envelope.source.clone(), envelope.hook_type.clone());
    let git = source == SessionSource::Git.as_str();
    if unregistered_worker(caller, git, external_id.as_deref()) {
        return Err(AdapterExecutionError::Forbidden {
            code: "claimant_unverified",
        });
    }
    let start = is_session_start_hook(&source, &hook_type);
    let store = HookCliClaimStore::new(pool);
    let decision = claim_hook(
        ClaimHookInput {
            agent_run: caller.agent_run,
            git_source: git,
            machine: caller.key_machine,
            source: Some(&source),
            external_id: external_id.as_deref(),
            start,
            end: is_session_end_hook(&source, &hook_type),
            claimant: claimant(caller),
        },
        ClaimPorts {
            store: &store,
            liveness: &SystemLiveness,
            revival: &UnboundRevival,
        },
        &mut envelope.input_data,
    )
    .await
    .map_err(|_| unavailable("the session claim could not be read"))?;
    let owner = match decision {
        Some(ClaimDecision::Proven(owner)) => owner,
        Some(ClaimDecision::Refused(refusal)) => {
            return Err(AdapterExecutionError::Forbidden {
                code: match refusal {
                    ClaimRefusal::ClaimantUnverified => "claimant_unverified",
                    ClaimRefusal::ClaimantMismatch => "session_claimant_mismatch",
                    ClaimRefusal::StartupUnpinned => "session_startup_unpinned",
                },
            });
        }
        Some(ClaimDecision::Unproven) | None => return Ok(None),
    };
    let (Some(machine), Some(external_id)) = (caller.key_machine, external_id) else {
        return Ok(None);
    };
    if start && source == SessionSource::Codex.as_str() {
        // session_claimant.py:331-343: hold the thread before its handler runs, so a worker
        // child cannot mint it before the settlement drops the hold.
        let held = async {
            let cli = ThreadHost {
                pid: i32::try_from(owner.cli_pid())?,
                create_time: owner.create_time(),
            };
            ThreadHosts::new(pool, machine)
                .hold_thread_for_cli(&external_id, cli)
                .await
        };
        held.await
            .map_err(|_| unavailable("the session claim could not be held"))?;
    }
    Ok(Some(ProvenClaim {
        machine: machine.to_owned(),
        source,
        hook_type,
        external_id,
        owner,
    }))
}

/// Whether a hook that ended with `response` settles its claim. A live decision without a
/// verdict is retried, so it settles nothing (hooks.py:594-603).
pub(super) fn settles(live: bool, evaluated: bool, response: &Map<String, Value>) -> bool {
    !live || evaluated || encodes_denial(response)
}

impl ProvenClaim {
    /// The CLI proven to own the hook's session.
    pub(super) fn owner(&self) -> ProvenCli {
        self.owner
    }

    /// Pins the owner and mints its session's credential. A missing signing key skips only the
    /// credential, and a failure costs the hook nothing else.
    pub(super) async fn settle(&self, pool: &Pool, home: &Path) -> Option<SessionCredential> {
        let home = home.to_owned();
        let key = tokio::task::spawn_blocking(move || read_capability_signing_key(&home).ok())
            .await
            .ok()
            .flatten();
        let store = SessionCredentialStore::new(pool, &self.machine, key.as_ref());
        let decision = ClaimDecision::Proven(self.owner);
        let settled = settle_claim(
            &store,
            &self.source,
            &self.hook_type,
            &self.external_id,
            &decision,
        );
        settled.await.unwrap_or_else(|_| {
            tracing::warn!(target: "gobby.hooks", "the session claim could not be settled");
            None
        })
    }
}

/// The session a delivery speaks for.
pub(super) struct Attribution {
    pub session: Option<String>,
    /// A verified run is bound to that session now, and the body names no conversation, so the
    /// credential alone proves it.
    pub proven: bool,
}

/// The session a hook's header names, or the one its verified run is bound to now. The
/// attribution moves only for a body that names the current session's conversation or none, so a
/// late hook of the original conversation stays with it.
pub(super) async fn attributed_session(
    pool: &Pool,
    rows: &HookRows<'_>,
    agent: Option<&AgentClaims>,
    header: Option<String>,
    input: &Value,
) -> Result<Attribution, AdapterExecutionError> {
    let named: Vec<&str> = PROVIDER_SESSION_KEYS
        .iter()
        .filter_map(|key| input.get(key)?.as_str())
        .filter(|id| !id.is_empty())
        .collect();
    let keeps = |session| Attribution {
        session,
        proven: false,
    };
    let Some(agent) = agent else {
        return Ok(keeps(header));
    };
    let run = agent
        .agent_run_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok());
    let (Ok(session), Ok(project)) = (
        Uuid::parse_str(&agent.session_id),
        Uuid::parse_str(&agent.project_id),
    ) else {
        return Ok(keeps(header));
    };
    let unread = || unavailable("the run's session could not be read");
    let current = current_run_session_id(pool, run, session, project)
        .await
        .map_err(|_| unread())?;
    if current == session {
        let own = header
            .as_deref()
            .is_some_and(|id| Uuid::parse_str(id) == Ok(current));
        return Ok(Attribution {
            proven: own && run.is_some() && named.is_empty(),
            session: header,
        });
    }
    let moves = named.is_empty()
        || rows
            .get(current)
            .await
            .map_err(|_| unread())?
            .is_some_and(|row| named.contains(&row.external_id.as_str()));
    Ok(if moves {
        Attribution {
            session: Some(current.to_string()),
            proven: run.is_some() && named.is_empty(),
        }
    } else {
        keeps(header)
    })
}

#[cfg(test)]
mod tests {
    use gobby_core::admission::ProcessStart;
    use serde_json::json;

    use super::*;

    #[test]
    fn only_a_live_hook_without_a_verdict_or_a_denial_is_left_unsettled() {
        let denial = json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
        }});
        let denial = denial.as_object().expect("a response");
        assert!(!settles(true, false, &Map::new()));
        assert!(settles(false, false, &Map::new()), "not live");
        assert!(settles(true, true, &Map::new()), "a verdict");
        assert!(settles(true, false, denial), "a denial");
    }

    #[test]
    fn a_shared_worker_is_refused_for_a_cli_and_never_for_git() {
        let start = ProcessStart::from_unix_micros(0);
        let host = PeerClaimant::SharedHost {
            parent_pid: 41,
            start,
        };
        let peer = VerifiedSocketPeer::new(42, start, Some(host));
        let caller = HookCaller {
            scope: EpochScope::Local,
            key_machine: None,
            agent_run: false,
            verified_run: false,
            names_session: true,
            peer: Some(&peer),
        };
        assert!(unregistered_worker(&caller, false, None));
        assert!(!unregistered_worker(&caller, true, Some("conversation")));
        let unnamed = HookCaller {
            names_session: false,
            ..caller
        };
        assert!(unregistered_worker(&unnamed, false, Some("conversation")));
        assert!(!unregistered_worker(&unnamed, false, None));
    }
}

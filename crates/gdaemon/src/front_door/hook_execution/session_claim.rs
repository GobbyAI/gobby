//! Who may act for a hook's session: the claim an API-key caller must prove before any rule
//! runs, its settlement once the hook has run, and the session a run's credential speaks for
//! (Python's `routes/mcp/session_claim.py` and `hooks.py:97-127`).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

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
    ClaimDecision, ClaimRefusal, Claimant, CliClaimStore, ProvenCli, SessionRevival, StartupPin,
    same_process,
};
use gobby_ingress::sessions::coordinator::StartupKey;
use gobby_ingress::sessions::credential_settlement::{
    is_session_end_hook, is_session_start_hook, settle_claim, settle_shared_host,
};
use gobby_ingress::sessions::shared_host_claim::{
    SharedHostDecision, SharedHostInput, SharedHostPorts, WorkerHost, decide_shared_host,
};
use gobby_ingress::sessions::terminal_context::clear_process_identity;
use gobby_sessions::hook_rows::HookRows;
use gobby_workflows::event::SessionSource;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::lanes::{ClearRollout, ClearScan, StartLane, ThreadHook};
use super::unavailable;
use crate::codex_thread_credential::SessionCredentialStore;
use crate::codex_thread_hosts::{ThreadHost, ThreadHosts};
use crate::codex_thread_seat::{SeatHook, ThreadSeat};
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

/// What a delivery's agent run means for the session its rules run for.
#[derive(Clone, Copy, Default)]
pub(super) struct DeliveryRun {
    /// The delivery vouches for no row: it is replayed, or it names an agent run nobody verified.
    pub matches_no_row: bool,
    /// An agent run sent the hook as it happened, by its credential or by its header alone. Its
    /// tool runs only for a session, whose row holds the run's own limits.
    pub needs_session: bool,
}

impl HookCaller<'_> {
    /// Python lets a replayed hook's rules call (recorded difference).
    pub(super) fn delivery_run(&self, replayed: bool) -> DeliveryRun {
        DeliveryRun {
            matches_no_row: replayed || (self.agent_run && !self.verified_run),
            needs_session: !replayed && (self.agent_run || self.verified_run),
        }
    }
}

/// A proven claim, settled once its hook has run.
pub(super) struct ProvenClaim {
    machine: String,
    source: String,
    hook_type: String,
    external_id: String,
    owner: Owner,
    /// The claim brought its expired session back.
    revived: bool,
}

/// Who a proven claim settles for.
enum Owner {
    Cli(ProvenCli),
    /// A shared worker whose start registered the thread; its settlement may mint only for
    /// the worker the registry still names.
    Worker(VerifiedSocketPeer),
}

/// Brings back an expired row for the CLI it records, past the activity horizon
/// (`_terminal_revival.py:81-91`), and remembers whether it did.
struct OwnerRevival<'a> {
    rows: &'a HookRows<'a>,
    revived: AtomicBool,
}

impl SessionRevival for OwnerRevival<'_> {
    fn revive<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Result<bool, DispatchError>> {
        Box::pin(async move {
            let id = Uuid::parse_str(session_id).map_err(|_| DispatchError::CallerScopeRefused)?;
            let revived = self
                .rows
                .revive_expired_terminal_session_reporting(id, None, true)
                .await
                .map_err(|_| DispatchError::SeamUnavailable)?;
            let Some((row, changed)) = revived else {
                return Ok(false);
            };
            if changed {
                self.revived.store(true, Ordering::Relaxed);
            }
            Ok(row.status.as_deref() == Some("active"))
        })
    }
}

/// The kernel-proven claimant. No socket proof crosses machines, so a node's hook has none, and
/// neither has a shared app-server host here: its thread registration decides it instead.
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

/// The local shared app-server worker a hub hook comes from, unless a verified run owns the
/// hook or it is the Git guard, which is no CLI.
pub(super) fn shared_worker<'a>(
    caller: &HookCaller<'a>,
    git: bool,
) -> Option<&'a VerifiedSocketPeer> {
    caller
        .peer
        .filter(|peer| matches!(peer.claimant(), Some(PeerClaimant::SharedHost { .. })))
        .filter(|_| caller.scope == EpochScope::Local && !caller.verified_run && !git)
}

/// Whether a shared worker's hook is refused before its thread is decided: it names a session
/// but no thread to register, or it names a thread without the API key that says which hub
/// machine holds it, or with an unverified agent-run header. Python lets one without an API key
/// through; here it is refused.
fn unregistered_worker(caller: &HookCaller<'_>, git: bool, conversation: Option<&str>) -> bool {
    shared_worker(caller, git).is_some()
        && match conversation {
            None => caller.names_session,
            Some(_) => caller.key_machine.is_none() || caller.agent_run,
        }
}

/// The 403 a claim refusal answers with.
pub(super) fn forbidden(refusal: ClaimRefusal) -> AdapterExecutionError {
    AdapterExecutionError::Forbidden {
        code: match refusal {
            ClaimRefusal::ClaimantUnverified => "claimant_unverified",
            ClaimRefusal::ClaimantMismatch => "session_claimant_mismatch",
            ClaimRefusal::StartupUnpinned => "session_startup_unpinned",
        },
    }
}

/// Names `pid` as the body's owner process (routes/mcp/session_claim.py:79-87).
fn stamp_owner(input: &mut Value, pid: u32) {
    let Some(body) = input.as_object_mut() else {
        return;
    };
    let context = body
        .entry("terminal_context")
        .or_insert_with(|| Value::Object(Map::new()));
    if !context.is_object() {
        *context = Value::Object(Map::new());
    }
    if let Value::Object(context) = context {
        context.insert("parent_pid".into(), pid.into());
    }
}

/// The thread of a shared worker's hook as it was sent.
struct WorkerHook<'a> {
    machine: &'a str,
    source: String,
    hook_type: String,
    external_id: String,
    peer: &'a VerifiedSocketPeer,
    scan: &'a ClearScan,
}

/// Decides a shared worker's hook for its thread (session_claimant.py:411-516). The host is the
/// verified peer's parent, never anything the body names. The body's owner becomes the thread's
/// proven TUI, or that worker without one. Only a start that registered the thread settles.
async fn claim_for_worker(
    pool: &Pool,
    rows: &HookRows<'_>,
    lane: Option<&StartLane>,
    hook: WorkerHook<'_>,
    input: &mut Value,
) -> Result<(Option<ProvenClaim>, Option<ThreadSeat>), AdapterExecutionError> {
    let (Some(PeerClaimant::SharedHost { parent_pid, start }), Some(source)) =
        (hook.peer.claimant(), SessionSource::from_wire(&hook.source))
    else {
        return Err(forbidden(ClaimRefusal::ClaimantUnverified));
    };
    let key = StartupKey {
        machine_id: hook.machine,
        source,
        external_id: &hook.external_id,
    };
    let host = WorkerHost {
        pid: *parent_pid,
        create_time: start.legacy_seconds(),
    };
    let decision = decide_shared_host(
        SharedHostInput {
            key,
            start: is_session_start_hook(&hook.source, &hook.hook_type),
            host: Some(host),
        },
        SharedHostPorts {
            store: &HookCliClaimStore::new(pool),
            liveness: &SystemLiveness,
            registry: &ThreadHosts::new(pool, hook.machine),
        },
    )
    .await
    .map_err(|_| unavailable("the session claim could not be read"))?;
    let (host, registered) = match decision {
        SharedHostDecision::Refused(refusal) => return Err(forbidden(refusal)),
        SharedHostDecision::Host(host) => (host, false),
        SharedHostDecision::Registered(host) => (host, true),
    };
    let decided = worker_seat(lane, rows, &hook, host.pid, input).await;
    let seat = decided.and_then(ThreadSeat::proven);
    if seat.is_some()
        && let Some(context) = input
            .get_mut("terminal_context")
            .and_then(Value::as_object_mut)
    {
        // The body's process and pane are the host's, never the seat's.
        clear_process_identity(context);
    }
    stamp_owner(input, seat.map_or(host.pid, |seat| seat.pid));
    let proven = registered.then(|| ProvenClaim {
        machine: hook.machine.to_owned(),
        source: hook.source,
        hook_type: hook.hook_type,
        external_id: hook.external_id,
        owner: Owner::Worker(hook.peer.clone()),
        revived: false,
    });
    Ok((proven, decided))
}

/// Which TUI a Codex worker's thread belongs to, or `None` for a hook that asks for none. The
/// body says which hook this is and narrows a clear's search; it never names a process.
async fn worker_seat(
    lane: Option<&StartLane>,
    rows: &HookRows<'_>,
    hook: &WorkerHook<'_>,
    host_pid: u32,
    input: &Value,
) -> Option<ThreadSeat> {
    if hook.source != SessionSource::Codex.as_str()
        || is_session_end_hook(&hook.source, &hook.hook_type)
    {
        return None;
    }
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    let kind = if is_session_start_hook(&hook.source, &hook.hook_type) {
        if text("source") == Some("clear") {
            SeatHook::Clear
        } else {
            SeatHook::Start
        }
    } else if hook.hook_type == "UserPromptSubmit" {
        SeatHook::Prompt
    } else {
        SeatHook::Other
    };
    let clear = match (text("transcript_path"), text("cwd")) {
        (Some(path), Some(cwd)) if kind == SeatHook::Clear => Some(ClearRollout {
            path: Path::new(path),
            cwd: Path::new(cwd),
        }),
        _ => None,
    };
    let hook = ThreadHook {
        thread_id: &hook.external_id,
        kind,
        host_pid,
        clear,
        scan: hook.scan,
    };
    Some(lane?.thread_seat(rows, hook).await)
}

/// Decides the claim of one delivery and puts the proven owner, or none, into its body. A
/// refusal is a 403 with the claim's code alone. The seat is what was decided for a thread on a
/// shared Codex host.
pub(super) async fn claim(
    pool: &Pool,
    rows: &HookRows<'_>,
    lane: Option<&StartLane>,
    caller: &HookCaller<'_>,
    scan: &ClearScan,
    envelope: &mut Envelope,
) -> Result<(Option<ProvenClaim>, Option<ThreadSeat>), AdapterExecutionError> {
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
        return Err(forbidden(ClaimRefusal::ClaimantUnverified));
    }
    if let (Some(peer), Some(machine), Some(external_id)) = (
        shared_worker(caller, git),
        caller.key_machine,
        external_id.clone(),
    ) {
        let hook = WorkerHook {
            machine,
            source,
            hook_type,
            external_id,
            peer,
            scan,
        };
        return claim_for_worker(pool, rows, lane, hook, &mut envelope.input_data).await;
    }
    let start = is_session_start_hook(&source, &hook_type);
    let store = HookCliClaimStore::new(pool);
    let revival = OwnerRevival {
        rows,
        revived: AtomicBool::new(false),
    };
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
            revival: &revival,
        },
        &mut envelope.input_data,
    )
    .await
    .map_err(|_| unavailable("the session claim could not be read"))?;
    let owner = match decision {
        Some(ClaimDecision::Proven(owner)) => owner,
        Some(ClaimDecision::Refused(refusal)) => return Err(forbidden(refusal)),
        Some(ClaimDecision::Unproven) | None => return Ok((None, None)),
    };
    let (Some(machine), Some(external_id)) = (caller.key_machine, external_id) else {
        return Ok((None, None));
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
    let proven = ProvenClaim {
        machine: machine.to_owned(),
        source,
        hook_type,
        external_id,
        owner: Owner::Cli(owner),
        revived: revival.revived.into_inner(),
    };
    Ok((Some(proven), None))
}

/// Whether a hook that ended with `response` settles its claim. A live decision without a
/// verdict is retried, so it settles nothing (hooks.py:594-603).
pub(super) fn settles(live: bool, evaluated: bool, response: &Map<String, Value>) -> bool {
    !live || evaluated || encodes_denial(response)
}

impl ProvenClaim {
    pub(super) fn matches_row(&self, row: &gobby_sessions::model::SessionRow) -> bool {
        Uuid::parse_str(&self.machine) == Ok(row.machine_id)
            && self.source == row.source
            && self.external_id == row.external_id
    }

    /// Snapshot an existing launch binding before SessionStart can materialize a row.
    pub(super) async fn launch_run(
        &self,
        pool: &Pool,
        rows: &HookRows<'_>,
        hub: Uuid,
    ) -> Option<super::replay_evidence::AdmittedLaunchRun> {
        let cli = self.owner()?;
        if Uuid::parse_str(&self.machine) != Ok(hub)
            || !is_session_start_hook(&self.source, &self.hook_type)
        {
            return None;
        }
        let owner = HookCliClaimStore::new(pool)
            .live_terminal(StartupKey {
                machine_id: &self.machine,
                source: SessionSource::from_wire(&self.source)?,
                external_id: &self.external_id,
            })
            .await
            .ok()??;
        if !same_process(
            StartupPin {
                cli_pid: cli.cli_pid(),
                cli_create_time: cli.create_time(),
            },
            owner.owner_pid?,
            owner.owner_create_time.as_ref(),
        ) {
            return None;
        }
        let row = rows.get(owner.session_id.parse().ok()?).await.ok()??;
        if !self.matches_row(&row) {
            return None;
        }
        Some(super::replay_evidence::AdmittedLaunchRun {
            run: row.agent_run_id?,
            session: row.id,
            machine: row.machine_id,
            project: row.project_id,
            source: row.source,
        })
    }

    /// The CLI proven to own the hook's session. A shared worker's claim proves no CLI.
    pub(super) fn owner(&self) -> Option<ProvenCli> {
        match &self.owner {
            Owner::Cli(owner) => Some(*owner),
            Owner::Worker(_) => None,
        }
    }

    /// Whether the claim brought its expired session back.
    pub(super) fn revived(&self) -> bool {
        self.revived
    }

    /// Pins the owner and mints its session's credential. A missing signing key skips only the
    /// credential, and a failure costs the hook nothing else. A worker's start mints only for
    /// the worker the registry names at mint time (session_credential.py).
    pub(super) async fn settle(&self, pool: &Pool, home: &Path) -> Option<SessionCredential> {
        let home = home.to_owned();
        let key = tokio::task::spawn_blocking(move || read_capability_signing_key(&home).ok())
            .await
            .ok()
            .flatten();
        let store = SessionCredentialStore::new(pool, &self.machine, key.as_ref());
        let settled = match &self.owner {
            Owner::Cli(owner) => {
                let decision = ClaimDecision::Proven(*owner);
                settle_claim(
                    &store,
                    &self.source,
                    &self.hook_type,
                    &self.external_id,
                    &decision,
                )
                .await
            }
            Owner::Worker(peer) => settle_shared_host(&store, &self.external_id, peer).await,
        };
        settled.unwrap_or_else(|_| {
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
    fn a_shared_worker_without_a_thread_is_refused_and_never_for_git() {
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
        // A worker hook that names a session but no thread has nothing to register.
        assert!(unregistered_worker(&caller, false, None));
        assert!(!unregistered_worker(&caller, true, Some("conversation")));
        let unnamed = HookCaller {
            names_session: false,
            ..caller
        };
        assert!(!unregistered_worker(&unnamed, false, None));
    }
}

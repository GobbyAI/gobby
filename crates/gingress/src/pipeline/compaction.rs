//! Per-manager state for deferred Claude compaction deliveries.

use std::collections::{HashMap, hash_map::Entry};
use std::sync::{Mutex, MutexGuard, PoisonError};

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_sessions::{
    model::SessionRow,
    transcripts::raw_read::{
        TranscriptReference, TranscriptReferenceError, TranscriptRoots, reverse_lines,
    },
};
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::Value;
use time::{Duration, OffsetDateTime};
use tokio::runtime::Handle;
use uuid::Uuid;

use super::{DispatchError, json_truthy};

/// Who delivered a hook, stated by the door that admitted it and never read from the event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HookRoute {
    /// A CLI's hook. Claude's compactions are held until the transcript shows their boundary.
    Terminal,
    /// The daemon's own chat host, in process. Nothing is held, and a terminal's held compaction
    /// stays untouched.
    Chat,
}

/// A guarded transcript scan always visits records in reverse write order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BoundaryQuery {
    Newest,
    After(Option<String>),
    Since(OffsetDateTime),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BoundaryScan {
    pub newest: Option<String>,
    pub fresh: bool,
}

/// The transcript reader must reject inaccessible or foreign paths. `None`
/// denotes an unreadable transcript, distinct from a readable empty scan.
pub trait CompactionReader: Send + Sync {
    fn scan<'a>(
        &'a self,
        event: &'a HookEvent,
        query: BoundaryQuery,
    ) -> BoxFut<'a, Result<Option<BoundaryScan>, DispatchError>>;

    /// The parent bound to this reader's successful transcript scan.
    fn verified_parent_session(&self) -> Option<Uuid> {
        None
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct CompactionRoute {
    pub held: bool,
    pub replays: Vec<HookEvent>,
}

/// The original admission time for a held PostCompact whose parent was verified.
#[derive(Clone, Copy)]
pub struct VerifiedPostCompact {
    pub(crate) parent_id: Uuid,
    pub(crate) received_at: OffsetDateTime,
}

#[derive(Default)]
pub struct CompactionOwnership {
    sessions: Mutex<HashMap<CompactionKey, SessionState>>,
}

#[derive(Eq, Hash, PartialEq)]
struct CompactionKey {
    remote_machine: Option<Uuid>,
    project: Option<Uuid>,
    session: String,
}

#[derive(Default)]
struct SessionState {
    pre: Option<HookEvent>,
    start: Option<HookEvent>,
    post: Option<(HookEvent, OffsetDateTime)>,
    held_since: Option<OffsetDateTime>,
    /// Counts the holds taken, so two holds received at one instant stay distinct.
    holds: u64,
    verified: Option<String>,
    unknown_since: Option<OffsetDateTime>,
    /// When the hook behind this baseline was received. None once the session has settled.
    baseline_at: Option<OffsetDateTime>,
    /// The manual PreCompacts run since the last settle.
    manual_pres: u64,
}

const GRACE: Duration = Duration::seconds(120);

fn main_claude(event: &HookEvent) -> bool {
    event.source == SessionSource::Claude
        && !event
            .metadata
            .get("_compaction_settled")
            .is_some_and(json_truthy)
        && !claude_subagent(event)
}

pub(super) fn claude_subagent(event: &HookEvent) -> bool {
    event.source == SessionSource::Claude
        && names_subagent(
            event.data.get("agent_id"),
            event.data.get("transcript_path"),
        )
}

/// Whether the hook body `input` of the CLI `source` comes from a Claude subagent.
pub fn subagent_hook(source: &str, input: &Value) -> bool {
    source == SessionSource::Claude.as_str()
        && names_subagent(input.get("agent_id"), input.get("transcript_path"))
}

fn names_subagent(agent: Option<&Value>, transcript: Option<&Value>) -> bool {
    agent.is_some_and(json_truthy)
        || transcript.and_then(Value::as_str).is_some_and(|path| {
            std::path::Path::new(path)
                .components()
                .any(|part| part.as_os_str() == "subagents")
        })
}

fn has_transcript(event: &HookEvent) -> bool {
    event
        .data
        .get("transcript_path")
        .and_then(Value::as_str)
        .is_some_and(|path| !path.is_empty())
}

impl CompactionOwnership {
    /// The sessions' states, for bookkeeping only: no scan runs under this lock.
    fn sessions(&self) -> MutexGuard<'_, HashMap<CompactionKey, SessionState>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hands the state of the local conversation `from` to `to`, where its session went on in a
    /// compact. A boundary already in the new transcript belongs to that compact, so without a
    /// state the new conversation starts with no boundary seen, and that one still counts.
    pub(super) fn carry(&self, from: &str, to: &str, project: Uuid, received_at: OffsetDateTime) {
        let mut sessions = self.sessions();
        for project in [None, Some(project)] {
            let key = |session: &str| CompactionKey {
                remote_machine: None,
                project,
                session: session.to_owned(),
            };
            let mut state = sessions.remove(&key(from)).unwrap_or_else(|| SessionState {
                baseline_at: Some(received_at),
                ..Default::default()
            });
            // No row has the old conversation now, so a held hook names the new one.
            let post = state.post.as_mut().map(|(event, _)| event);
            for event in [state.pre.as_mut(), state.start.as_mut(), post]
                .into_iter()
                .flatten()
            {
                event.session_id = to.to_owned();
            }
            sessions.entry(key(to)).or_insert(state);
        }
    }

    pub fn route<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        received_at: OffsetDateTime,
        reader: &'a dyn CompactionReader,
    ) -> BoxFut<'a, Result<CompactionRoute, DispatchError>> {
        Box::pin(async move {
            let (route, _) = self
                .route_in_project(event, scope, None, received_at, reader)
                .await?;
            Ok(route)
        })
    }

    pub(super) fn route_in_project<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        project: Option<Uuid>,
        received_at: OffsetDateTime,
        reader: &'a dyn CompactionReader,
    ) -> BoxFut<'a, Result<(CompactionRoute, Option<VerifiedPostCompact>), DispatchError>> {
        Box::pin(async move {
            if !main_claude(event) {
                return Ok(Default::default());
            }
            let key = CompactionKey {
                remote_machine: match scope {
                    EpochScope::Local => None,
                    EpochScope::Remote(machine) => Some(machine),
                },
                project,
                session: event.session_id.clone(),
            };
            let compaction = matches!(
                event.event_type,
                HookEventType::PreCompact | HookEventType::PostCompact
            ) || (event.event_type == HookEventType::SessionStart
                && event.data.get("source").and_then(Value::as_str) == Some("compact"));
            if compaction {
                let known = self.sessions().contains_key(&key);
                let first = if known {
                    None
                } else {
                    let baseline = if matches!(scope, EpochScope::Remote(_)) {
                        None
                    } else if has_transcript(event) {
                        reader.scan(event, BoundaryQuery::Newest).await?
                    } else {
                        Some(BoundaryScan {
                            newest: None,
                            fresh: false,
                        })
                    };
                    Some(match baseline {
                        Some(scan) => SessionState {
                            verified: scan.newest,
                            baseline_at: Some(received_at),
                            ..Default::default()
                        },
                        None => SessionState {
                            unknown_since: Some(received_at.saturating_sub(Duration::nanoseconds(
                                i64::from(received_at.nanosecond() % 1_000_000),
                            ))),
                            baseline_at: Some(received_at),
                            ..Default::default()
                        },
                    })
                };
                // Routes can race on the first baseline. The earliest hook's stays, since a
                // later scan can already see the boundary the session has yet to settle.
                let mut sessions = self.sessions();
                let state = match sessions.entry(key) {
                    Entry::Vacant(entry) => entry.insert(first.unwrap_or_default()),
                    Entry::Occupied(entry) => {
                        let state = entry.into_mut();
                        if let Some(first) = first
                            && state.baseline_at > first.baseline_at
                        {
                            state.verified = first.verified;
                            state.unknown_since = first.unknown_since;
                            state.baseline_at = first.baseline_at;
                        }
                        state
                    }
                };
                if event.event_type == HookEventType::PreCompact
                    && event
                        .data
                        .get("trigger")
                        .is_some_and(|trigger| trigger.as_str() != Some("auto"))
                {
                    state.manual_pres += 1;
                    return Ok(Default::default());
                }
                match event.event_type {
                    HookEventType::PreCompact => state.pre = Some(event.clone()),
                    HookEventType::SessionStart => state.start = Some(event.clone()),
                    HookEventType::PostCompact => state.post = Some((event.clone(), received_at)),
                    _ => return Ok(Default::default()),
                }
                state.held_since = state.held_since.max(Some(received_at));
                state.holds += 1;
                return Ok((
                    CompactionRoute {
                        held: true,
                        replays: vec![],
                    },
                    None,
                ));
            }
            let held = self.sessions().get(&key).and_then(|state| {
                let query = state.unknown_since.map_or_else(
                    || BoundaryQuery::After(state.verified.clone()),
                    BoundaryQuery::Since,
                );
                Some((state.held_since?, state.holds, state.manual_pres, query))
            });
            let Some((held_since, holds, manual_pres, query)) = held else {
                return Ok(Default::default());
            };
            // A remote path can coincide with a readable hub path. Do not pass
            // it to the local guarded reader under any circumstances.
            let scan = if matches!(scope, EpochScope::Local) && has_transcript(event) {
                reader.scan(event, query).await?
            } else {
                None
            };
            let mut sessions = self.sessions();
            let Some(state) = sessions
                .get_mut(&key)
                .filter(|state| state.held_since.is_some())
            else {
                // Another route settled this hold during the scan.
                return Ok(Default::default());
            };
            // A hold taken during the scan is left for a later event to settle.
            let renewed = state.holds != holds;
            let waiting = renewed || received_at - held_since < GRACE;
            let Some(scan) = scan.filter(|scan| !renewed && (scan.fresh || !waiting)) else {
                if waiting {
                    event
                        .metadata
                        .insert("_compaction_hold_open".into(), Value::Bool(true));
                }
                return Ok(Default::default());
            };
            // A manual run that came after the scan began counts for the next settle.
            let pre = state.pre.take().filter(|_| manual_pres == 0);
            let post = state.post.take();
            let verified_post = if scan.fresh
                && let Some((_, received_at)) = &post
                && let Some(parent_id) = reader.verified_parent_session()
            {
                Some(VerifiedPostCompact {
                    parent_id,
                    received_at: *received_at,
                })
            } else {
                None
            };
            let lifecycle = [pre, state.start.take(), post.map(|(event, _)| event)];
            state.held_since = None;
            state.manual_pres -= manual_pres;
            state.unknown_since = None;
            state.baseline_at = None;
            state.verified = scan.newest.or_else(|| state.verified.take());
            let replays = if scan.fresh {
                lifecycle
                    .into_iter()
                    .flatten()
                    .map(|mut event| {
                        event
                            .metadata
                            .insert("_compaction_settled".into(), Value::Bool(true));
                        event
                    })
                    .collect()
            } else {
                vec![]
            };
            Ok((
                CompactionRoute {
                    held: false,
                    replays,
                },
                verified_post,
            ))
        })
    }
}

/// Transcript reader bound to a session row and the local owner's roots.
pub struct SessionTranscriptReader<'a> {
    row: &'a SessionRow,
    local_machine_id: Uuid,
    roots: &'a TranscriptRoots<'a>,
}

impl<'a> SessionTranscriptReader<'a> {
    pub fn new(
        row: &'a SessionRow,
        local_machine_id: Uuid,
        roots: &'a TranscriptRoots<'a>,
    ) -> Self {
        Self {
            row,
            local_machine_id,
            roots,
        }
    }
}

impl CompactionReader for SessionTranscriptReader<'_> {
    fn verified_parent_session(&self) -> Option<Uuid> {
        Some(self.row.id)
    }

    fn scan<'a>(
        &'a self,
        event: &'a HookEvent,
        query: BoundaryQuery,
    ) -> BoxFut<'a, Result<Option<BoundaryScan>, DispatchError>> {
        Box::pin(async move {
            if event.session_id != self.row.external_id || event.source.as_str() != self.row.source
            {
                return Ok(None);
            }

            let runtime = Handle::try_current().map_err(|_| DispatchError::SeamUnavailable)?;
            let row = self.row.clone();
            let machine = self.local_machine_id;
            let transcript_roots = self.roots.transcript_roots.to_vec();
            let archive_dir = self.roots.archive_dir.to_path_buf();
            runtime
                .spawn_blocking(move || {
                    let roots = TranscriptRoots {
                        transcript_roots: &transcript_roots,
                        archive_dir: &archive_dir,
                    };
                    let Ok(lines) = TranscriptReference::from_session_row(&row, machine, &roots)
                        .and_then(|reference| reference.open_primary())
                        .and_then(|file| {
                            reverse_lines(file).map_err(TranscriptReferenceError::Unreadable)
                        })
                    else {
                        return Ok(None);
                    };
                    scan_boundary_records(lines, query)
                })
                .await
                .map_err(|_| DispatchError::SeamUnavailable)?
        })
    }
}

/// Dormant local transcript service. Never substitutes an unguarded path open.
pub struct UnboundCompactionReader;

impl CompactionReader for UnboundCompactionReader {
    fn scan<'a>(
        &'a self,
        _event: &'a HookEvent,
        _query: BoundaryQuery,
    ) -> BoxFut<'a, Result<Option<BoundaryScan>, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }
}

/// Scan reverse-ordered lines from the owner-provided guarded handle. This is
/// path-free, stops at the known baseline or older timestamp, and adds no scan cap.
pub fn scan_boundary_records(
    lines: impl IntoIterator<Item = std::io::Result<Vec<u8>>>,
    query: BoundaryQuery,
) -> Result<Option<BoundaryScan>, DispatchError> {
    let mut scan = BoundaryScan {
        newest: None,
        fresh: false,
    };
    for line in lines {
        let Ok(line) = line else { return Ok(None) };
        const MARKER: &[u8] = b"\"compact_boundary\"";
        if !line.windows(MARKER.len()).any(|window| window == MARKER) {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if record.get("subtype").and_then(Value::as_str) != Some("compact_boundary") {
            continue;
        }
        let Some(id) = record.get("uuid").and_then(Value::as_str) else {
            continue;
        };
        if scan.newest.is_none() {
            scan.newest = Some(id.to_owned());
        }
        match &query {
            BoundaryQuery::Newest => break,
            BoundaryQuery::After(baseline) if baseline.as_deref() == Some(id) => break,
            BoundaryQuery::Since(since)
                if record
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok())
                    .is_some_and(|stamp| {
                        i128::from(stamp.timestamp()) * 1_000_000_000
                            + i128::from(stamp.timestamp_subsec_nanos())
                            < since.unix_timestamp_nanos()
                    }) =>
            {
                break;
            }
            _ => scan.fresh = true,
        }
    }
    Ok(Some(scan))
}

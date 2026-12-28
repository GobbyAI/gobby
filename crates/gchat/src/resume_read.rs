//! Read-only WebChat observations for Sessions resume candidates.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::route_family::BoxFut;
use gobby_sessions::model::SessionRow;
use gobby_sessions::ports::{WebChatRead, WebChatResume};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::ws_heartbeat::ChatRuntime;

/// The source receives only the candidate batch already selected by Sessions.
pub type ChatResumeSource = dyn Fn(&[SessionRow]) -> ChatResumeObservations + Send + Sync;

/// Reads the current sandbox policy hash, including configuration reloads.
pub type CurrentChatPolicy = dyn Fn() -> Arc<str> + Send + Sync;

#[derive(Debug, Default)]
pub struct ChatResumeObservations {
    pub active_sessions: BTreeSet<Uuid>,
    /// Existing chat runtime verdicts for the requested rows.
    pub policy_mismatches: BTreeSet<Uuid>,
    /// `None` represents an unavailable registry. An empty set is authoritative.
    pub acp_providers: Option<BTreeSet<String>>,
    pub acp: BTreeMap<String, AcpResumeObservation>,
}

#[derive(Debug, Default)]
pub struct AcpResumeObservation {
    pub capabilities: BTreeMap<String, bool>,
    /// Raw additional directory values keyed by external session ID.
    pub additional_directories: BTreeMap<String, Value>,
}

/// Projects live chat observations into the Sessions read port.
pub struct ChatResumeReader {
    observe: Option<Arc<ChatResumeSource>>,
}

impl ChatResumeReader {
    /// Bind the existing ACP owner to the live conversation and policy owners.
    pub fn with_runtime(
        runtime: Arc<ChatRuntime>,
        policy_hash: Arc<CurrentChatPolicy>,
        observe_acp: Arc<ChatResumeSource>,
    ) -> Self {
        Self::new(Some(Arc::new(move |rows| {
            let mut observations = observe_acp(rows);
            observations.active_sessions = active_sessions(&runtime, rows);
            let current_hash = policy_hash();
            observations.policy_mismatches = rows
                .iter()
                .filter(|row| web_chat_policy_mismatch(row, &current_hash))
                .map(|row| row.id)
                .collect();
            observations
        })))
    }

    /// Without a runtime source, rows are inactive and resumable. Grok web-chat
    /// rows keep the Python fallback ACP block with empty directories and false capabilities.
    pub fn new(observe: Option<Arc<ChatResumeSource>>) -> Self {
        Self { observe }
    }
}

impl WebChatRead for ChatResumeReader {
    fn resume_candidates<'a>(
        &'a self,
        sessions: &'a [SessionRow],
    ) -> BoxFut<'a, Result<BTreeMap<Uuid, WebChatResume>, DomainError>> {
        Box::pin(async move {
            let observations = self
                .observe
                .as_ref()
                .map(|observe| observe(sessions))
                .unwrap_or_default();
            Ok(sessions
                .iter()
                .map(|row| {
                    let active = observations.active_sessions.contains(&row.id);
                    let web_chat = row.session_type == "web_chat";
                    let policy_mismatch =
                        web_chat && observations.policy_mismatches.contains(&row.id);
                    (
                        row.id,
                        WebChatResume {
                            active,
                            resumable: !active && !policy_mismatch,
                            acp: acp_block(row, web_chat, &observations),
                        },
                    )
                })
                .collect())
        })
    }
}

/// A web chat under an older policy needs a fresh provider thread.
pub fn web_chat_policy_mismatch(row: &SessionRow, current_hash: &str) -> bool {
    row.session_type == "web_chat"
        && row
            .sandbox_policy_hash
            .as_deref()
            .is_some_and(|stored| !stored.is_empty() && stored != current_hash)
}

fn active_sessions(runtime: &ChatRuntime, rows: &[SessionRow]) -> BTreeSet<Uuid> {
    let requested: BTreeMap<_, _> = rows.iter().map(|row| (row.id, row.project_id)).collect();
    runtime
        .state()
        .conversations
        .values()
        .filter_map(|(live, _)| {
            let id = Uuid::try_parse(&live.session_id).ok()?;
            let project = Uuid::try_parse(&live.project_id).ok()?;
            (requested.get(&id) == Some(&project)).then_some(id)
        })
        .collect()
}

fn acp_block(
    row: &SessionRow,
    web_chat: bool,
    observations: &ChatResumeObservations,
) -> Option<Map<String, Value>> {
    if !web_chat || row.source.is_empty() {
        return None;
    }
    // Python uses Grok only when the runtime registry is unavailable.
    let is_acp = match &observations.acp_providers {
        Some(providers) => providers.contains(&row.source),
        None => row.source == "grok",
    };
    if !is_acp {
        return None;
    }

    let observation = observations.acp.get(&row.source);
    let capability = |name| {
        observation
            .and_then(|observation| observation.capabilities.get(name))
            .copied()
            .unwrap_or_default()
    };
    let additional_directories = observation
        .filter(|_| !row.external_id.is_empty())
        .and_then(|observation| observation.additional_directories.get(&row.external_id))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(|path| Value::String(path.to_owned()))
        .collect();
    Some(Map::from_iter([
        (
            "capabilities".to_owned(),
            json!({
                "resume": capability("resume"),
                "close": capability("close"),
                "delete": capability("delete"),
            }),
        ),
        (
            "additional_directories".to_owned(),
            Value::Array(additional_directories),
        ),
    ]))
}

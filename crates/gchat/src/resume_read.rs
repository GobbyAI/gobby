//! Read-only WebChat observations for Sessions resume candidates.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::route_family::BoxFut;
use gobby_sessions::model::SessionRow;
use gobby_sessions::ports::{WebChatRead, WebChatResume};
use serde_json::Value;
use uuid::Uuid;

/// The source receives only the candidate batch already selected by Sessions.
pub type ChatResumeSource = dyn Fn(&[SessionRow]) -> ChatResumeObservations + Send + Sync;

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

pub struct ChatResumeReader {
    _observe: Option<Arc<ChatResumeSource>>,
}

impl ChatResumeReader {
    pub fn new(observe: Option<Arc<ChatResumeSource>>) -> Self {
        Self { _observe: observe }
    }
}

impl WebChatRead for ChatResumeReader {
    fn resume_candidates<'a>(
        &'a self,
        sessions: &'a [SessionRow],
    ) -> BoxFut<'a, Result<BTreeMap<Uuid, WebChatResume>, DomainError>> {
        Box::pin(async move {
            Ok(sessions
                .iter()
                .map(|row| {
                    (
                        row.id,
                        WebChatResume {
                            active: false,
                            resumable: true,
                            acp: None,
                        },
                    )
                })
                .collect())
        })
    }
}

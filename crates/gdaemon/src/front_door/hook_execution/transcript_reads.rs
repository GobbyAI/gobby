//! Admission and read budgets for provider transcripts and saved tool results.

use std::io::{self, ErrorKind};
use std::path::{Component, PathBuf};
use std::sync::Arc;

use gobby_core::admission::AgentClaims;
use gobby_core::files_home::RelPath;
use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::adapters::claude::spill_path;
use gobby_ingress::adapters::grok::names_overflow;
use gobby_ingress::adapters::{AdapterKind, agy, droid};
use gobby_ingress::envelope::Envelope;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_workflows::event::SessionSource;
use serde_json::Value;
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

use crate::nodes::hooks::claude_saved_results::{read_saved_result, saved_result_limit};

use super::HookExecution;
use super::binding_reads::{bound_session, proven_session};
use super::ports::{AgyBrainRoot, ClaudeProjectsRoot, DroidSessionsRoot, GrokSessionsRoot};
use super::steps::{GrokOverflow, TranscriptRead};

impl HookExecution {
    /// The saved result a local post-tool delivery's notice names, read on the blocking pool
    /// under a transcript permit. The session is the payload's own, so the verified agent must
    /// prove it first: a token minted on the hub, for the hub's row of that Claude session.
    pub(super) async fn saved_result(
        &self,
        rows: &HookRows<'_>,
        hub: Uuid,
        agent: Option<&AgentClaims>,
        scope: EpochScope,
        input: &Value,
    ) -> io::Result<String> {
        let text = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or_default();
        let external_id = text("session_id");
        let path = spill_path(text("tool_response"), external_id)
            .filter(|_| scope == EpochScope::Local)
            .ok_or_else(refused_read)?
            .to_path_buf();
        proven_session(rows, hub, agent, external_id, SessionSource::Claude)
            .await
            .ok_or_else(refused_read)?;
        let roots = self
            .context
            .extension::<ClaudeProjectsRoot>()
            .map(|roots| roots.0.clone())
            .filter(|roots| !roots.is_empty())
            .ok_or_else(refused_read)?;
        let permits = self
            .context
            .extension::<TranscriptHost>()
            .map(|transcripts| Arc::clone(transcripts.permits()))
            .ok_or_else(refused_read)?;
        let limit = saved_result_limit(&self.context.config_epoch().active_values);
        let permit = permits.acquire_owned().await.map_err(|_| refused_read())?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            for root in roots {
                match read_saved_result(&root, &path, limit) {
                    Err(error) if error.kind() == ErrorKind::PermissionDenied => continue,
                    result => return result,
                }
            }
            Err(refused_read())
        })
        .await
        .map_err(|_| refused_read())?
    }

    /// What a local post-tool delivery reads its Grok overflow file with, and the transcript
    /// permit the read holds. The session is proven as for a saved result. `None` keeps the
    /// truncated output.
    pub(super) async fn overflow(
        &self,
        rows: &HookRows<'_>,
        hub: Uuid,
        agent: Option<&AgentClaims>,
        scope: EpochScope,
        envelope: &Envelope,
    ) -> Option<(GrokOverflow, OwnedSemaphorePermit)> {
        let input = &envelope.input_data;
        if scope != EpochScope::Local || !names_overflow(&envelope.hook_type, input) {
            return None;
        }
        // Grok sends `sessionId`; the adapter prefers the canonical key, as here.
        let session = input
            .get("session_id")
            .or_else(|| input.get("sessionId"))?
            .as_str()?;
        proven_session(rows, hub, agent, session, SessionSource::Grok).await?;
        let root = self.context.extension::<GrokSessionsRoot>()?.0.clone()?;
        let transcripts = self.context.extension::<TranscriptHost>()?;
        let permits = Arc::clone(transcripts.permits());
        let permit = permits.acquire_owned().await.ok()?;
        let session = session.to_owned();
        Some((GrokOverflow { root, session }, permit))
    }

    /// The transcript a local Droid or AGY delivery's adapter may read, and the permit the
    /// read holds. Only the hub's row of the session the admitted header names, carrying this
    /// delivery's CLI session id and source, names it, and only in the CLI's own layout below
    /// its root, as plain names (droid.py:179-206, agy.py:88-96). The payload's own path is
    /// never read. `None` reads nothing.
    pub(super) async fn transcript(
        &self,
        rows: &HookRows<'_>,
        hub: Uuid,
        scope: EpochScope,
        header: Option<&str>,
        kind: AdapterKind,
        input: &Value,
    ) -> Option<(TranscriptRead, OwnedSemaphorePermit)> {
        if scope != EpochScope::Local || hub.is_nil() {
            return None;
        }
        // Each tail is the one its gsessions reader asks for, so its offsets line up. AGY's
        // root is read as AGY creates it, open to other accounts (operator ruling b8b65b04).
        let (external_id, source, root, tail, readable) = match kind {
            AdapterKind::Droid => {
                let root = self.context.extension::<DroidSessionsRoot>()?.0.clone()?;
                let id = droid::session_external_id(input.as_object()?)?;
                (id, SessionSource::Droid, root, 262_144, false)
            }
            AdapterKind::Agy => {
                let root = self.context.extension::<AgyBrainRoot>()?.0.clone()?;
                let id = agy::session_external_id(input)?;
                (id, SessionSource::Agy, root, 65_536, true)
            }
            _ => return None,
        };
        let transcripts = self.context.extension::<TranscriptHost>()?;
        if !root.is_absolute() {
            return None;
        }
        let row = bound_session(rows, header, hub, &external_id, source)
            .await
            .ok()??;
        let path = PathBuf::from(row.transcript_path?);
        let parts: Vec<&str> = path
            .strip_prefix(&root)
            .ok()?
            .components()
            .map(|part| match part {
                Component::Normal(name) => name.to_str(),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let own = match kind {
            // <project folder>/<session id>.jsonl
            AdapterKind::Droid => {
                matches!(parts.as_slice(), [_, file] if *file == format!("{external_id}.jsonl"))
            }
            // <session id>/.system_generated/logs/transcript_full.jsonl
            _ => {
                parts
                    == [
                        external_id.as_str(),
                        ".system_generated",
                        "logs",
                        "transcript_full.jsonl",
                    ]
            }
        };
        if !own {
            return None;
        }
        let relative = RelPath::new(&parts.join("/")).ok()?;
        let permit = Arc::clone(transcripts.permits())
            .acquire_owned()
            .await
            .ok()?;
        Some((
            TranscriptRead {
                root,
                relative,
                tail,
                readable,
            },
            permit,
        ))
    }
}

/// The answer that leaves a saved result's notice as it arrived.
pub(super) fn refused_read() -> io::Error {
    ErrorKind::PermissionDenied.into()
}

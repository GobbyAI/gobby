//! The terminal an attention answer is typed into, for the native attention routes.
//!
//! One terminal lock covers the capture, the comparison and the write. Every read of the row is
//! a guarded transaction, so a daemon that lost its lease neither captures again nor types.

use std::ops::ControlFlow;
use std::sync::Arc;

use gobby_agents::attention::{AttentionState, AttentionSubject, AttentionTransition};
use gobby_agents::capture::HOST_DEADLINE;
use gobby_agents::host::{
    AttentionAnswer, AttentionKey, ResponseTargetError, ResponseTerminal, ResponseWrite,
};
use gobby_core::admission::Caller;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_terminals::repository::{self, RepositoryError, State, Terminal, session_binding};
use gobby_terminals::write::verified_submit::VerifiedSubmitLease;
use gobby_terminals::write::{
    Kind, Origin, Outcome, PromptIdentity, Refusal, Stage, Step, WriteRequest,
};
use gobby_terminals::ws::require_machine_owned;
use uuid::Uuid;

use super::terminal::PaneIdentity;
use super::{NativeAttentionHost, TARGET, TerminalHandles};
use crate::pane_detection::{
    ManifestSet, PROMPT_PANE_BYTES, PROMPT_PANE_LINES, PromptDetector, pane_fingerprint,
};
use crate::run_terminal::settled_snapshot;

#[cfg(test)]
#[path = "response/tests.rs"]
mod tests;

/// The entry's terminal, what binds it to the entry, and the provider whose detector reads it.
struct Target {
    terminal: Terminal,
    owner: AttentionSubject,
    provider: String,
}

/// The terminal bound to the entry's session, or else the one its run names and that names the
/// run back. A stored terminal reference alone proves nothing (#27062).
async fn target(
    tx: &Transaction<'_>,
    subject: AttentionSubject,
) -> Result<Option<Target>, RepositoryError> {
    let (session, run, sql) = match subject {
        AttentionSubject::Session(id) => (
            Some(id),
            id,
            "SELECT NULL::uuid, NULL::uuid,
                    coalesce((SELECT provider FROM agent_runs WHERE child_session_id = s.id
                              ORDER BY created_at DESC LIMIT 1), s.source)
             FROM sessions s WHERE s.id = $1",
        ),
        AttentionSubject::Run(id) => (
            None,
            id,
            "SELECT child_session_id, terminal_id, provider FROM agent_runs WHERE id = $1",
        ),
    };
    let Some(row) = tx.query_opt(sql, &[&run]).await? else {
        return Ok(None);
    };
    let child: Option<Uuid> = row.try_get(0).map_err(TransactionError::from)?;
    let named: Option<Uuid> = row.try_get(1).map_err(TransactionError::from)?;
    let provider: String = row.try_get(2).map_err(TransactionError::from)?;
    let mut found = None;
    if let Some(session) = session.or(child) {
        found = session_binding::live_for_session(tx, session)
            .await?
            .map(|id| (id, AttentionSubject::Session(session)));
    }
    let Some((id, owner)) = found.or(named.map(|id| (id, subject))) else {
        return Ok(None);
    };
    Ok(repository::get(tx, id)
        .await?
        .filter(|terminal| takes_answers(terminal, owner))
        .map(|terminal| Target {
            terminal,
            owner,
            provider,
        }))
}

fn takes_answers(terminal: &Terminal, owner: AttentionSubject) -> bool {
    terminal.state == State::Live
        && match owner {
            AttentionSubject::Session(id) => terminal.session_id == Some(id),
            AttentionSubject::Run(id) => terminal.agent_run_id == Some(id),
        }
}

fn unavailable(error: &RepositoryError) -> ResponseTargetError {
    let error_class = match error {
        RepositoryError::Database(error) => error.log_class(),
        RepositoryError::Encoding(_) => "encoding",
    };
    tracing::warn!(target: TARGET, error_class, "attention terminal read failed");
    ResponseTargetError::Unavailable
}

pub(super) async fn response_terminal<'a>(
    host: &'a NativeAttentionHost,
    entry: &'a AttentionState,
    caller: &Caller,
) -> Result<Box<dyn ResponseTerminal + 'a>, ResponseTargetError> {
    let subject =
        AttentionSubject::parse(&entry.entry_id).ok_or(ResponseTargetError::NoTerminal)?;
    let Target {
        terminal,
        owner,
        provider,
    } = host
        .pool
        .transaction(None, async |tx| target(tx, subject).await)
        .await
        .map_err(|error| unavailable(&error))?
        .ok_or(ResponseTargetError::NoTerminal)?;
    let handles = host
        .terminal
        .as_ref()
        .ok_or(ResponseTargetError::Unavailable)?;
    let lease = handles
        .lease
        .current()
        .ok_or(ResponseTargetError::Unavailable)?;
    require_machine_owned(lease.effects().as_ref(), caller, terminal.machine_id)
        .await
        .map_err(|code| match code {
            "machine_not_found" => ResponseTargetError::MachineNotFound,
            "machine_ownership_unavailable" => ResponseTargetError::Unavailable,
            _ => ResponseTargetError::MachineNotOwned,
        })?;
    let remote = terminal.machine_id != host.machine_id;
    // The node reads its own pane, so only a local answer needs the detector here.
    let detector = if remote {
        None
    } else {
        Some(Detector::load(&host.pool, provider).await?)
    };
    let route = handles
        .route
        .resolve()
        .ok_or(ResponseTargetError::Unavailable)?;
    let answer = AnswerTerminal {
        pool: &host.pool,
        handles,
        entry,
        owner,
        pane: PaneIdentity::of(&terminal),
        lease: route
            .coordinator
            .lock_verified_submit_shared(terminal.id)
            .await,
        terminal,
        detector,
    };
    // The owner was checked before the lock, so prove that this is still that pane.
    answer.require_pane(&answer.pane).await?;
    Ok(Box::new(answer))
}

/// The provider's compiled manifest.
struct Detector {
    manifests: ManifestSet,
    provider: String,
}

impl Detector {
    async fn load(pool: &Pool, provider: String) -> Result<Self, ResponseTargetError> {
        let content: Option<String> = pool
            .transaction::<_, TransactionError, _>(None, async |tx| {
                let row = tx
                    .query_opt(
                        "SELECT content FROM detection_manifests WHERE provider_id = $1",
                        &[&provider],
                    )
                    .await?;
                Ok(row.map(|row| row.try_get(0)).transpose()?)
            })
            .await
            .map_err(|error| unavailable(&error.into()))?;
        let row = (
            provider.clone(),
            content.ok_or(ResponseTargetError::Unavailable)?,
        );
        let manifests = tokio::task::spawn_blocking(move || ManifestSet::from_rows(&[row]))
            .await
            .map_err(|_| ResponseTargetError::Unavailable)?;
        if manifests.for_provider(&provider).is_none() {
            return Err(ResponseTargetError::Unavailable);
        }
        Ok(Self {
            manifests,
            provider,
        })
    }
}

struct AnswerTerminal<'a> {
    pool: &'a Arc<Pool>,
    handles: &'a TerminalHandles,
    entry: &'a AttentionState,
    owner: AttentionSubject,
    /// The pane the caller was allowed to answer.
    pane: PaneIdentity,
    terminal: Terminal,
    lease: VerifiedSubmitLease<'static>,
    /// None for a terminal on another machine.
    detector: Option<Detector>,
}

impl AnswerTerminal<'_> {
    /// The row as stored now, while it is live and the entry's.
    async fn current(&self) -> Result<Terminal, ResponseTargetError> {
        self.pool
            .transaction(None, async |tx| repository::get(tx, self.terminal.id).await)
            .await
            .map_err(|error| unavailable(&error))?
            .filter(|terminal| takes_answers(terminal, self.owner))
            .ok_or(ResponseTargetError::NoTerminal)
    }

    async fn require_pane(&self, pane: &PaneIdentity) -> Result<(), ResponseTargetError> {
        if pane.is_live(&self.current().await?) {
            Ok(())
        } else {
            Err(ResponseTargetError::NoTerminal)
        }
    }

    /// The text of `terminal`'s pane, which is still that pane after the capture.
    async fn capture(&self, terminal: &Terminal) -> Result<String, ResponseTargetError> {
        let slot = terminal
            .locator
            .as_ref()
            .and_then(|locator| locator.get("host_terminal_id")?.as_str())
            .ok_or(ResponseTargetError::NoTerminal)?;
        let read = async {
            let mut control = self.handles.screen.open().await?;
            settled_snapshot(control.as_mut(), slot, PROMPT_PANE_BYTES, PROMPT_PANE_LINES).await
        };
        let Ok(Ok(snapshot)) = tokio::time::timeout(HOST_DEADLINE, read).await else {
            return Err(ResponseTargetError::NoTerminal);
        };
        self.require_pane(&PaneIdentity::of(terminal)).await?;
        Ok(snapshot.text)
    }

    /// Blocks the entry again with the prompt its terminal shows now, unless another writer has
    /// opened a newer episode.
    async fn detect(&self) -> Result<(), ResponseTargetError> {
        let Some(detector) = &self.detector else {
            return Ok(());
        };
        let pane = self.capture(&self.current().await?).await?;
        let manifest = detector.manifests.for_provider(&detector.provider);
        let Some(prompt) = PromptDetector::new(manifest).detect_prompt(&pane) else {
            return Ok(());
        };
        self.handles
            .attention
            .transition(AttentionTransition {
                entry_id: &self.entry.entry_id,
                run_id: self.entry.run_id.as_deref(),
                session_id: self.entry.session_id.as_deref(),
                state: Some("blocked"),
                reason: Some(prompt.kind.as_str()),
                kind: Some("actionable"),
                fingerprint: Some(&prompt.fingerprint),
                payload: Some(&prompt.to_payload()),
                expected_attention_id: Some(&self.entry.attention_id),
                ..AttentionTransition::default()
            })
            .await
            .map(drop)
            .map_err(|_| ResponseTargetError::Unavailable)
    }
}

fn step(answer: &AttentionAnswer) -> Step {
    let (kind, payload) = match answer {
        AttentionAnswer::Option(option) => (Kind::Text, option.to_string()),
        AttentionAnswer::Text(text) => (Kind::Text, text.clone()),
        AttentionAnswer::Key(key) => {
            let name = match key {
                AttentionKey::Enter => "enter",
                AttentionKey::Escape => "escape",
                AttentionKey::Tab => "tab",
                AttentionKey::Up => "up",
                AttentionKey::Down => "down",
            };
            (Kind::Key, name.to_owned())
        }
    };
    Step {
        kind,
        payload,
        submit: kind == Kind::Text,
    }
}

impl ResponseTerminal for AnswerTerminal<'_> {
    fn is_remote(&self) -> bool {
        self.detector.is_none()
    }

    fn fingerprint(&self) -> BoxFut<'_, Result<String, ResponseTargetError>> {
        Box::pin(async move { Ok(pane_fingerprint(&self.capture(&self.terminal).await?)) })
    }

    fn write<'a>(
        &'a self,
        action_key: &'a str,
        fingerprint: &'a str,
        answer: &'a AttentionAnswer,
    ) -> BoxFut<'a, ResponseWrite> {
        Box::pin(async move {
            let request = WriteRequest {
                terminal_id: self.terminal.id,
                action_key: action_key.into(),
                origin: Origin::Attention,
                step: step(answer),
                lease: None,
                idempotency_key: None,
                fence: None,
            };
            let same = |row: &Terminal| takes_answers(row, self.owner) && self.pane.is_live(row);
            let admitted = match self.lease.admit(request, &same).await {
                Ok(ControlFlow::Continue(admitted)) => admitted,
                Err(Refusal::Repository(error)) => {
                    unavailable(&error);
                    return ResponseWrite::Unavailable;
                }
                Ok(ControlFlow::Break(_)) | Err(_) => {
                    return ResponseWrite::Refused { node_code: None };
                }
            };
            let prompt = self.is_remote().then(|| PromptIdentity {
                attention_id: self.entry.attention_id.clone(),
                fingerprint: fingerprint.to_owned(),
            });
            match self.lease.deliver(admitted, prompt.as_ref()).await {
                Ok(Outcome::Delivered) => ResponseWrite::Delivered,
                Err(Refusal::Write(failure)) if failure.stage == Stage::None => {
                    ResponseWrite::Refused {
                        node_code: Some(failure.code),
                    }
                }
                _ => ResponseWrite::Indeterminate,
            }
        })
    }

    fn redetect(&self) -> BoxFut<'_, ()> {
        Box::pin(async move {
            // The answer already names its own refusal. The next scan reads this pane again.
            let _ = self.detect().await;
        })
    }
}

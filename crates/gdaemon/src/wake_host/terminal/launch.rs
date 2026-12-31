//! Ephemeral receipts for one authenticated local launch and its prompt submission.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use gobby_agents::capture::TerminalIncarnation;
use gobby_core::postgres_pool::FenceCapture;
use gobby_terminals::composer_ledger::ComposerRead;
use gobby_terminals::repository::{self, Backend, Ownership};
use gobby_terminals::write::Coordinator;
use gobby_terminals::write::verified_submit::{
    LaunchPromptMarker, VerifiedSubmitOutcome, VerifiedSubmitRequest, VerifiedWrite,
    VerifiedWriteGuard, launch_prompt_digest, launch_prompt_marker, sanitize_launch_prompt,
};
use gobby_terminals::write_api::{Fence, MAX_PASTE_BYTES};
use gobby_workflows::event::{HookEvent, SessionSource};
use tokio::sync::{Mutex, OwnedMutexGuard, TryLockError, watch};
use tokio::time::{Instant, timeout_at};

use super::{
    Arc, BoxFut, ComposerActivity, ComposerState, ForegroundProcess, NativeAttentionHost,
    PaneIdentity, PoisonError, State, StdMutex, Terminal, TerminalHandles, Uuid,
};
use crate::hub_launch::composition::LaunchIdentity;
use crate::wake_host::production::LedgerProbe;

pub(crate) const PROMPT_WINDOW: Duration = Duration::from_secs(45);
const LEDGER_CATCH_UP: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(crate) struct LaunchReceipts(StdMutex<HashMap<Uuid, Arc<ExpectedLaunch>>>);

struct ExpectedLaunch {
    identity: LaunchIdentity,
    source: SessionSource,
    resume: bool,
    fence: Fence,
    pool_fence: FenceCapture,
    start_materialization: Arc<Mutex<()>>,
    observations: watch::Sender<Observations>,
}

#[derive(Default)]
struct Observations {
    started: bool,
    armed_digest: Option<String>,
    submitted: bool,
}

pub(crate) struct LaunchRegistration<'a> {
    host: &'a NativeAttentionHost,
    launch: Arc<ExpectedLaunch>,
    coordinator: Arc<Coordinator>,
    path: Option<PathBuf>,
}

pub(crate) enum Delivery {
    Confirmed(LaunchProof),
    OperatorDraft(TerminalIncarnation),
    NotReady,
    FocusExpired,
    Unconfirmed(TerminalIncarnation),
}

pub(crate) struct LaunchProof {
    pub(crate) terminal: TerminalIncarnation,
    coordinator: Arc<Coordinator>,
    key: String,
    digest: String,
}

impl LaunchProof {
    pub(crate) async fn confirm_in(
        &self,
        tx: &gobby_core::postgres_pool::Transaction<'_>,
    ) -> Result<bool, gobby_terminals::write::Refusal> {
        self.coordinator
            .confirm_launch_prompt_in(tx, self.terminal.terminal_id, &self.key, &self.digest)
            .await
    }
}

impl Drop for LaunchRegistration<'_> {
    fn drop(&mut self) {
        self.host
            .launch_receipts
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.launch.identity.child_session_id);
        if let Some(path) = self.path.take() {
            retire_prompt(path);
        }
    }
}

impl NativeAttentionHost {
    pub(crate) fn has_active_launch_prompt(&self, identity: &LaunchIdentity) -> bool {
        self.launch_receipts.0.try_lock().map_or(true, |pending| {
            pending
                .get(&identity.child_session_id)
                .is_some_and(|launch| launch.identity == *identity)
        })
    }

    pub(crate) fn register_launch_prompt(
        &self,
        identity: &LaunchIdentity,
        source: SessionSource,
        resume: bool,
        pool_fence: FenceCapture,
    ) -> Option<LaunchRegistration<'_>> {
        if identity.machine_id != self.machine_id || identity.terminal_id.is_none() {
            return None;
        }
        let (coordinator, fence) = self.terminal.as_ref()?.route.capture_launch_route()?;
        pool_fence.with_current_binding(&self.pool, || ()).ok()?;
        let mut pending = self
            .launch_receipts
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let std::collections::hash_map::Entry::Vacant(entry) =
            pending.entry(identity.child_session_id)
        else {
            return None;
        };
        let launch = Arc::new(ExpectedLaunch {
            identity: identity.clone(),
            source,
            resume,
            fence,
            pool_fence,
            start_materialization: Arc::new(Mutex::new(())),
            observations: watch::Sender::new(Observations::default()),
        });
        entry.insert(Arc::clone(&launch));
        Some(LaunchRegistration {
            host: self,
            launch,
            coordinator,
            path: None,
        })
    }

    /// Serialize the owner check and materialization for an exact pending launch.
    pub(crate) fn try_lock_launch_start(
        &self,
        session: Uuid,
        project: Uuid,
        source: SessionSource,
        run: Uuid,
    ) -> Result<Option<OwnedMutexGuard<()>>, TryLockError> {
        let pending = self
            .launch_receipts
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        pending
            .get(&session)
            .filter(|launch| {
                launch.identity.project_id == project
                    && launch.identity.run_id == run
                    && launch.source == source
            })
            .map(|launch| Arc::clone(&launch.start_materialization).try_lock_owned())
            .transpose()
    }

    fn launch_for_event(
        &self,
        session: Uuid,
        project: Uuid,
        source: SessionSource,
        run: Uuid,
    ) -> Option<Arc<ExpectedLaunch>> {
        let launch = self
            .launch_receipts
            .0
            .try_lock()
            .ok()?
            .get(&session)
            .cloned()?;
        (launch.identity.project_id == project
            && launch.source == source
            && run == launch.identity.run_id
            && launch.fence.holds()
            && launch
                .pool_fence
                .with_current_binding(&self.pool, || ())
                .is_ok())
        .then_some(launch)
    }

    /// Called only with the bound row of an accepted local native start response.
    pub(crate) fn observe_launch_start(
        &self,
        session: Uuid,
        project: Uuid,
        event: &HookEvent,
        run: Uuid,
    ) {
        let Some(launch) = self.launch_for_event(session, project, event.source, run) else {
            return;
        };
        let expected_mode = if launch.resume { "resume" } else { "startup" };
        if event.data.get("source").and_then(serde_json::Value::as_str) == Some(expected_mode)
            && event.data.get("_synthetic_session_start").is_none()
            && event.metadata.get("_synthetic_session_start").is_none()
        {
            launch.observations.send_if_modified(|seen| {
                let first = !seen.started;
                seen.started = true;
                first
            });
        }
    }

    /// The admitted local provider hook supplies a digest, so the registry holds no prompt bytes.
    pub(crate) fn observe_launch_submit(
        &self,
        session: Uuid,
        project: Uuid,
        event: &HookEvent,
        run: Uuid,
    ) {
        let Some(launch) = self.launch_for_event(session, project, event.source, run) else {
            return;
        };
        let Some(prompt) = event.data.get("prompt").and_then(serde_json::Value::as_str) else {
            return;
        };
        let digest = launch_prompt_digest(prompt);
        launch.observations.send_if_modified(|seen| {
            if !seen.started || seen.submitted || seen.armed_digest.as_ref() != Some(&digest) {
                return false;
            }
            seen.submitted = true;
            true
        });
    }

    /// Whether the terminal's composer is proven empty. After a daemon start the ledger first
    /// catches up with the terminal host; one that does not in time proves nothing.
    pub(crate) async fn composer_proven_empty(&self, terminal: Uuid) -> bool {
        let Some(handles) = &self.terminal else {
            return false;
        };
        let key = terminal.to_string();
        let read = async {
            loop {
                let read = handles.ledger.lock().await.tracked_read_for_delivery(&key);
                if let Some(read) = read {
                    return read;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        tokio::time::timeout(LEDGER_CATCH_UP, read).await == Ok(ComposerRead::Empty)
    }

    pub(crate) async fn publish_launch_prompt_attention(
        &self,
        identity: &LaunchIdentity,
        reason: &str,
    ) -> bool {
        let Some(handles) = &self.terminal else {
            return false;
        };
        let session = identity.child_session_id.to_string();
        let run = identity.run_id.to_string();
        let entry = format!("launch-prompt:{session}:{run}");
        let message = if reason == "agent_running_without_launch_prompt_operator_draft" {
            "The pane contained an operator draft. Re-enter the launch prompt when ready."
        } else {
            "The previous daemon exited before dispatching the launch prompt. The pane is available."
        };
        let payload = serde_json::json!({
            "label": "Agent started without its prompt",
            "message": message,
            "terminal_id": identity.terminal_id,
        });
        handles
            .attention
            .transition(super::AttentionTransition {
                entry_id: &entry,
                run_id: Some(&run),
                session_id: Some(&session),
                state: Some("blocked"),
                reason: Some(reason),
                kind: Some("actionable"),
                fingerprint: Some(reason),
                payload: Some(&payload),
                // Missing rows are inserted. Existing episodes retain their state.
                expected_attention_id: Some("launch-prompt-insert-only"),
                ..super::AttentionTransition::default()
            })
            .await
            .is_ok_and(|result| result.current.is_some())
    }
}

impl LaunchRegistration<'_> {
    #[cfg(test)]
    pub(super) fn saw_start(&self) -> bool {
        self.launch.observations.borrow().started
    }

    pub(crate) fn attach_prompt(&mut self, path: PathBuf) {
        self.path = Some(path);
    }

    pub(crate) fn holds_authority(&self) -> bool {
        self.launch.fence.holds()
            && self
                .launch
                .pool_fence
                .with_current_binding(&self.host.pool, || ())
                .is_ok()
    }

    pub(crate) async fn deliver(&self, deadline: Instant) -> Delivery {
        let Some(id) = self.launch.identity.terminal_id else {
            return Delivery::NotReady;
        };
        let Some(handles) = self.host.terminal.as_ref() else {
            return Delivery::NotReady;
        };
        let mut events = self.launch.observations.subscribe();
        if !matches!(
            timeout_at(deadline, events.wait_for(|seen| seen.started)).await,
            Ok(Ok(_))
        ) {
            return Delivery::NotReady;
        }
        let identity = &self.launch.identity;
        let probe = LedgerProbe(Arc::clone(&handles.ledger));
        let leases = self.coordinator.leases();
        let mut focus_held = false;
        let ready = timeout_at(deadline, async {
            while self.launch.fence.holds() {
                focus_held = leases.focus_held(id).await;
                if focus_held {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                if let Some(terminal) = self.bound_terminal().await {
                    let ready = probe
                        .launch_prompt_ready(identity, Some(identity), &terminal)
                        .await;
                    let ready = ready || {
                        let composer = handles.composer(id).await;
                        composer.blocked_reason.is_none() && composer.state == ComposerState::Draft
                    };
                    if ready {
                        let lease = self.coordinator.lock_verified_submit_shared(id).await;
                        let terminal = self.bound_terminal().await?;
                        let composer = handles.composer(id).await;
                        focus_held = leases.focus_held(id).await;
                        if !focus_held {
                            return Some((lease, terminal, composer));
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            None
        })
        .await;
        let (lease, terminal, composer) = match ready {
            Ok(Some(ready)) => ready,
            Err(_) if focus_held => return Delivery::FocusExpired,
            _ => return Delivery::NotReady,
        };
        let key = format!("launch:{}", self.launch.identity.attempt_id);
        if composer.state == ComposerState::Draft && composer.blocked_reason.is_none() {
            let bound = TerminalIncarnation::from(&terminal);
            return if launch_prompt_marker(&terminal, &key) == Some(LaunchPromptMarker::Reserved) {
                Delivery::OperatorDraft(bound)
            } else {
                Delivery::Unconfirmed(bound)
            };
        }
        if composer.state != ComposerState::Empty || composer.blocked_reason.is_some() {
            return Delivery::NotReady;
        }
        let Some(path) = self.path.clone() else {
            return Delivery::NotReady;
        };
        let Ok(Ok(Some(mut text))) = timeout_at(
            deadline,
            tokio::task::spawn_blocking(move || consume_prompt(path)),
        )
        .await
        else {
            return Delivery::NotReady;
        };
        sanitize_launch_prompt(&mut text);
        if text.is_empty() {
            return Delivery::NotReady;
        }
        let digest = launch_prompt_digest(&text);
        let guard = LaunchGuard {
            registration: self,
            handles,
            pane: PaneIdentity::of(&terminal),
            composer,
            digest: &digest,
        };
        let attempt = timeout_at(
            deadline,
            lease.submit_launch_prompt(
                VerifiedSubmitRequest {
                    terminal_id: id,
                    action_key: key.clone(),
                    idempotency_key: self.launch.identity.attempt_id.to_string(),
                    text,
                },
                &*handles.probe,
                &guard,
            ),
        )
        .await;
        drop(lease);

        let uncertain = || Delivery::Unconfirmed(TerminalIncarnation::from(&terminal));
        match attempt {
            Ok(Ok(
                VerifiedSubmitOutcome::ComposerUnknown | VerifiedSubmitOutcome::ComposerOccupied,
            )) => {
                if let Ok(composer) = timeout_at(deadline, handles.composer(id)).await
                    && composer.state == ComposerState::Draft
                    && composer.blocked_reason.is_none()
                    && let Ok(Some(row)) = timeout_at(deadline, self.bound_terminal()).await
                    && launch_prompt_marker(&row, &key) == Some(LaunchPromptMarker::Reserved)
                {
                    return Delivery::OperatorDraft(TerminalIncarnation::from(&terminal));
                }
                return Delivery::NotReady;
            }
            Ok(Ok(VerifiedSubmitOutcome::Verified)) => {}
            _ => return uncertain(),
        }
        if !matches!(
            timeout_at(deadline, events.wait_for(|seen| seen.submitted)).await,
            Ok(Ok(_))
        ) {
            return uncertain();
        }
        Delivery::Confirmed(LaunchProof {
            terminal: TerminalIncarnation::from(&terminal),
            coordinator: Arc::clone(&self.coordinator),
            key,
            digest,
        })
    }

    pub(crate) fn retire_artifact(&mut self) {
        if let Some(path) = self.path.take() {
            retire_prompt(path);
        }
    }

    async fn bound_terminal(&self) -> Option<Terminal> {
        let id = self.launch.identity.terminal_id?;
        let row = self
            .host
            .pool
            .read_snapshot(async |tx| repository::get(tx, id).await)
            .await
            .ok()??;
        self.matches_terminal(&row).then_some(row)
    }

    fn matches_terminal(&self, terminal: &Terminal) -> bool {
        let launch = &self.launch.identity;
        launch.terminal_id == Some(terminal.id)
            && terminal.session_id == Some(launch.child_session_id)
            && terminal.agent_run_id == Some(launch.run_id)
            && terminal.machine_id == launch.machine_id
            && terminal.project_id == launch.project_id
            && terminal.backend == Backend::Native
            && terminal.ownership == Ownership::Gobby
            && terminal.state == State::Live
    }
}

struct LaunchGuard<'a, 'host> {
    registration: &'a LaunchRegistration<'host>,
    handles: &'a TerminalHandles,
    pane: PaneIdentity,
    composer: ComposerActivity,
    digest: &'a str,
}

impl VerifiedWriteGuard for LaunchGuard<'_, '_> {
    fn allows<'a>(&'a self, terminal: &'a Terminal, write: VerifiedWrite) -> BoxFut<'a, bool> {
        Box::pin(async move {
            let registration = self.registration;
            let pool = &registration.host.pool;
            if !matches!(write, VerifiedWrite::Paste | VerifiedWrite::Enter)
                || !registration.holds_authority()
                || !registration.matches_terminal(terminal)
                || !self.pane.is_live(terminal)
                || registration
                    .coordinator
                    .leases()
                    .focus_held(terminal.id)
                    .await
                || !matches!(
                    self.handles.foreground.foreground(terminal).await,
                    ForegroundProcess::AgentCli
                )
            {
                return false;
            }
            pool.fenced_transaction(None, async |tx| repository::get(tx, terminal.id).await)
                .await
                .is_ok_and(|row| {
                    row.is_some_and(|current| {
                        self.pane.is_live(&current) && registration.matches_terminal(&current)
                    })
                })
                && self.handles.composer(terminal.id).await == self.composer
                && registration.holds_authority()
        })
    }

    fn before_dispatch(&self, write: VerifiedWrite) {
        if matches!(write, VerifiedWrite::Enter) {
            self.registration.launch.observations.send_modify(|seen| {
                seen.armed_digest = Some(self.digest.to_owned());
            });
        }
    }
}

#[cfg(unix)]
fn consume_prompt(path: PathBuf) -> Option<String> {
    use std::io::Read;

    let file = crate::nodes::agents::launch::open_private_prompt(&path).ok()?;
    std::fs::remove_file(path).ok()?;
    let mut text = String::new();
    file.take(MAX_PASTE_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= MAX_PASTE_BYTES).then_some(text)
}

#[cfg(not(unix))]
fn consume_prompt(_path: PathBuf) -> Option<String> {
    None
}

fn retire_prompt(path: PathBuf) {
    if let Err(error) = std::fs::remove_file(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(
            reason = "launch_prompt_cleanup_failed",
            "Launch prompt cleanup failed"
        );
    }
}

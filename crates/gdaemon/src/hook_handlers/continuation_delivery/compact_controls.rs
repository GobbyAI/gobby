//! Provider-specific terminal controls used during a staged compact.

use std::{path::PathBuf, time::Duration};

use gobby_core::route_family::BoxFut;
use gobby_sessions::tail_cursor::{TailCursor, TurnObservation, TurnObserver};
use gobby_sessions::transcript_service::HubTranscripts;
use gobby_terminals::composer_ledger::ComposerRead;
use gobby_terminals::repository::Terminal;
use gobby_terminals::write::verified_submit::{
    ComposerKey, VerifiedSubmitRequest, VerifiedWrite, VerifiedWriteGuard,
};
use gobby_terminals::write::{Delivery, Refusal};
use gobby_workflows::event::SessionSource;
use tokio::time::{Instant, sleep, timeout_at};

use super::compact_composer::NativeCompactComposer;
use super::{ComposerAttempt, ContinuationHost, NativeAttempt, TurnState};
use crate::hook_handoff_delivery::command::{InterruptFailure, Submission};
use crate::pane_detection::{PROMPT_PANE_BYTES, PROMPT_PANE_LINES};
use crate::run_terminal::settled_snapshot;

// Match the Python compact turn settle and interrupt observation windows.
const NATURAL_WAIT: Duration = Duration::from_secs(30);
const INTERRUPT_WINDOW: Duration = Duration::from_secs(36);
const SETTLE_POLL: Duration = Duration::from_millis(250);
const INTERRUPT_POLL: Duration = Duration::from_millis(50);
const DROID_CONFIRM_WAIT: Duration = Duration::from_secs(5);

impl TurnState {
    pub(super) fn compact_writable(&self) -> bool {
        self.writable() || (self.status == "interrupted" && !self.has_input_or_approval_wait)
    }
}

pub(crate) async fn open_compact_cursor(
    source: SessionSource,
    transcript: Option<(HubTranscripts, PathBuf)>,
) -> Option<(&'static str, TailCursor)> {
    if !matches!(source, SessionSource::Codex | SessionSource::Droid) {
        return None;
    }
    let (transcripts, path) = transcript?;
    let source = source.as_str();
    let cursor = tokio::task::spawn_blocking(move || {
        TailCursor::at_eof(&transcripts.folders, source, Some(&path))
    })
    .await
    .ok()?
    .ok()?;
    Some((source, cursor))
}

impl NativeCompactComposer {
    pub(super) async fn prepare_turn(&self) -> Result<bool, InterruptFailure> {
        let Some(initial) = self.current_turn().await else {
            return Ok(false);
        };
        let generation = *self.baseline.get_or_init(|| initial.generation);
        if self
            .wait_for_settlement(generation, Instant::now() + NATURAL_WAIT)
            .await?
        {
            return Ok(true);
        }

        let source = self.target.source;
        let Some((transcripts, path)) = self.transcript.clone() else {
            return Err(InterruptFailure::ObservationUnavailable);
        };
        let source_name = source.as_str();
        let mut observer = tokio::task::spawn_blocking(move || {
            TurnObserver::open(
                &transcripts.folders,
                source_name,
                Some(&path),
                TurnObservation::Interrupt,
            )
        })
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .ok_or(InterruptFailure::ObservationUnavailable)?;
        let presses: u32 = if source == SessionSource::Codex { 1 } else { 3 };
        for press in 0..presses {
            let Some(turn) = self.current_turn().await else {
                return Err(InterruptFailure::Unconfirmed);
            };
            if turn.generation != generation {
                return Err(InterruptFailure::Unconfirmed);
            }
            if turn.status != "active" {
                return self
                    .wait_for_settlement(generation, Instant::now() + SETTLE_POLL * 2)
                    .await;
            }

            let delivered = self.press_interrupt(generation, press).await?;
            let deadline = Instant::now() + INTERRUPT_WINDOW / presses;
            let mut next_turn_poll = Instant::now();
            let mut prior_settled = false;
            while Instant::now() < deadline && !*self.shutdown.borrow() {
                if Instant::now() >= next_turn_poll {
                    let turn = timeout_at(deadline, self.current_turn())
                        .await
                        .ok()
                        .flatten();
                    let turn = turn
                        .filter(|turn| turn.generation == generation)
                        .ok_or(InterruptFailure::Unconfirmed)?;
                    let settled = turn.status != "active";
                    if settled && prior_settled {
                        return Ok(true);
                    }
                    prior_settled = settled;
                    next_turn_poll = Instant::now() + SETTLE_POLL;
                }
                let (returned, observation) = timeout_at(
                    deadline,
                    tokio::task::spawn_blocking(move || {
                        let observation = observer.observe();
                        (observer, observation)
                    }),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .ok_or(InterruptFailure::ObservationUnavailable)?;
                observer = returned;
                match observation {
                    Some(true) => {
                        if self.wait_for_settlement(generation, deadline).await? {
                            return Ok(true);
                        }
                        return Err(InterruptFailure::Unconfirmed);
                    }
                    Some(false) => sleep(INTERRUPT_POLL).await,
                    None => return Err(InterruptFailure::ObservationUnavailable),
                }
            }
            if !delivered {
                break;
            }
        }
        if self
            .wait_for_settlement(generation, Instant::now() + SETTLE_POLL * 2)
            .await?
        {
            Ok(true)
        } else {
            Err(InterruptFailure::Unconfirmed)
        }
    }

    async fn current_turn(&self) -> Option<TurnState> {
        if *self.shutdown.borrow() || self.claim.get().is_none() {
            return None;
        }
        self.host()
            .turn(&self.target)
            .await
            .ok()
            .flatten()
            .filter(TurnState::compact_writable)
    }

    async fn wait_for_settlement(
        &self,
        generation: i64,
        deadline: Instant,
    ) -> Result<bool, InterruptFailure> {
        let mut prior_settled = false;
        loop {
            let Ok(turn) = timeout_at(deadline, self.current_turn()).await else {
                return Ok(false);
            };
            let turn = turn
                .filter(|turn| turn.generation == generation)
                .ok_or(InterruptFailure::Unconfirmed)?;
            let settled = turn.status != "active";
            if settled && prior_settled {
                return Ok(true);
            }
            prior_settled = settled;
            if timeout_at(deadline, sleep(SETTLE_POLL)).await.is_err() || Instant::now() >= deadline
            {
                return Ok(false);
            }
        }
    }

    async fn press_interrupt(&self, generation: i64, press: u32) -> Result<bool, InterruptFailure> {
        let host = self.host();
        let attempt = host
            .acquire_native(&self.target, Some(generation))
            .await
            .ok()
            .flatten()
            .ok_or(InterruptFailure::Unconfirmed)?;
        let require_empty = self.target.source == SessionSource::Grok;
        let key = if require_empty {
            ComposerKey::InterruptCtrlC
        } else {
            ComposerKey::InterruptEscape
        };
        let action = format!("{}:interrupt:{press}", self.request.action_key);
        let request = VerifiedSubmitRequest {
            terminal_id: self.request.terminal_id,
            idempotency_key: action.clone(),
            action_key: action,
            text: self.request.text.clone(),
        };
        let guard = InterruptGuard {
            attempt: &attempt,
            composer: self,
            require_empty,
        };
        match attempt
            .lease
            .composer_key(&request, key, host.probe, &guard)
            .await
        {
            Ok(Some(Delivery::Delivered)) => Ok(true),
            Ok(Some(Delivery::Uncertain { .. })) | Err(Refusal::Write(_)) => Ok(false),
            _ => Err(InterruptFailure::Unconfirmed),
        }
    }

    pub(super) async fn droid_modal(
        &self,
        attempt: &NativeAttempt<'_>,
        after_submit: bool,
    ) -> Option<bool> {
        if *self.shutdown.borrow() {
            return None;
        }
        let slot = attempt
            .terminal
            .locator
            .as_ref()?
            .get("host_terminal_id")?
            .as_str()?;
        let read = async {
            let mut control = self.screen.open().await?;
            settled_snapshot(control.as_mut(), slot, PROMPT_PANE_BYTES, PROMPT_PANE_LINES).await
        };
        let snapshot = tokio::time::timeout(DROID_CONFIRM_WAIT, read)
            .await
            .ok()?
            .ok()?;
        let writable = if after_submit {
            let current = attempt.host.terminal().await.ok().flatten()?;
            attempt.same_pane(&current)
                && self.current_turn().await.is_some_and(|turn| {
                    turn.writable() && Some(turn.generation) == attempt.baseline
                })
        } else {
            attempt.writable().await
        };
        writable.then(|| is_droid_modal(&snapshot.text))
    }

    pub(super) async fn confirm_droid_modal(&self, attempt: &NativeAttempt<'_>) -> Submission {
        let deadline = Instant::now() + DROID_CONFIRM_WAIT;
        let visible = timeout_at(deadline, async {
            loop {
                if *self.shutdown.borrow() {
                    return false;
                }
                if self.droid_modal(attempt, true).await == Some(true) {
                    return true;
                }
                sleep(SETTLE_POLL).await;
            }
        })
        .await;
        if !matches!(visible, Ok(true)) {
            return Submission::Submitted;
        }
        let action = format!("{}:droid-confirm", self.request.action_key);
        let request = VerifiedSubmitRequest {
            terminal_id: self.request.terminal_id,
            idempotency_key: action.clone(),
            action_key: action,
            text: self.request.text.clone(),
        };
        let guard = DroidModalGuard {
            attempt,
            composer: self,
            deadline,
        };
        match attempt
            .lease
            .composer_key(
                &request,
                ComposerKey::ConfirmCompact,
                attempt.host.probe,
                &guard,
            )
            .await
        {
            Ok(Some(Delivery::Delivered)) => Submission::Submitted,
            _ => Submission::Unconfirmed,
        }
    }
}

fn is_droid_modal(screen: &str) -> bool {
    screen.lines().any(|line| {
        line.trim_matches(|c: char| {
            c.is_whitespace()
                || matches!(c, '│' | '─' | '╭' | '╮' | '┌' | '┐' | '┃' | '━' | '┏' | '┓')
        }) == "Confirm /compress"
    })
}

struct InterruptGuard<'a> {
    attempt: &'a NativeAttempt<'a>,
    composer: &'a NativeCompactComposer,
    require_empty: bool,
}

impl VerifiedWriteGuard for InterruptGuard<'_> {
    fn allows<'a>(&'a self, terminal: &'a Terminal, write: VerifiedWrite) -> BoxFut<'a, bool> {
        Box::pin(async move {
            matches!(write, VerifiedWrite::Control)
                && self.attempt.same_pane(terminal)
                && self.composer.current_turn().await.is_some_and(|turn| {
                    turn.status == "active" && Some(turn.generation) == self.attempt.baseline
                })
                && (!self.require_empty || self.attempt.read_ledger().await == ComposerRead::Empty)
        })
    }
}

struct DroidModalGuard<'a> {
    attempt: &'a NativeAttempt<'a>,
    composer: &'a NativeCompactComposer,
    deadline: Instant,
}

impl VerifiedWriteGuard for DroidModalGuard<'_> {
    fn allows<'a>(&'a self, terminal: &'a Terminal, write: VerifiedWrite) -> BoxFut<'a, bool> {
        Box::pin(async move {
            matches!(write, VerifiedWrite::Control)
                && self.attempt.same_pane(terminal)
                && matches!(
                    timeout_at(self.deadline, self.composer.droid_modal(self.attempt, true)).await,
                    Ok(Some(true))
                )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::is_droid_modal;

    #[test]
    fn modal_title_can_be_drawn_in_the_border() {
        assert!(is_droid_modal("\n│   Confirm /compress   │\n"));
        assert!(is_droid_modal("╭─ Confirm /compress ─╮"));
        assert!(!is_droid_modal(
            "Waiting for Confirm /compress in another pane"
        ));
    }
}

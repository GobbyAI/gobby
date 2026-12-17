//! Pane capture and output polling for the dormant workspace operations.

use std::borrow::Cow;
use std::future::Future;
use std::time::Duration;

use gobby_core::postgres_pool::Pool;
use regex::{Regex, RegexBuilder};
use regex_syntax::ast::{self, AssertionKind, Ast, ErrorKind, Visitor, parse::Parser};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::repository::{self as terminals, State, Terminal};
use crate::write::verified_submit::{ComposerProbe, VerifiedSubmitOutcome, VerifiedSubmitRequest};
use crate::write::{Coordinator, Origin, Outcome, Refusal, Step, WriteRequest};

use super::{model, repository};

const READ_LINES: i64 = 50;
const WAIT_LINES: i64 = 200;
const WAIT_FAILURE_LIMIT: usize = 3;
const MAX_PATTERN_SIZE: usize = 2048;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneSnapshot {
    pub text: String,
    pub truncated: bool,
    pub dropped_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
}

#[derive(Debug)]
pub enum PaneCaptureError {
    Unavailable,
    Failed(String),
}

/// Terminal capture is supplied by the daemon effect owner.
pub trait PaneCapture: Sync {
    fn capture(
        &self,
        terminal: Uuid,
        lines: i64,
    ) -> impl Future<Output = Result<PaneSnapshot, PaneCaptureError>> + Send;
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct PaneIoError {
    pub code: &'static str,
    pub reason: Cow<'static, str>,
}

impl PaneIoError {
    fn new(code: &'static str, reason: impl Into<Cow<'static, str>>) -> Self {
        Self {
            code,
            reason: reason.into(),
        }
    }
}

impl From<model::Error> for PaneIoError {
    fn from(error: model::Error) -> Self {
        Self::new(error.code(), error.to_string())
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneWaitState {
    Matched,
    Timeout,
    PaneLost,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct PaneWaitResult {
    pub matched: bool,
    pub reason: PaneWaitState,
    pub snapshot: Option<PaneSnapshot>,
}

impl PaneWaitResult {
    fn new(reason: PaneWaitState, snapshot: Option<PaneSnapshot>) -> Self {
        Self {
            matched: reason == PaneWaitState::Matched,
            reason,
            snapshot,
        }
    }
}

pub struct PaneWaitOptions<'a> {
    pub pattern: &'a str,
    pub timeout_seconds: f64,
    pub poll_interval_seconds: f64,
}

/// Internal workspace service. The caller supplies its verified terminal scope check.
pub struct WorkspacePaneIo<'a, C> {
    pub pool: &'a Pool,
    pub local_machine: Uuid,
    pub capture: &'a C,
}

pub(super) struct PaneTarget {
    pub(super) pane_id: Uuid,
    pub(super) terminal: Terminal,
}

impl PaneTarget {
    pub(super) fn require_admitted(self, admitted: bool) -> Result<Self, PaneIoError> {
        if !admitted {
            return Err(PaneIoError::new(
                "forbidden",
                format!(
                    "Terminal {} is outside the actor's project and agent tree",
                    self.terminal.id
                ),
            ));
        }
        Ok(self)
    }

    fn has_live_binding(&self, other: &Self) -> bool {
        let initial = &self.terminal;
        let current = &other.terminal;
        self.pane_id == other.pane_id
            && matches!(current.state, State::Live | State::Pending)
            && initial.id == current.id
            && initial.machine_id == current.machine_id
            && initial.project_id == current.project_id
            && initial.session_id == current.session_id
            && initial.agent_run_id == current.agent_run_id
            && initial.ownership == current.ownership
            && initial.backend == current.backend
            && initial.attempt_generation == current.attempt_generation
            && initial.attempt_started_at == current.attempt_started_at
            && initial.host_epoch == current.host_epoch
            && initial.locator_key == current.locator_key
            && initial.locator == current.locator
    }
}

impl<C: PaneCapture> WorkspacePaneIo<'_, C> {
    async fn terminal(
        &self,
        pane: &str,
        admits: impl AsyncFn(&Terminal) -> bool,
    ) -> Result<PaneTarget, PaneIoError> {
        let target = self.local_terminal(pane).await?;
        let admitted = admits(&target.terminal).await;
        target.require_admitted(admitted)
    }

    pub(super) async fn local_terminal(&self, pane: &str) -> Result<PaneTarget, PaneIoError> {
        let pane = repository::resolve(self.pool, self.local_machine, pane)
            .await?
            .require_local(self.local_machine)?
            .into_pane(pane)?;
        let missing = || PaneIoError::new("not_found", format!("Pane {} has no terminal", pane.id));
        let terminal = fetch_terminal(self.pool, pane.terminal_id.ok_or_else(&missing)?)
            .await?
            .ok_or_else(missing)?;
        let local = terminal.machine_id == self.local_machine;
        PaneTarget {
            pane_id: pane.id,
            terminal,
        }
        .require_admitted(local)
    }

    pub(super) async fn current_binding(
        &self,
        pinned: &PaneTarget,
    ) -> Result<Option<PaneTarget>, PaneIoError> {
        match self.local_terminal(&pinned.pane_id.to_string()).await {
            Ok(current) if pinned.has_live_binding(&current) => Ok(Some(current)),
            Ok(_) => Ok(None),
            Err(error) if matches!(error.code, "not_found" | "forbidden" | "invalid_op") => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Submits text for an admitted pane. Retry with the same resolved key and text.
    pub async fn submit_text(
        &self,
        pane: &str,
        text: &str,
        idempotency_key: &str,
        coordinator: &Coordinator,
        probe: &dyn ComposerProbe,
        admits: impl AsyncFn(&Terminal) -> bool,
    ) -> Result<VerifiedSubmitOutcome, PaneIoError> {
        Self::submit_to(
            self.terminal(pane, admits),
            text,
            idempotency_key,
            coordinator,
            probe,
        )
        .await
    }

    pub(super) async fn submit_to(
        target: impl Future<Output = Result<PaneTarget, PaneIoError>>,
        text: &str,
        idempotency_key: &str,
        coordinator: &Coordinator,
        probe: &dyn ComposerProbe,
    ) -> Result<VerifiedSubmitOutcome, PaneIoError> {
        validate_idempotency_key(idempotency_key)?;
        let PaneTarget { pane_id, terminal } = target.await?;
        coordinator
            .submit_verified(
                VerifiedSubmitRequest {
                    terminal_id: terminal.id,
                    action_key: action_key(pane_id, idempotency_key),
                    idempotency_key: idempotency_key.to_owned(),
                    text: text.to_owned(),
                },
                probe,
            )
            .await
            .map_err(write_error)
    }

    pub(super) async fn write_step(
        target: impl Future<Output = Result<PaneTarget, PaneIoError>>,
        step: Step,
        idempotency_key: &str,
        named_key: Option<&str>,
        coordinator: &Coordinator,
    ) -> Result<Outcome, PaneIoError> {
        validate_idempotency_key(idempotency_key)?;
        let PaneTarget { pane_id, terminal } = target.await?;
        coordinator
            .write(WriteRequest {
                terminal_id: terminal.id,
                action_key: action_key(pane_id, idempotency_key),
                origin: Origin::Daemon,
                step,
                lease: None,
                idempotency_key: Some(idempotency_key.to_owned()),
                fence: None,
            })
            .await
            .map_err(|error| {
                if let Some(key) = named_key
                    && matches!(&error, Refusal::Write(failure) if failure.code == "invalid_key")
                {
                    return PaneIoError::new(
                        "invalid_op",
                        format!("Unsupported named key for managed terminal: {key}"),
                    );
                }
                write_error(error)
            })
    }

    pub async fn read(
        &self,
        pane: &str,
        lines: Option<i64>,
        admits: impl AsyncFn(&Terminal) -> bool,
    ) -> Result<PaneSnapshot, PaneIoError> {
        let lines = lines.unwrap_or(READ_LINES);
        if lines < 1 {
            return Err(PaneIoError::new(
                "invalid_op",
                format!("Pane read lines must be positive, not {lines}"),
            ));
        }
        let PaneTarget { terminal, .. } = self.terminal(pane, admits).await?;
        self.capture
            .capture(terminal.id, lines)
            .await
            .map_err(|_| PaneIoError::new("terminal_failed", "Pane read failed"))
    }

    /// Polls capture for the workspace wait operation. The public route stays proxied
    /// while the matcher interruption and CPU-budget contract is unresolved.
    pub async fn wait(
        &self,
        pane: &str,
        options: PaneWaitOptions<'_>,
        admits: impl AsyncFn(&Terminal) -> bool,
    ) -> Result<PaneWaitResult, PaneIoError> {
        let start = tokio::time::Instant::now();
        self.wait_with_clock(
            pane,
            options,
            admits,
            || start.elapsed(),
            async |duration| tokio::time::sleep(duration).await,
        )
        .await
    }

    pub(super) async fn wait_with_clock(
        &self,
        pane: &str,
        options: PaneWaitOptions<'_>,
        admits: impl AsyncFn(&Terminal) -> bool,
        elapsed: impl Fn() -> Duration,
        sleep: impl AsyncFnMut(Duration),
    ) -> Result<PaneWaitResult, PaneIoError> {
        let matcher = wait_matcher(&options)?;
        let PaneTarget { terminal, .. } = self.terminal(pane, admits).await?;
        self.poll_wait(terminal.id, options, matcher, elapsed, sleep, || {
            std::future::ready(Ok(None))
        })
        .await
    }

    pub(super) async fn wait_for_admitted<F>(
        &self,
        terminal_id: Uuid,
        options: PaneWaitOptions<'_>,
        still_admitted: impl Fn() -> F,
    ) -> Result<PaneWaitResult, PaneIoError>
    where
        F: Future<Output = Result<Option<bool>, PaneIoError>>,
    {
        let matcher = wait_matcher(&options)?;
        let start = tokio::time::Instant::now();
        self.poll_wait(
            terminal_id,
            options,
            matcher,
            || start.elapsed(),
            tokio::time::sleep,
            still_admitted,
        )
        .await
    }

    async fn poll_wait<F>(
        &self,
        terminal_id: Uuid,
        options: PaneWaitOptions<'_>,
        matcher: Matcher,
        elapsed: impl Fn() -> Duration,
        mut sleep: impl AsyncFnMut(Duration),
        still_admitted: impl Fn() -> F,
    ) -> Result<PaneWaitResult, PaneIoError>
    where
        F: Future<Output = Result<Option<bool>, PaneIoError>>,
    {
        let interval = Duration::from_secs_f64(options.poll_interval_seconds.clamp(0.1, 30.0));

        let deadline =
            elapsed() + Duration::from_secs_f64(options.timeout_seconds.clamp(0.0, 300.0));
        let mut failures = 0;
        loop {
            if still_admitted().await? == Some(false) {
                return Ok(PaneWaitResult::new(PaneWaitState::PaneLost, None));
            }
            let snapshot = self.capture.capture(terminal_id, WAIT_LINES).await.ok();
            let admitted = still_admitted().await?;
            if admitted == Some(false) {
                return Ok(PaneWaitResult::new(PaneWaitState::PaneLost, None));
            }
            if let Some(capture) = &snapshot {
                failures = 0;
                if matcher.is_match(&capture.text) {
                    return Ok(PaneWaitResult::new(PaneWaitState::Matched, snapshot));
                }
            }
            if admitted.is_none()
                && !fetch_terminal(self.pool, terminal_id)
                    .await?
                    .is_some_and(|terminal| matches!(terminal.state, State::Live | State::Pending))
            {
                return Ok(PaneWaitResult::new(PaneWaitState::PaneLost, snapshot));
            }

            if snapshot.is_none() {
                failures += 1;
                if failures == WAIT_FAILURE_LIMIT {
                    return Err(PaneIoError::new(
                        "terminal_failed",
                        "terminal capture failed three consecutive times",
                    ));
                }
            }
            let remaining = deadline.saturating_sub(elapsed());
            if remaining.is_zero() {
                return Ok(PaneWaitResult::new(PaneWaitState::Timeout, snapshot));
            }
            sleep(interval.min(remaining)).await;
        }
    }
}

fn validate_idempotency_key(key: &str) -> Result<(), PaneIoError> {
    if key.is_empty()
        || key.len() > 128
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
    {
        return Err(PaneIoError::new(
            "invalid_op",
            "idempotency_key must be 1 to 128 characters from [A-Za-z0-9._:-]",
        ));
    }
    Ok(())
}

fn action_key(pane: Uuid, key: &str) -> String {
    format!("workspace-pane-send:{pane}:{key}")
}

fn write_error(error: Refusal) -> PaneIoError {
    match error {
        Refusal::IdempotencyConflict => PaneIoError::new(
            "invalid_op",
            "idempotency key was already used with a different payload",
        ),
        _ => PaneIoError::new("terminal_failed", "Pane write failed"),
    }
}

fn wait_matcher(options: &PaneWaitOptions<'_>) -> Result<Matcher, PaneIoError> {
    if !(options.timeout_seconds.is_finite() && options.poll_interval_seconds.is_finite()) {
        return Err(PaneIoError::new(
            "invalid_op",
            "Wait durations must be finite numbers",
        ));
    }
    Matcher::new(options.pattern)
}

async fn fetch_terminal(pool: &Pool, id: Uuid) -> Result<Option<Terminal>, PaneIoError> {
    pool.transaction(None, async |tx| terminals::get(tx, id).await)
        .await
        .map_err(|_| PaneIoError::new("terminal_failed", "Pane terminal lookup failed"))
}

struct Matcher(Regex);

impl Matcher {
    fn new(pattern: &str) -> Result<Self, PaneIoError> {
        if pattern.is_empty()
            || pattern.chars().take(MAX_PATTERN_SIZE + 1).count() > MAX_PATTERN_SIZE
        {
            return Err(PaneIoError::new(
                "invalid_op",
                "Pattern must contain 1 to 2048 characters",
            ));
        }
        let syntax = Parser::new().parse(pattern).map_err(|error| {
            let reason = match error.kind() {
                ErrorKind::UnsupportedLookAround => {
                    "Invalid regular expression: lookaround is not supported"
                }
                ErrorKind::UnsupportedBackreference => {
                    "Invalid regular expression: backreferences are not supported"
                }
                ErrorKind::FlagUnrecognized
                    if pattern[..error.span().start.offset].ends_with("(?")
                        && pattern[error.span().start.offset..].starts_with("P=") =>
                {
                    "Invalid regular expression: backreferences are not supported"
                }
                ErrorKind::EscapeUnrecognized
                    if pattern[error.span().start.offset..].starts_with(r"\g<") =>
                {
                    "Invalid regular expression: backreferences are not supported"
                }
                _ => "Invalid regular expression",
            };
            PaneIoError::new("invalid_op", reason)
        })?;
        ast::visit(&syntax, RejectAbsoluteEnd)?;
        RegexBuilder::new(pattern)
            .multi_line(true)
            .build()
            .map(Self)
            .map_err(|_| PaneIoError::new("invalid_op", "Invalid regular expression"))
    }

    fn is_match(&self, text: &str) -> bool {
        // Python's terminal `$` can also match just before the final LF.
        self.0.is_match(text)
            || text
                .strip_suffix('\n')
                .is_some_and(|without_final_lf| self.0.is_match(without_final_lf))
    }
}

struct RejectAbsoluteEnd;

impl Visitor for RejectAbsoluteEnd {
    type Output = ();
    type Err = PaneIoError;

    fn finish(self) -> Result<(), PaneIoError> {
        Ok(())
    }

    fn visit_pre(&mut self, ast: &Ast) -> Result<(), PaneIoError> {
        if matches!(ast, Ast::Assertion(assertion) if assertion.kind == AssertionKind::EndText) {
            return Err(PaneIoError::new(
                "invalid_op",
                "Invalid regular expression: absolute end anchor \\z is not supported",
            ));
        }
        Ok(())
    }
}

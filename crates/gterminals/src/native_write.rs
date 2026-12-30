//! The Native write runtime: the coordinator's [`Runtime`] and
//! [`BatchRuntime`] over an authenticated host connection of its own. It
//! mirrors `NativeTerminalRuntime._write` and `write_batch` in
//! `src/gobby/terminals/native_runtime.py`.

#[cfg(unix)]
use std::{sync::Arc, time::Duration};

#[cfg(unix)]
use serde_json::Value;
#[cfg(unix)]
use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(unix)]
use tokio::sync::Mutex;
#[cfg(unix)]
use tokio::time::{Instant, timeout_at};

#[cfg(unix)]
use crate::composer_ledger::{BlockReason, ComposerLedger, WriteGuard, saver::ComposerSaver};
#[cfg(unix)]
use crate::control::{
    ControlClient, ControlError, WriteBatchOp, WriteBatchTarget, WriteKind, WriteLimits,
    WriteRequest,
};
#[cfg(not(unix))]
use crate::host::HostFailure;
use crate::host::HostOptions;
#[cfg(unix)]
use crate::host::open_control;
use crate::repository::Terminal;
#[cfg(unix)]
use crate::write::Kind;
use crate::write::{
    BatchResult, BatchRuntime, BatchTarget, BoxFuture, Delivery, Runtime, Stage, Step, WriteFailure,
};
#[cfg(unix)]
use crate::write_api::MAX_PASTE_BYTES;

/// `TEXT_ENTER_DELAY_SECONDS` (`src/gobby/terminals/native_runtime.py`): the
/// pause between submitted text and its Enter.
#[cfg(unix)]
const ENTER_DELAY: Duration = Duration::from_secs(1);

/// `NATIVE_PASTE_THRESHOLD_CHARS` (`native_runtime.py`): batch text with more
/// characters goes out as one paste.
#[cfg(unix)]
const PASTE_THRESHOLD_CHARS: usize = 2_000;

/// `PASTE_SUBMIT_DELAY_MS` (`native_runtime.py`): a Return that submits a
/// paste arrives in its own read, after the paste.
#[cfg(unix)]
const PASTE_SUBMIT_DELAY_MS: u64 = 15;

#[cfg(unix)]
const COMPOSER_RECEIPT_TIMEOUT: Duration = Duration::from_secs(5);

/// gterm refuses batches with a longer summed delay per target.
#[cfg(unix)]
const MAX_BATCH_TARGET_DELAY_MS: u64 = 5_000;

/// Ledger refusals after which `ControlClient` must be discarded.
#[cfg(unix)]
const DISCARDING_ERRORS: &[&str] = &["operation_expired", "operation_conflict"];

#[cfg(unix)]
struct Connection {
    client: ControlClient<UnixStream>,
    epoch: String,
}

/// Writes to Native rows through one connection, reopened after a loss.
pub struct NativeWrite {
    #[cfg(unix)]
    options: HostOptions,
    #[cfg(unix)]
    connection: Mutex<Option<Connection>>,
    #[cfg(unix)]
    saver: Option<Arc<ComposerSaver>>,
}

impl NativeWrite {
    #[cfg(unix)]
    pub fn new(options: HostOptions) -> Self {
        Self {
            options,
            connection: Mutex::new(None),
            saver: None,
        }
    }

    /// Bind this runtime to the active native terminal owner.
    #[cfg(unix)]
    pub fn with_composer_saver(mut self, saver: Arc<ComposerSaver>) -> Self {
        self.saver = Some(saver);
        self
    }

    #[cfg(not(unix))]
    pub fn new(_options: HostOptions) -> Self {
        Self {}
    }

    /// Move the stream into the exchange. Dropping an in-flight exchange closes
    /// its socket before the caller's connection lock is released.
    #[cfg(unix)]
    async fn open(
        &self,
        slot: &mut Option<Connection>,
        deadline: Instant,
        stage: Stage,
    ) -> Result<Connection, WriteFailure> {
        match slot.take() {
            Some(connection) => Ok(connection),
            None => {
                let (client, info) = timeout_at(deadline, open_control(&self.options))
                    .await
                    .map_err(|_| admission_failure(stage))?
                    .map_err(|error| refused(stage, "host_unavailable", error))?;
                Ok(Connection {
                    client,
                    epoch: info.epoch,
                })
            }
        }
    }

    /// One `write` request. A refusal fails at `stage`; a lost connection
    /// is uncertain.
    #[cfg(unix)]
    async fn send(
        &self,
        terminal: &Terminal,
        request: WriteRequest,
        stage: Stage,
        guard: Option<(&WriteGuard, &str)>,
        admission: Instant,
    ) -> Result<Delivery, WriteFailure> {
        let limits = WriteLimits {
            admission,
            acknowledgement: self.options.write_ack_timeout,
        };
        let mut slot = timeout_at(limits.admission, self.connection.lock())
            .await
            .map_err(|_| admission_failure(stage))?;
        if guard.is_some() {
            // The host event has a connection ID, but no operation sequence.
            // An earlier write's late event cannot settle a write on a fresh connection.
            *slot = None;
        }
        discard_stale(&mut slot, terminal.host_epoch.as_deref().into_iter());
        let mut retried = false;
        loop {
            let mut connection = self.open(&mut slot, limits.admission, stage).await?;
            if terminal.host_epoch.as_deref() != Some(connection.epoch.as_str()) {
                return Err(refused(stage, "host_epoch_changed", "host epoch changed"));
            }
            self.check_guard_owner(stage)?;
            if let Some((guard, terminal_id)) = guard {
                guard.start(terminal_id, connection.client.connection_id(), 1);
            }
            match connection.client.write_bounded(&request, limits).await {
                Ok(reply) if confirmed_write(&reply) => {
                    if guard.is_none() {
                        *slot = Some(connection);
                    }
                    return Ok(Delivery::Delivered);
                }
                Ok(_) => {
                    return Ok(Delivery::Uncertain {
                        detail: "host write reply did not confirm delivery".into(),
                    });
                }
                Err(ControlError::NotSent(_)) if !retried => {
                    if let Some((guard, terminal_id)) = guard {
                        guard.not_sent(terminal_id, connection.client.connection_id());
                    }
                    retried = true;
                }
                Err(error) => {
                    return match settle(&mut slot, connection, stage, error) {
                        Ok(failure) => Err(failure),
                        Err(detail) => Ok(Delivery::Uncertain { detail }),
                    };
                }
            }
        }
    }

    #[cfg(unix)]
    async fn begin_guard(
        &self,
        targets: Vec<(String, String, usize)>,
        deadline: Instant,
    ) -> Result<Option<WriteGuard>, WriteFailure> {
        match &self.saver {
            Some(saver) => saver
                .guard(targets, deadline)
                .await
                .map(Some)
                .map_err(|_| guard_failure(Stage::None)),
            None => Ok(None),
        }
    }

    #[cfg(unix)]
    fn check_guard_owner(&self, stage: Stage) -> Result<(), WriteFailure> {
        if self.saver.as_ref().is_some_and(|saver| !saver.is_open()) {
            return Err(guard_failure(stage));
        }
        Ok(())
    }

    #[cfg(unix)]
    async fn send_batch(
        &self,
        slot: &mut Option<Connection>,
        mut connection: Connection,
        sent: &[WriteBatchTarget],
        terminals: &[String],
        deadline: Instant,
    ) -> Vec<Result<Delivery, WriteFailure>> {
        let targets = terminals
            .iter()
            .zip(sent)
            .map(|(terminal, wire)| {
                (
                    terminal.clone(),
                    connection.epoch.clone(),
                    wire.operations.len(),
                )
            })
            .collect();
        let guard = match self.begin_guard(targets, deadline).await.and_then(|guard| {
            self.check_guard_owner(Stage::None)?;
            Ok(guard)
        }) {
            Ok(guard) => guard,
            Err(failure) => return sent.iter().map(|_| Err(failure.clone())).collect(),
        };
        if let Some(guard) = &guard {
            for (terminal, wire) in terminals.iter().zip(sent) {
                guard.start(
                    terminal,
                    connection.client.connection_id(),
                    wire.operations.len(),
                );
            }
        }
        let limits = WriteLimits {
            admission: deadline,
            acknowledgement: self.options.write_ack_timeout + batch_delay(sent),
        };
        let results = match connection.client.write_batch_bounded(sent, limits).await {
            Ok(reply) => match decode(&reply, sent) {
                Some(results) => {
                    if guard.is_none() {
                        *slot = Some(connection);
                    }
                    results
                }
                None => uncertain(sent, "write_batch reply does not account for every target"),
            },
            Err(error) => match settle(slot, connection, Stage::None, error) {
                Ok(failure) => sent.iter().map(|_| Err(failure.clone())).collect(),
                Err(detail) => uncertain(sent, &detail),
            },
        };
        for (terminal, outcome) in terminals.iter().zip(&results) {
            settle_guard(guard.as_ref(), terminal, outcome);
        }
        results
    }
}

#[cfg(unix)]
fn guard_failure(stage: Stage) -> WriteFailure {
    let detail = match stage {
        Stage::None => "the composer guard could not be saved; nothing was typed",
        Stage::Partial => "the composer guard owner stopped before the remaining input was typed",
    };
    refused(stage, "composer_guard_unavailable", detail)
}

#[cfg(unix)]
fn settle_guard(
    guard: Option<&WriteGuard>,
    terminal: &str,
    outcome: &Result<Delivery, WriteFailure>,
) {
    if let Some(guard) = guard {
        match outcome {
            Ok(Delivery::Delivered) => guard.confirmed(terminal),
            Err(failure) if failure.stage == Stage::None => guard.settle(terminal),
            _ => {}
        }
    }
}

impl Runtime for NativeWrite {
    #[cfg(unix)]
    fn write_with_composer<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
        composer: Option<Arc<Mutex<ComposerLedger>>>,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        let Some(composer) = composer else {
            return self.write(terminal, step);
        };
        Box::pin(async move {
            self.write_receipted(
                terminal,
                step,
                ComposerAdmission {
                    ledger: &composer,
                    input_revision: None,
                },
            )
            .await
        })
    }

    #[cfg(unix)]
    fn write_with_input_revision<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
        ledger: Arc<Mutex<ComposerLedger>>,
        revision: u64,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            self.write_receipted(
                terminal,
                step,
                ComposerAdmission {
                    ledger: &ledger,
                    input_revision: Some(revision),
                },
            )
            .await
        })
    }

    #[cfg(unix)]
    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            let host_terminal_id = host_terminal_id(terminal).ok_or_else(|| {
                refused(
                    Stage::None,
                    "host_terminal_id_missing",
                    "row has no host terminal id",
                )
            })?;
            let request = write_request(host_terminal_id, step)?;
            let admission = Instant::now() + self.options.write_ack_timeout;
            let terminal_id = terminal.id.to_string();
            let submit_text = step.kind == Kind::Text && step.submit;
            let guard = self
                .begin_guard(
                    vec![(
                        terminal_id.clone(),
                        terminal.host_epoch.clone().unwrap_or_default(),
                        if submit_text { 2 } else { 1 },
                    )],
                    admission,
                )
                .await?;
            let guarded = guard.as_ref().map(|guard| (guard, terminal_id.as_str()));
            let first = self
                .send(terminal, request, Stage::None, guarded, admission)
                .await;
            let outcome = if submit_text && first == Ok(Delivery::Delivered) {
                tokio::time::sleep(ENTER_DELAY).await;
                self.send(
                    terminal,
                    WriteRequest {
                        host_terminal_id: host_terminal_id.into(),
                        kind: WriteKind::Key,
                        data: b"enter".to_vec(),
                        submit: None,
                    },
                    Stage::Partial,
                    guarded,
                    Instant::now() + self.options.write_ack_timeout,
                )
                .await
            } else {
                first
            };
            settle_guard(guard.as_ref(), &terminal_id, &outcome);
            outcome
        })
    }

    #[cfg(not(unix))]
    fn write<'a>(
        &'a self,
        _terminal: &'a Terminal,
        _step: &'a Step,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async { Err(unsupported_host()) })
    }

    fn batch(&self) -> Option<&dyn BatchRuntime> {
        Some(self)
    }
}

#[cfg(unix)]
struct ComposerAdmission<'a> {
    ledger: &'a Mutex<ComposerLedger>,
    input_revision: Option<u64>,
}

#[cfg(unix)]
impl NativeWrite {
    async fn write_receipted(
        &self,
        terminal: &Terminal,
        step: &Step,
        composer: ComposerAdmission<'_>,
    ) -> Result<Delivery, WriteFailure> {
        let slot = host_terminal_id(terminal).ok_or_else(|| {
            refused(
                Stage::None,
                "host_terminal_id_missing",
                "row has no host terminal id",
            )
        })?;
        if step.submit {
            return Err(refused(
                Stage::None,
                "composer_unconfirmed",
                "expected one write",
            ));
        }
        let request = write_request(slot, step)?;
        let limits = WriteLimits {
            admission: Instant::now() + self.options.write_ack_timeout,
            acknowledgement: self.options.write_ack_timeout,
        };
        // One operation per authenticated connection keeps its event unambiguous even on
        // cancellation. Ordinary and batch writes use separate connections and are never owned.
        let (client, info) = timeout_at(limits.admission, open_control(&self.options))
            .await
            .map_err(|_| admission_failure(Stage::None))?
            .map_err(|error| refused(Stage::None, "host_unavailable", error))?;
        if terminal.host_epoch.as_deref() != Some(&info.epoch) {
            return Err(refused(
                Stage::None,
                "host_epoch_changed",
                "host epoch changed",
            ));
        }
        let terminal_id = terminal.id.to_string();
        let guard = self
            .begin_guard(
                vec![(terminal_id.clone(), info.epoch.clone(), 1)],
                limits.admission,
            )
            .await?;
        self.check_guard_owner(Stage::None)?;
        if let Some(guard) = &guard {
            guard.start(&terminal_id, None, 1);
        }
        let outcome = Self::exchange_receipted(
            client,
            &info.epoch,
            terminal_id.clone(),
            step,
            request,
            composer,
            limits,
        )
        .await;
        if let Some(guard) = &guard
            && matches!(
                &outcome,
                Ok(Delivery::Delivered)
                    | Err(WriteFailure {
                        stage: Stage::None,
                        ..
                    })
            )
        {
            guard.settle(&terminal_id);
        }
        outcome
    }

    async fn exchange_receipted<S: AsyncRead + AsyncWrite + Unpin>(
        mut client: ControlClient<S>,
        epoch: &str,
        key: String,
        step: &Step,
        request: WriteRequest,
        composer: ComposerAdmission<'_>,
        limits: WriteLimits,
    ) -> Result<Delivery, WriteFailure> {
        let writer = client
            .connection_id()
            .ok_or_else(|| {
                refused(
                    Stage::None,
                    "composer_unconfirmed",
                    "host supplied no writer identity",
                )
            })?
            .to_owned();
        let (receipt, applied) = {
            let mut ledger = timeout_at(limits.admission, composer.ledger.lock())
                .await
                .map_err(|_| admission_failure(Stage::None))?;
            if let Some(expected) = composer.input_revision
                && ledger.input_revision(&key, epoch) != Some(expected)
            {
                return Err(refused(
                    Stage::None,
                    "composer_input_changed",
                    "human input continuity lost before write admission",
                ));
            }
            ledger
                .expect_verified_write(epoch, &key, &writer)
                .ok_or_else(|| {
                    refused(
                        Stage::None,
                        "composer_unconfirmed",
                        "composer stream unavailable",
                    )
                })?
        };

        let reply = client.write_bounded(&request, limits).await;
        drop(client);
        let refusal = reply
            .as_ref()
            .err()
            .and_then(|error| predispatch_failure(Stage::None, error));
        if reply.is_ok_and(|reply| confirmed_write(&reply))
            && receipt.send(step.clone()).is_ok()
            && matches!(
                tokio::time::timeout(COMPOSER_RECEIPT_TIMEOUT, applied).await,
                Ok(Ok(true))
            )
        {
            return Ok(Delivery::Delivered);
        }
        let mut ledger = composer.ledger.lock().await;
        ledger.forget_verified_write(&writer);
        if let Some(failure) = refusal {
            return Err(failure);
        }
        ledger.block(&key, BlockReason::Gap);
        Ok(Delivery::Uncertain {
            detail: "composer write receipt was not reconciled".into(),
        })
    }
}

#[cfg(all(test, unix))]
#[path = "native_write/composer_tests.rs"]
mod composer_tests;

impl BatchRuntime for NativeWrite {
    #[cfg(unix)]
    fn write_batch(
        &self,
        targets: Vec<BatchTarget>,
    ) -> BoxFuture<'_, Result<Vec<BatchResult>, String>> {
        Box::pin(async move {
            let deadline = Instant::now() + self.options.write_ack_timeout;
            let mut slot = match timeout_at(deadline, self.connection.lock()).await {
                Ok(slot) => slot,
                Err(_) => return Ok(refuse_batch(targets, admission_failure(Stage::None))),
            };
            if self.saver.is_some() {
                *slot = None;
            }
            discard_stale(
                &mut slot,
                targets
                    .iter()
                    .filter_map(|target| target.terminal.host_epoch.as_deref()),
            );
            let connection = match self.open(&mut slot, deadline, Stage::None).await {
                Ok(connection) => connection,
                Err(failure) => return Ok(refuse_batch(targets, failure)),
            };
            // Targets refused here never reach the host.
            let mut outcomes = Vec::with_capacity(targets.len());
            let mut sent = Vec::new();
            for target in &targets {
                let outcome = match host_terminal_id(&target.terminal) {
                    None => Some(Err(refused(
                        Stage::None,
                        "host_terminal_id_missing",
                        "row has no host terminal id",
                    ))),
                    Some(_)
                        if target.terminal.host_epoch.as_deref()
                            != Some(connection.epoch.as_str()) =>
                    {
                        Some(Err(refused(
                            Stage::None,
                            "host_epoch_changed",
                            "host epoch changed",
                        )))
                    }
                    Some(id) => match batch_operations(target) {
                        Ok(operations) => {
                            sent.push(WriteBatchTarget {
                                recipient_id: target.result_id.clone(),
                                host_terminal_id: id.into(),
                                operations,
                            });
                            None
                        }
                        Err(failure) => Some(Err(failure)),
                    },
                };
                outcomes.push(outcome);
            }
            let fates = if sent.is_empty() {
                *slot = Some(connection);
                Vec::new()
            } else {
                let guarded: Vec<_> = outcomes
                    .iter()
                    .zip(&targets)
                    .filter(|(local, _)| local.is_none())
                    .map(|(_, target)| target.terminal.id.to_string())
                    .collect();
                self.send_batch(&mut slot, connection, &sent, &guarded, deadline)
                    .await
            };
            let mut fates = fates.into_iter();
            Ok(targets
                .into_iter()
                .zip(outcomes)
                .map(|(target, outcome)| BatchResult {
                    result_id: target.result_id,
                    outcome: outcome.or_else(|| fates.next()).unwrap_or_else(|| {
                        Ok(Delivery::Uncertain {
                            detail: "write_batch result missing".into(),
                        })
                    }),
                })
                .collect())
        })
    }
    #[cfg(not(unix))]
    fn write_batch(
        &self,
        targets: Vec<BatchTarget>,
    ) -> BoxFuture<'_, Result<Vec<BatchResult>, String>> {
        Box::pin(async move {
            Ok(targets
                .into_iter()
                .map(|target| BatchResult {
                    result_id: target.result_id,
                    outcome: Err(unsupported_host()),
                })
                .collect())
        })
    }
}

#[cfg(not(unix))]
fn unsupported_host() -> WriteFailure {
    refused(
        Stage::None,
        "host_unavailable",
        HostFailure::UnsupportedPlatform,
    )
}

/// Drops a held connection when a row's epoch differs from it, so the next
/// open authenticates the host that now serves those rows.
#[cfg(unix)]
fn discard_stale<'a>(slot: &mut Option<Connection>, mut epochs: impl Iterator<Item = &'a str>) {
    let stale = slot
        .as_ref()
        .is_some_and(|held| epochs.any(|epoch| epoch != held.epoch));
    if stale {
        *slot = None;
    }
}

/// The bytes one step writes. An unknown key name refuses before any byte.
#[cfg(unix)]
fn step_bytes(kind: Kind, payload: &str) -> Result<Vec<u8>, WriteFailure> {
    if kind != Kind::Key {
        return Ok(payload.as_bytes().to_vec());
    }
    key_bytes(payload)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| refused(Stage::None, "invalid_key", format!("unknown key {payload}")))
}

/// The bytes a named key writes, as `key_bytes.encode_named_key` encodes them
/// with the default cursor and keypad modes. `enter` stays a name: gterm maps
/// it to the carriage return the oracle sends.
#[cfg(unix)]
fn key_bytes(name: &str) -> Option<&'static [u8]> {
    let bytes: &[u8] = match name {
        "enter" => b"enter",
        "escape" => b"\x1b",
        "tab" => b"\t",
        "backspace" => b"\x7f",
        "delete" => b"\x1b[3~",
        "insert" => b"\x1b[2~",
        "ctrl_c" => b"\x03",
        "ctrl_k" => b"\x0b",
        "ctrl_l" => b"\x0c",
        "ctrl_u" => b"\x15",
        "up" => b"\x1b[A",
        "down" => b"\x1b[B",
        "right" => b"\x1b[C",
        "left" => b"\x1b[D",
        "kp0" => b"0",
        "kp1" => b"1",
        "kp2" => b"2",
        "kp3" => b"3",
        "kp4" => b"4",
        "kp5" => b"5",
        "kp6" => b"6",
        "kp7" => b"7",
        "kp8" => b"8",
        "kp9" => b"9",
        "kpdecimal" => b".",
        "kpminus" => b"-",
        "kpplus" => b"+",
        "kpmul" => b"*",
        "kpdiv" => b"/",
        "kpenter" => b"\r",
        _ => return None,
    };
    Some(bytes)
}

/// The request for one single write. Text of any length is one paste, as in
/// `NativeTerminalRuntime.write_text`; its Enter is always a write of its own.
/// A paste over the limit refuses before any byte.
#[cfg(unix)]
fn write_request(host_terminal_id: &str, step: &Step) -> Result<WriteRequest, WriteFailure> {
    let kind = match step.kind {
        Kind::Text => WriteKind::Paste,
        kind => write_kind(kind),
    };
    let data = step_bytes(step.kind, &step.payload)?;
    if kind == WriteKind::Paste && data.len() > MAX_PASTE_BYTES {
        return Err(refused(
            Stage::None,
            "request_too_large",
            format!("a paste is limited to {MAX_PASTE_BYTES} bytes"),
        ));
    }
    Ok(WriteRequest {
        host_terminal_id: host_terminal_id.into(),
        kind,
        data,
        submit: None,
    })
}

/// One target's operations with each payload encoded. A failed encoding
/// refuses the whole target before any of it is sent. Long text becomes one
/// paste, and its trailing Return a key of its own (`_host_text_operations`).
#[cfg(unix)]
fn batch_operations(target: &BatchTarget) -> Result<Vec<WriteBatchOp>, WriteFailure> {
    let mut operations = Vec::with_capacity(target.operations.len());
    for operation in &target.operations {
        let text = operation.payload.as_str();
        let body = text.strip_suffix('\r').unwrap_or(text);
        if operation.kind == Kind::Text && body.chars().count() > PASTE_THRESHOLD_CHARS {
            operations.push(WriteBatchOp {
                kind: WriteKind::Paste,
                data: body.into(),
                delay_ms: operation.delay_ms,
            });
            if body != text {
                operations.push(WriteBatchOp {
                    kind: WriteKind::Key,
                    data: b"\r".to_vec(),
                    delay_ms: PASTE_SUBMIT_DELAY_MS,
                });
            }
            continue;
        }
        operations.push(WriteBatchOp {
            kind: write_kind(operation.kind),
            data: step_bytes(operation.kind, text)?,
            delay_ms: operation.delay_ms,
        });
    }
    Ok(operations)
}

/// The host terminal a row's locator names.
#[cfg(unix)]
fn host_terminal_id(terminal: &Terminal) -> Option<&str> {
    terminal
        .locator
        .as_ref()?
        .get("host_terminal_id")?
        .as_str()
        .filter(|id| !id.is_empty())
}

#[cfg(unix)]
const fn write_kind(kind: Kind) -> WriteKind {
    match kind {
        Kind::Text => WriteKind::Text,
        Kind::Key => WriteKind::Key,
        Kind::Paste => WriteKind::Paste,
        Kind::Input => WriteKind::Input,
    }
}

fn refused(stage: Stage, code: &str, detail: impl ToString) -> WriteFailure {
    WriteFailure {
        stage,
        code: code.into(),
        detail: detail.to_string(),
    }
}

#[cfg(unix)]
fn confirmed_write(reply: &Value) -> bool {
    reply["ok"].as_bool() == Some(true) && reply["written"].as_bool() == Some(true)
}

#[cfg(unix)]
fn admission_failure(stage: Stage) -> WriteFailure {
    refused(
        stage,
        "host_write_admission_timeout",
        ControlError::AdmissionTimeout,
    )
}

#[cfg(unix)]
fn predispatch_failure(stage: Stage, error: &ControlError) -> Option<WriteFailure> {
    match error {
        ControlError::RequestTooLarge => Some(refused(stage, "request_too_large", error)),
        ControlError::AdmissionTimeout => Some(admission_failure(stage)),
        ControlError::NotSent(_) | ControlError::NotAuthenticated => Some(refused(
            stage,
            "host_unavailable",
            "host write was not sent",
        )),
        _ => None,
    }
}

#[cfg(unix)]
fn refuse_batch(targets: Vec<BatchTarget>, failure: WriteFailure) -> Vec<BatchResult> {
    targets
        .into_iter()
        .map(|target| BatchResult {
            result_id: target.result_id,
            outcome: Err(failure.clone()),
        })
        .collect()
}

#[cfg(unix)]
fn batch_delay(targets: &[WriteBatchTarget]) -> Duration {
    let longest = targets
        .iter()
        .map(|target| {
            target.operations.iter().fold(0_u64, |sum, operation| {
                sum.saturating_add(operation.delay_ms)
            })
        })
        .max()
        .unwrap_or_default();
    Duration::from_millis(longest.min(MAX_BATCH_TARGET_DELAY_MS))
}

/// A failed request: `Ok` is a refusal at `stage` that never reached the
/// PTY, and `Err` is a lost connection, dropped so the next request reopens,
/// whose request may have landed.
#[cfg(unix)]
fn settle(
    slot: &mut Option<Connection>,
    connection: Connection,
    stage: Stage,
    error: ControlError,
) -> Result<WriteFailure, String> {
    match error {
        ControlError::Host { error, detail, .. } => {
            if !DISCARDING_ERRORS.contains(&error.as_str()) {
                *slot = Some(connection);
            }
            let detail = detail.unwrap_or_else(|| error.clone());
            Ok(refused(stage, &error, detail))
        }
        ControlError::AckTimeout => Err(error.to_string()),
        _ => {
            if matches!(
                error,
                ControlError::RequestTooLarge | ControlError::AdmissionTimeout
            ) {
                *slot = Some(connection);
            }
            predispatch_failure(stage, &error)
                .ok_or_else(|| "host write acknowledgement was lost".into())
        }
    }
}

#[cfg(unix)]
fn uncertain(sent: &[WriteBatchTarget], detail: &str) -> Vec<Result<Delivery, WriteFailure>> {
    sent.iter()
        .map(|_| {
            Ok(Delivery::Uncertain {
                detail: detail.into(),
            })
        })
        .collect()
}

/// The host's result for each sent target in order, or `None` when the
/// reply does not account for them as `host_client.write_batch` checks.
#[cfg(unix)]
fn decode(reply: &Value, sent: &[WriteBatchTarget]) -> Option<Vec<Result<Delivery, WriteFailure>>> {
    let results = reply.get("results")?.as_array()?;
    if results.len() != sent.len() {
        return None;
    }
    sent.iter()
        .zip(results)
        .map(|(target, item)| {
            if item.get("recipient_id")?.as_str()? != target.recipient_id
                || item.get("host_terminal_id")?.as_str()? != target.host_terminal_id
            {
                return None;
            }
            if item.get("ok")?.as_bool()? {
                return (item.get("written") == Some(&Value::Bool(true)))
                    .then_some(Ok(Delivery::Delivered));
            }
            let code = item.get("error")?.as_str()?;
            let stage = match item.get("stage")?.as_str()? {
                "none" => Stage::None,
                "partial" => Stage::Partial,
                _ => return None,
            };
            Some(Err(refused(stage, code, code)))
        })
        .collect()
}

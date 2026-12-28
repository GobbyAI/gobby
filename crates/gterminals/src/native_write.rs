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
use crate::composer_ledger::{BlockReason, ComposerLedger};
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

/// `TEXT_ENTER_DELAY_SECONDS` (`src/gobby/terminals/native_runtime.py`): the
/// pause between submitted text and its Enter.
#[cfg(unix)]
const ENTER_DELAY: Duration = Duration::from_secs(1);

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
}

impl NativeWrite {
    #[cfg(unix)]
    pub fn new(options: HostOptions) -> Self {
        Self {
            options,
            connection: Mutex::new(None),
        }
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
    ) -> Result<Delivery, WriteFailure> {
        let limits = WriteLimits {
            admission: Instant::now() + self.options.write_ack_timeout,
            acknowledgement: self.options.write_ack_timeout,
        };
        let mut slot = timeout_at(limits.admission, self.connection.lock())
            .await
            .map_err(|_| admission_failure(stage))?;
        discard_stale(&mut slot, terminal.host_epoch.as_deref().into_iter());
        let mut retried = false;
        loop {
            let mut connection = self.open(&mut slot, limits.admission, stage).await?;
            if terminal.host_epoch.as_deref() != Some(connection.epoch.as_str()) {
                return Err(refused(stage, "host_epoch_changed", "host epoch changed"));
            }
            match connection.client.write_bounded(&request, limits).await {
                Ok(reply) if confirmed_write(&reply) => {
                    *slot = Some(connection);
                    return Ok(Delivery::Delivered);
                }
                Ok(_) => {
                    return Ok(Delivery::Uncertain {
                        detail: "host write reply did not confirm delivery".into(),
                    });
                }
                Err(ControlError::NotSent(_)) if !retried => {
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
        Box::pin(async move { self.write_receipted(terminal, step, &composer).await })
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
            let request = |kind, data: &[u8], submit| WriteRequest {
                host_terminal_id: host_terminal_id.into(),
                kind,
                data: data.to_vec(),
                submit,
            };
            let data = step_bytes(step.kind, &step.payload)?;
            if step.kind == Kind::Text && step.submit {
                let text = request(WriteKind::Text, &data, Some(false));
                let delivery = self.send(terminal, text, Stage::None).await?;
                if delivery != Delivery::Delivered {
                    return Ok(delivery);
                }
                tokio::time::sleep(ENTER_DELAY).await;
                let enter = request(WriteKind::Key, b"enter", None);
                return self.send(terminal, enter, Stage::Partial).await;
            }
            let submit = (step.kind == Kind::Text).then_some(false);
            let single = request(write_kind(step.kind), &data, submit);
            self.send(terminal, single, Stage::None).await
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
impl NativeWrite {
    async fn write_receipted(
        &self,
        terminal: &Terminal,
        step: &Step,
        composer: &Mutex<ComposerLedger>,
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
        let request = WriteRequest {
            host_terminal_id: slot.into(),
            kind: write_kind(step.kind),
            data: step_bytes(step.kind, &step.payload)?,
            submit: (step.kind == Kind::Text).then_some(false),
        };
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
        Self::exchange_receipted(
            client,
            &info.epoch,
            terminal.id.to_string(),
            step,
            request,
            composer,
            limits,
        )
        .await
    }

    async fn exchange_receipted<S: AsyncRead + AsyncWrite + Unpin>(
        mut client: ControlClient<S>,
        epoch: &str,
        key: String,
        step: &Step,
        request: WriteRequest,
        composer: &Mutex<ComposerLedger>,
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
        let (receipt, applied) = timeout_at(limits.admission, composer.lock())
            .await
            .map_err(|_| admission_failure(Stage::None))?
            .expect_verified_write(epoch, &key, &writer)
            .ok_or_else(|| {
                refused(
                    Stage::None,
                    "composer_unconfirmed",
                    "composer stream unavailable",
                )
            })?;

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
        let mut ledger = composer.lock().await;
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
            discard_stale(
                &mut slot,
                targets
                    .iter()
                    .filter_map(|target| target.terminal.host_epoch.as_deref()),
            );
            let mut connection = match self.open(&mut slot, deadline, Stage::None).await {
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
                let limits = WriteLimits {
                    admission: deadline,
                    acknowledgement: self.options.write_ack_timeout + batch_delay(&sent),
                };
                let reply = connection.client.write_batch_bounded(&sent, limits).await;
                match reply {
                    Ok(reply) => match decode(&reply, &sent) {
                        Some(results) => {
                            *slot = Some(connection);
                            results
                        }
                        None => {
                            uncertain(&sent, "write_batch reply does not account for every target")
                        }
                    },
                    Err(error) => match settle(&mut slot, connection, Stage::None, error) {
                        Ok(failure) => sent.iter().map(|_| Err(failure.clone())).collect(),
                        Err(detail) => uncertain(&sent, &detail),
                    },
                }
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

/// One target's operations with each payload encoded. A failed encoding
/// refuses the whole target before any of it is sent.
#[cfg(unix)]
fn batch_operations(target: &BatchTarget) -> Result<Vec<WriteBatchOp>, WriteFailure> {
    let mut operations = Vec::with_capacity(target.operations.len());
    for operation in &target.operations {
        operations.push(WriteBatchOp {
            kind: write_kind(operation.kind),
            data: step_bytes(operation.kind, &operation.payload)?,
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

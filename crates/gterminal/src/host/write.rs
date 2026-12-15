//! Bounded PTY write control verbs.

use std::collections::HashSet;
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Map, Value};
use tokio::time::{sleep_until, Instant};

use super::activity::{classify_input, InputEffect};
use super::events::InputActivity;
use super::helpers::{err, named_key_bytes, s};
use super::state::{HostState, Inner, TerminalSlot};
use super::submit::presses_enter;
use crate::protocol::MAX_WRITE_BYTES;

pub const MAX_WRITE_BATCH_TARGETS: usize = 64;
pub const MAX_WRITE_BATCH_OPERATIONS_PER_TARGET: usize = 128;
pub const MAX_WRITE_BATCH_DELAY_MS: u64 = 1_000;
pub const MAX_WRITE_BATCH_TOTAL_DELAY_MS: u64 = 5_000;

#[cfg(test)]
#[path = "write_tests.rs"]
mod tests;

struct BatchOperation {
    delay_ms: u64,
    payload: NativeInput,
}

struct BatchTarget {
    recipient_id: String,
    host_terminal_id: String,
    operations: Vec<BatchOperation>,
}

struct ScheduledOperation {
    due_ms: u64,
    target_index: usize,
    operation_index: usize,
    host_terminal_id: String,
    payload: NativeInput,
}

impl HostState {
    /// Handover preserves the epoch and restarts the connection counter.
    pub(super) fn writer_id(&self, conn_id: u64) -> String {
        #[cfg(all(unix, feature = "vt-engine"))]
        let generation = self.generation;
        #[cfg(not(all(unix, feature = "vt-engine")))]
        let generation = 0;
        format!("{}:{generation}:{conn_id}", self.host_epoch)
    }

    pub async fn write(&self, conn_id: u64, extra: &Map<String, Value>) -> Value {
        let Ok(_gate) = self.mutation_gate.try_read() else {
            return err("host_upgrading");
        };
        let host_terminal_id = s(extra, "host_terminal_id");
        let kind = s(extra, "kind");
        let encoding = extra
            .get("encoding")
            .and_then(Value::as_str)
            .unwrap_or("utf8-b64");
        if encoding != "utf8-b64" {
            return err("invalid_encoding");
        }
        let data_b64 = s(extra, "data");
        let raw = match base64::engine::general_purpose::STANDARD.decode(data_b64.as_bytes()) {
            Ok(bytes) => bytes,
            Err(_) => return err("invalid_encoding"),
        };
        let text = String::from_utf8_lossy(&raw).into_owned();
        let input = match kind.as_str() {
            "paste" => NativeInput::Paste(text),
            "key" => NativeInput::Bytes(named_key_bytes(&text)),
            _ => {
                let mut data = text.into_bytes();
                if extra
                    .get("submit")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    data.push(b'\n');
                }
                NativeInput::Bytes(data)
            }
        };
        let mut inner = self.inner.lock().await;
        let slot = match native_slot_mut(&mut inner, &host_terminal_id) {
            Ok(slot) => slot,
            Err(code) => return err(code),
        };
        match self.write_control(conn_id, slot, input).await {
            Ok(()) => json!({"ok": true, "written": true}),
            Err(code @ ("pty_busy" | "terminal_gone")) => json!({
                "ok": false,
                "written": false,
                "error": code,
                "code": code,
                "stage": "none",
            }),
            Err(code) => err(code),
        }
    }

    /// Delivers `Input`/`Paste` from a frame stream whose attachment is
    /// `attachment_id`. The error is the `InputRefused` code for the stream.
    pub(crate) async fn frame_input(
        &self,
        attachment_id: Option<u64>,
        input: NativeInput,
    ) -> Result<(), &'static str> {
        let Ok(_gate) = self.mutation_gate.try_read() else {
            return Err("host_upgrading");
        };
        let Some(attachment_id) = attachment_id else {
            return Err("attach_required");
        };
        let kind = input.kind();
        let bytes = input.len();
        let interrupt = input.interrupt();
        let edits = match &input {
            NativeInput::Bytes(bytes) => super::edits::summarize(bytes),
            NativeInput::Paste(_) => None,
        };
        #[cfg(not(feature = "vt-engine"))]
        {
            let inner = self.inner.lock().await;
            let attachment = inner
                .attachments
                .get(&attachment_id)
                .ok_or("terminal_gone")?;
            let identity = inner
                .by_host_id
                .get(&attachment.host_terminal_id)
                .ok_or("terminal_gone")?;
            let slot = inner.terminals.get(identity).ok_or("terminal_gone")?;

            let (effect, submit) = input.classify_mode(false);
            let activity = InputActivity {
                edits,
                terminal_id: slot.identity.terminal_id.clone(),
                host_terminal_id: slot.host_terminal_id.clone(),
                attachment_id: attachment.client_attachment_id.clone().unwrap_or_default(),
                kind,
                bytes,
                interrupt,
                submit,
                effect,
            };
            self.events
                .emit_input_activity(activity, prepare_native(slot, input))
                .await?;
            drop(inner);
            Ok(())
        }
        #[cfg(feature = "vt-engine")]
        {
            if bytes > MAX_WRITE_BYTES {
                return Err("request_too_large");
            }
            // The PTY enqueue and its event share the host lock: concurrent attachments
            // must publish the same order the child receives, including across panes.
            let inner = self.inner.lock().await;
            let (mut activity, writer, bracketed) = {
                let attachment = inner
                    .attachments
                    .get(&attachment_id)
                    .ok_or("terminal_gone")?;
                let identity = inner
                    .by_host_id
                    .get(&attachment.host_terminal_id)
                    .ok_or("terminal_gone")?;
                let slot = inner.terminals.get(identity).ok_or("terminal_gone")?;

                let child = slot.child.as_ref().ok_or("terminal_gone")?;
                (
                    InputActivity {
                        edits,
                        terminal_id: slot.identity.terminal_id.clone(),
                        host_terminal_id: slot.host_terminal_id.clone(),
                        attachment_id: attachment.client_attachment_id.clone().unwrap_or_default(),
                        kind,
                        bytes,
                        interrupt,
                        submit: false,
                        effect: InputEffect::Control,
                    },
                    child.runtime.input_writer(),
                    child.runtime.bracketed_paste(),
                )
            };
            let (effect, submit) = input.classify_mode(bracketed);
            activity.effect = effect;
            activity.submit = submit;
            let payload = input.into_payload(bracketed);
            self.events
                .emit_input_activity(activity, || {
                    writer.try_send(payload).map_err(|error| match error {
                        tokio::sync::mpsc::error::TrySendError::Full(_) => "pty_busy",
                        tokio::sync::mpsc::error::TrySendError::Closed(_) => "terminal_gone",
                    })
                })
                .await?;
            drop(inner);
            Ok(())
        }
    }

    // Prepare synchronously. Only the IDs and an owned enqueue operation cross
    // the event lock await, never the non-Sync terminal slot.
    fn write_control<'a>(
        &'a self,
        conn_id: u64,
        slot: &'a TerminalSlot,
        input: NativeInput,
    ) -> impl std::future::Future<Output = Result<(), &'static str>> + Send + 'a {
        self.events.emit_control_write(
            self.writer_id(conn_id),
            &slot.identity.terminal_id,
            &slot.host_terminal_id,
            prepare_native(slot, input),
        )
    }

    pub async fn write_batch(&self, conn_id: u64, extra: &Map<String, Value>) -> Value {
        // Every delayed operation runs inside this call, so this one guard,
        // taken before any is scheduled, is held across each `sleep_until`.
        let Ok(_gate) = self.mutation_gate.try_read() else {
            return err("host_upgrading");
        };
        let Some(raw_targets) = extra.get("targets").and_then(Value::as_array) else {
            return err("invalid_targets");
        };
        if raw_targets.len() > MAX_WRITE_BATCH_TARGETS {
            return err("too_many_targets");
        }

        let mut seen_recipients = HashSet::new();
        let mut seen_terminals = HashSet::new();
        let mut total_payload_bytes = 0_usize;
        let mut targets = Vec::with_capacity(raw_targets.len());
        for raw_target in raw_targets {
            let Some(target) = raw_target.as_object() else {
                return err("invalid_target");
            };
            let recipient_id = s(target, "recipient_id");
            let host_terminal_id = s(target, "host_terminal_id");
            if recipient_id.is_empty() || host_terminal_id.is_empty() {
                return err("invalid_target");
            }
            if !seen_recipients.insert(recipient_id.clone())
                || !seen_terminals.insert(host_terminal_id.clone())
            {
                return err("duplicate_target");
            }
            let (operations, payload_bytes) = match parse_batch_operations(target) {
                Ok(parsed) => parsed,
                Err(code) => {
                    targets.push(Err(json!({
                        "recipient_id": recipient_id,
                        "host_terminal_id": host_terminal_id,
                        "ok": false,
                        "error": code,
                        "stage": "none",
                    })));
                    continue;
                }
            };
            total_payload_bytes = match total_payload_bytes.checked_add(payload_bytes) {
                Some(total) if total <= MAX_WRITE_BYTES => total,
                _ => return err("request_too_large"),
            };
            targets.push(Ok(BatchTarget {
                recipient_id,
                host_terminal_id,
                operations,
            }));
        }
        let inner = self.inner.lock().await;
        let mut results = Vec::with_capacity(targets.len());
        let mut scheduled = Vec::new();
        for (target_index, target) in targets.into_iter().enumerate() {
            let target = match target {
                Ok(target) => target,
                Err(result) => {
                    results.push(result);
                    continue;
                }
            };
            let Some(identity) = inner.by_host_id.get(&target.host_terminal_id) else {
                results.push(batch_error(&target, "not_found"));
                continue;
            };
            if !inner.terminals.contains_key(identity) {
                results.push(batch_error(&target, "not_found"));
                continue;
            }
            let mut due_ms = 0_u64;
            for (operation_index, operation) in target.operations.into_iter().enumerate() {
                due_ms += operation.delay_ms;
                scheduled.push(ScheduledOperation {
                    due_ms,
                    target_index,
                    operation_index,
                    host_terminal_id: target.host_terminal_id.clone(),
                    payload: operation.payload,
                });
            }
            results.push(json!({
                "recipient_id": target.recipient_id,
                "host_terminal_id": target.host_terminal_id,
                "ok": true,
                "written": true,
            }));
        }
        drop(inner);
        scheduled.sort_by_key(|operation| {
            (
                operation.due_ms,
                operation.target_index,
                operation.operation_index,
            )
        });
        let started = Instant::now();
        for operation in scheduled {
            if results[operation.target_index]
                .get("ok")
                .and_then(Value::as_bool)
                != Some(true)
            {
                continue;
            }
            sleep_until(started + Duration::from_millis(operation.due_ms)).await;
            let inner = self.inner.lock().await;
            let Some(identity) = inner.by_host_id.get(&operation.host_terminal_id) else {
                mark_batch_failure(
                    &mut results[operation.target_index],
                    "not_found",
                    operation.operation_index,
                );
                continue;
            };
            let Some(slot) = inner.terminals.get(identity) else {
                mark_batch_failure(
                    &mut results[operation.target_index],
                    "not_found",
                    operation.operation_index,
                );
                continue;
            };
            #[cfg(feature = "vt-engine")]
            if slot.child.is_none() {
                mark_batch_failure(
                    &mut results[operation.target_index],
                    "terminal_not_running",
                    operation.operation_index,
                );
            } else if self
                .write_control(conn_id, slot, operation.payload)
                .await
                .is_err()
            {
                mark_batch_failure(
                    &mut results[operation.target_index],
                    "write_queue_unavailable",
                    operation.operation_index,
                );
            }
            #[cfg(not(feature = "vt-engine"))]
            let _ = (conn_id, slot, operation.payload);
        }
        json!({"ok": true, "results": results})
    }
}

/// Bytes or paste text bound for a native PTY, shared by the control `write`
/// verb and the attached frame streams.
pub(crate) enum NativeInput {
    Bytes(Vec<u8>),
    Paste(String),
}

impl NativeInput {
    #[cfg(feature = "vt-engine")]
    fn into_payload(self, bracketed: bool) -> bytes::Bytes {
        match self {
            Self::Bytes(bytes) => bytes::Bytes::from(bytes),
            Self::Paste(text) if bracketed => {
                bytes::Bytes::from(format!("\x1b[200~{text}\x1b[201~"))
            }
            Self::Paste(text) => bytes::Bytes::from(text),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Bytes(bytes) => bytes.len(),
            Self::Paste(text) => text.len(),
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Bytes(_) => "input",
            Self::Paste(_) => "paste",
        }
    }

    /// `esc`/`ctrl_c` only when the whole `Input` payload is that one byte,
    /// mirroring `is_interrupt_input` in the daemon's turn observer.
    fn interrupt(&self) -> Option<&'static str> {
        match self {
            Self::Bytes(bytes) if bytes.as_slice() == b"\x1b" => Some("esc"),
            Self::Bytes(bytes) if bytes.as_slice() == b"\x03" => Some("ctrl_c"),
            _ => None,
        }
    }

    /// Whether `slot`'s child reads this input as Enter. A paste it takes
    /// bracketed is text; an unbracketed one reaches it as keystrokes.
    #[cfg(all(test, feature = "vt-engine"))]
    fn classify(&self, slot: &TerminalSlot) -> (InputEffect, bool) {
        self.classify_mode(pastes_bracketed(slot))
    }

    fn classify_mode(&self, bracketed: bool) -> (InputEffect, bool) {
        match self {
            Self::Bytes(bytes) => classify_input(bytes),
            Self::Paste(text) => (
                if text.is_empty() {
                    InputEffect::Control
                } else {
                    InputEffect::Edit
                },
                !bracketed && presses_enter(text.as_bytes()),
            ),
        }
    }
}

/// Resolve a native slot by host ID; refuse unknown or exited terminals.
fn native_slot_mut<'a>(
    inner: &'a mut Inner,
    host_terminal_id: &str,
) -> Result<&'a mut TerminalSlot, &'static str> {
    let identity = inner
        .by_host_id
        .get(host_terminal_id)
        .cloned()
        .ok_or("not_found")?;
    let slot = inner.terminals.get_mut(&identity).ok_or("not_found")?;

    Ok(slot)
}

/// Prepare the write while the slot is borrowed. Only enqueue once the event
/// lock is held, so cancellation cannot separate delivery from its record.
#[cfg(feature = "vt-engine")]
fn prepare_native(
    slot: &TerminalSlot,
    input: NativeInput,
) -> impl FnOnce() -> Result<(), &'static str> + Send + 'static {
    use tokio::sync::mpsc::error::TrySendError;

    let prepared = if input.len() > MAX_WRITE_BYTES {
        Err("request_too_large")
    } else if let Some(child) = &slot.child {
        Ok((
            child.runtime.input_writer(),
            input.into_payload(child.runtime.bracketed_paste()),
        ))
    } else {
        Err("terminal_gone")
    };
    move || {
        let (writer, payload) = prepared?;
        writer.try_send(payload).map_err(|error| match error {
            TrySendError::Full(_) => "pty_busy",
            TrySendError::Closed(_) => "terminal_gone",
        })
    }
}

/// This build links no VT engine, so no slot owns a PTY writer and nothing can
/// reach a terminal. `native_slot_alive` answers `false` here for the same
/// reason.
#[cfg(not(feature = "vt-engine"))]
fn prepare_native(
    _slot: &TerminalSlot,
    input: NativeInput,
) -> impl FnOnce() -> Result<(), &'static str> + Send + 'static {
    let reason = if input.len() > MAX_WRITE_BYTES {
        "request_too_large"
    } else {
        "terminal_gone"
    };
    move || Err(reason)
}

#[cfg(all(test, feature = "vt-engine"))]
fn pastes_bracketed(slot: &TerminalSlot) -> bool {
    slot.child
        .as_ref()
        .is_some_and(|child| child.runtime.bracketed_paste())
}

fn parse_batch_operations(
    target: &Map<String, Value>,
) -> Result<(Vec<BatchOperation>, usize), &'static str> {
    let operations = target
        .get("operations")
        .and_then(Value::as_array)
        .ok_or("invalid_operations")?;
    if operations.is_empty() {
        return Err("invalid_operations");
    }
    if operations.len() > MAX_WRITE_BATCH_OPERATIONS_PER_TARGET {
        return Err("too_many_operations");
    }
    let mut parsed = Vec::with_capacity(operations.len());
    let mut total_delay_ms = 0_u64;
    let mut payload_bytes = 0_usize;
    for operation in operations {
        let operation = operation.as_object().ok_or("invalid_operation")?;
        let kind = operation
            .get("kind")
            .and_then(Value::as_str)
            .ok_or("invalid_operation")?;
        if !matches!(kind, "text" | "key" | "paste") {
            return Err("invalid_kind");
        }
        if operation.get("encoding").and_then(Value::as_str) != Some("utf8-b64") {
            return Err("invalid_encoding");
        }
        let data = operation
            .get("data")
            .and_then(Value::as_str)
            .ok_or("invalid_encoding")?;
        let raw = base64::engine::general_purpose::STANDARD
            .decode(data.as_bytes())
            .map_err(|_| "invalid_encoding")?;
        payload_bytes = payload_bytes
            .checked_add(raw.len())
            .ok_or("request_too_large")?;
        let delay_ms = operation
            .get("delay_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if delay_ms > MAX_WRITE_BATCH_DELAY_MS {
            return Err("invalid_delay");
        }
        total_delay_ms = total_delay_ms
            .checked_add(delay_ms)
            .ok_or("invalid_delay")?;
        if total_delay_ms > MAX_WRITE_BATCH_TOTAL_DELAY_MS {
            return Err("invalid_delay");
        }
        let payload = match kind {
            "key" => NativeInput::Bytes(named_key_bytes(&String::from_utf8_lossy(&raw))),
            "paste" => NativeInput::Paste(String::from_utf8(raw).map_err(|_| "invalid_encoding")?),
            _ => NativeInput::Bytes(raw),
        };
        parsed.push(BatchOperation { delay_ms, payload });
    }
    Ok((parsed, payload_bytes))
}

fn mark_batch_failure(result: &mut Value, code: &'static str, operation_index: usize) {
    let Some(result) = result.as_object_mut() else {
        return;
    };
    result.insert("ok".to_string(), Value::Bool(false));
    result.insert("written".to_string(), Value::Bool(false));
    result.insert("error".to_string(), Value::String(code.to_string()));
    result.insert(
        "stage".to_string(),
        Value::String(
            if operation_index == 0 {
                "none"
            } else {
                "partial"
            }
            .to_string(),
        ),
    );
}

fn batch_error(target: &BatchTarget, code: &'static str) -> Value {
    json!({
        "recipient_id": target.recipient_id,
        "host_terminal_id": target.host_terminal_id,
        "ok": false,
        "error": code,
        "stage": "none",
    })
}

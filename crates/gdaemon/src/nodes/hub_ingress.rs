//! Body intake for the hub's node report and checkout routes.

use std::collections::BTreeMap;

use axum::{body::Body, http::StatusCode};
use gobby_core::{admission::json_text, degradation::redact_terminal_output};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use serde::de::DeserializeOwned;
use serde_json::{Value, value::RawValue};

use crate::node_commands::{CONTRACT_VERSION, CheckoutBody, ReportBody, ReportPane, ReportSandbox};

type Rejection = (StatusCode, &'static str);
const INVALID_BODY: Rejection = (StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
const UNSUPPORTED_VERSION: Rejection = (StatusCode::UNPROCESSABLE_ENTITY, "unsupported_version");

pub async fn read_report(body: Body, max_request_bytes: usize) -> Result<ReportBody, Rejection> {
    let mut report: ReportBody = read_body(body, max_request_bytes, "report_too_large").await?;
    for agent in &mut report.agents {
        if let Some(sandbox) = &agent.sandbox
            && (!valid_sandbox_identity(sandbox) || sandbox.recent_violations.is_some())
        {
            return Err(INVALID_BODY);
        }
        if let Some(pane) = &mut agent.pane {
            redact_pane(pane);
        }
    }
    for exit in &mut report.exits {
        if let Some(sandbox) = &mut exit.sandbox {
            if !valid_sandbox_identity(sandbox) {
                return Err(INVALID_BODY);
            }
            let events = sandbox.recent_violations.as_mut().ok_or(INVALID_BODY)?;
            for event in events {
                let mut json = serde_json::to_value(&*event).map_err(|_| INVALID_BODY)?;
                redact_event(&mut json);
                *event = serde_json::from_value(json).map_err(|_| INVALID_BODY)?;
            }
        }
    }
    Ok(report)
}

pub async fn read_checkout(
    body: Body,
    max_request_bytes: usize,
) -> Result<CheckoutBody, Rejection> {
    read_body(body, max_request_bytes, "checkout_too_large").await
}

async fn read_body<T: DeserializeOwned>(
    body: Body,
    max_request_bytes: usize,
    too_large: &'static str,
) -> Result<T, Rejection> {
    let bytes = Limited::new(body, max_request_bytes)
        .collect()
        .await
        .map_err(|error| {
            if error.is::<LengthLimitError>() {
                (StatusCode::PAYLOAD_TOO_LARGE, too_large)
            } else {
                INVALID_BODY
            }
        })?
        .to_bytes();
    let text = json_text(&bytes).ok_or(INVALID_BODY)?;
    check_version(&text)?;
    serde_json::from_str(&text).map_err(|_| INVALID_BODY)
}

fn check_version(text: &str) -> Result<(), Rejection> {
    // The last top-level v controls the version gate. Keep the original text for
    // typed decoding so the v5 model still rejects duplicate struct members.
    let members: BTreeMap<String, &RawValue> =
        serde_json::from_str(text).map_err(|_| INVALID_BODY)?;
    let version = members.get("v").ok_or(INVALID_BODY)?.get();
    let digits = version.strip_prefix('-').unwrap_or(version);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(INVALID_BODY);
    }
    if version.parse::<u64>().ok() != Some(CONTRACT_VERSION) {
        return Err(UNSUPPORTED_VERSION);
    }
    Ok(())
}

fn valid_sandbox_identity(sandbox: &ReportSandbox) -> bool {
    let mut version = sandbox.runtime_version.split('.');
    let valid_version = (0..3).all(|_| {
        version
            .next()
            .is_some_and(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    }) && version.next().is_none();
    valid_version
        && sandbox.policy_hash.len() == 64
        && sandbox
            .policy_hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        && sandbox.denial_operations.keys().all(|name| {
            name.as_bytes().split_first().is_some_and(|(first, rest)| {
                first.is_ascii_lowercase()
                    && rest.iter().all(|byte| {
                        byte.is_ascii_lowercase()
                            || byte.is_ascii_digit()
                            || matches!(byte, b'*' | b'-')
                    })
            }) && redact_terminal_output(name) == *name
        })
}

fn redact_pane(pane: &mut ReportPane) {
    // The composer and idle discriminants are fixed wire literals. The two
    // fingerprints are validated digests and are retained as supplied.
    pane.tail = redact_terminal_output(&pane.tail);
    if let Some(line) = &mut pane.composer.line {
        *line = redact_terminal_output(line);
    }
    if let Some(idle) = &mut pane.idle {
        if let Some(message) = &mut idle.capacity_message {
            *message = redact_terminal_output(message);
        }
        if let Some(quota) = &mut idle.quota {
            quota.provider = redact_terminal_output(&quota.provider);
            if let Some(reset_time) = &mut quota.reset_time {
                *reset_time = redact_terminal_output(reset_time);
            }
        }
    }
    if let Some(attention) = &mut pane.attention {
        attention.reason = redact_terminal_output(&attention.reason);
        attention.kind = redact_terminal_output(&attention.kind);
        attention.payload.kind = redact_terminal_output(&attention.payload.kind);
        attention.payload.excerpt = redact_terminal_output(&attention.payload.excerpt);
        for option in &mut attention.payload.options {
            option.label = redact_terminal_output(&option.label);
        }
    }
}

fn redact_event(value: &mut Value) {
    match value {
        Value::String(text) => *text = redact_terminal_output(text),
        Value::Array(items) => items.iter_mut().for_each(redact_event),
        Value::Object(members) => {
            *members = std::mem::take(members)
                .into_iter()
                .map(|(key, mut value)| {
                    redact_event(&mut value);
                    (redact_terminal_output(&key), value)
                })
                .collect();
        }
        _ => {}
    }
}

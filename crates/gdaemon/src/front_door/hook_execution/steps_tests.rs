//! The production translator counts every degradation its adapters report, through the
//! telemetry it holds.

use std::io;
use std::sync::Arc;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::telemetry::{Sample, SampleValue, Telemetry};
use gobby_ingress::adapters::select;
use gobby_ingress::envelope::Envelope;
use gobby_workflows::event::{HookDecision, HookResponse};
use serde_json::json;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::super::replay_evidence::DeliveryCaller;
use super::super::session_codex_observations;
use super::{CodexReads, Translator};
use crate::nodes::hooks::codex_observations::CodexObservationLimits;

/// A delivery's translator as the door builds it, counting into `telemetry`.
fn translator(source: &str, hook_type: &str, telemetry: &'static Telemetry) -> Translator {
    let envelope = Envelope::parse(&json!({
        "schema_version": 1,
        "hook_type": hook_type,
        "source": source,
        "input_data": {"session_id": "synthetic-session"},
    }))
    .expect("the synthetic envelope parses");
    let codex = (source == "codex").then(|| CodexReads {
        port: Arc::new(session_codex_observations(None)),
        permits: Arc::new(Semaphore::new(1)),
        limits: CodexObservationLimits::default(),
    });
    Translator {
        kind: select(source).expect("the synthetic source has an adapter"),
        saved_result: Err(io::ErrorKind::PermissionDenied.into()),
        overflow: None,
        transcript: None,
        envelope,
        admitted_header: None,
        live_decision_id: None,
        platform_session_id: None,
        scope: EpochScope::Local,
        codex,
        hub: Uuid::nil(),
        row: None,
        caller: DeliveryCaller::default(),
        telemetry,
    }
}

/// A telemetry instance of the test's own, so no other test's counts reach it.
fn isolated() -> &'static Telemetry {
    Box::leak(Box::new(Telemetry::new()))
}

fn counted(
    provider: &str,
    hook_type: &str,
    kind: &str,
    response_field: &str,
    destination_channel: &str,
) -> Sample {
    Sample {
        name: "adapter_degradations_total",
        labels: vec![
            ("destination_channel", destination_channel.into()),
            ("hook_type", hook_type.into()),
            ("kind", kind.into()),
            ("provider", provider.into()),
            ("response_field", response_field.into()),
        ],
        value: SampleValue::Counter(1),
    }
}

/// An allowed answer carrying `display_content`, which no pre-tool hook supports.
fn with_display_content() -> HookResponse {
    HookResponse {
        display_content: Some("synthetic display text".into()),
        ..HookResponse::default()
    }
}

#[test]
fn claude_answer_counts_its_dropped_field() {
    let telemetry = isolated();
    translator("claude", "pre-tool-use", telemetry)
        .render_answer(with_display_content())
        .expect("the answer renders");
    assert_eq!(
        telemetry.snapshot(),
        vec![counted(
            "claude",
            "pre-tool-use",
            "dropped_field",
            "display_content",
            "none"
        )]
    );
}

#[test]
fn codex_answer_counts_its_dropped_field() {
    let telemetry = isolated();
    translator("codex", "PreToolUse", telemetry)
        .render_answer(with_display_content())
        .expect("the answer renders");
    assert_eq!(
        telemetry.snapshot(),
        vec![counted(
            "codex",
            "PreToolUse",
            "dropped_field",
            "display_content",
            "none"
        )]
    );
}

#[test]
fn grok_answer_counts_its_dropped_field() {
    let telemetry = isolated();
    translator("grok", "pre_tool_use", telemetry)
        .render_answer(with_display_content())
        .expect("the answer renders");
    assert_eq!(
        telemetry.snapshot(),
        vec![counted(
            "grok",
            "pre_tool_use",
            "dropped_field",
            "display_content",
            "none"
        )]
    );
}

#[test]
fn droid_answer_counts_its_dropped_field() {
    let telemetry = isolated();
    translator("droid", "PreToolUse", telemetry)
        .render_answer(with_display_content())
        .expect("the answer renders");
    assert_eq!(
        telemetry.snapshot(),
        vec![counted(
            "droid",
            "PreToolUse",
            "dropped_field",
            "display_content",
            "none"
        )]
    );
}

/// AGY renders through its own contract, which reports no dropped field in either runtime
/// (agy.py:209-228), so its seam is shown by the empty-block sentinel it does report.
#[test]
fn agy_answer_counts_its_empty_block_sentinel() {
    let telemetry = isolated();
    let denied = HookResponse {
        decision: HookDecision::Deny,
        ..HookResponse::default()
    };
    translator("agy", "PreToolUse", telemetry)
        .render_answer(denied)
        .expect("the answer renders");
    assert_eq!(
        telemetry.snapshot(),
        vec![counted(
            "agy",
            "PreToolUse",
            "empty_block_sentinel",
            "reason",
            "reason"
        )]
    );
}

/// A hook the provider does not declare is counted under `unknown`, never under the name the
/// delivery sent.
#[test]
fn undeclared_hook_counts_under_unknown() {
    let telemetry = isolated();
    translator("claude", "synthetic-undeclared-hook", telemetry)
        .render_answer(with_display_content())
        .expect("the answer renders");
    assert_eq!(
        telemetry.snapshot(),
        vec![
            counted("claude", "unknown", "dropped_field", "decision", "none"),
            counted(
                "claude",
                "unknown",
                "dropped_field",
                "display_content",
                "none"
            ),
        ]
    );
}

#[test]
fn supported_answer_counts_nothing() {
    let telemetry = isolated();
    translator("claude", "pre-tool-use", telemetry)
        .render_answer(HookResponse::default())
        .expect("the answer renders");
    assert_eq!(telemetry.snapshot(), Vec::<Sample>::new());
}

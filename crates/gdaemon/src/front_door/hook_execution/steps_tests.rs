//! The production translator counts every degradation its adapters report, through the
//! telemetry it holds.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::telemetry::{Sample, SampleValue, Telemetry};
use gobby_ingress::adapter_execution::AdapterExecutionError;
use gobby_ingress::adapters::select;
use gobby_ingress::envelope::Envelope;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::event::{HookDecision, HookResponse};
use serde_json::json;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::super::failures::answered;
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

/// Every error that a tool decision's answer can end in stops the tool: the hook client denies on
/// `Unavailable`, and on the others it may let the tool run.
#[tokio::test]
async fn a_decision_whose_answer_fails_is_unavailable() -> anyhow::Result<()> {
    let pool = Pool::build(
        "postgresql://nobody@127.0.0.1:1/none",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-hook-answer-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let translator = translator("claude", "pre-tool-use", isolated());
    let cutoff = tokio::time::Instant::now() + Duration::from_secs(60);
    for raised in [
        AdapterExecutionError::EvaluationTimedOut {
            message: "late".to_owned(),
        },
        AdapterExecutionError::Failed {
            message: "late".to_owned(),
        },
        AdapterExecutionError::InvalidRequest {
            message: "late".to_owned(),
        },
    ] {
        let name = raised.to_string();
        let answer = pool
            .capture_fence()
            .with_cutoff(cutoff, Duration::from_secs(1))
            .scope(answered(
                &translator,
                HookResponse::default(),
                true,
                async { Err(raised) },
            ))
            .await;
        assert!(
            matches!(answer, Err(AdapterExecutionError::Unavailable { .. })),
            "{name}: {answer:?}"
        );
    }
    Ok(())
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

/// A migrated database on the isolated test hub. It holds no session, so a carried queue reads
/// as present and empty.
fn carrier_database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    Ok(start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?)
}

/// An answer of `decision` whose context needs two pages. Only a denial carries a reason.
fn two_pages(decision: HookDecision) -> HookResponse {
    HookResponse {
        decision,
        reason: (decision == HookDecision::Deny).then(|| "blocked by a synthetic rule".into()),
        context: Some("synthetic context line\n".repeat(600)),
        ..HookResponse::default()
    }
}

/// Renders `response` for `source`'s `hook_type` with a carrier on the test hub, and returns
/// whether its context was shown and the paging samples counted.
fn paged_render(
    source: &str,
    hook_type: &str,
    response: HookResponse,
) -> anyhow::Result<(bool, Vec<Sample>)> {
    let database = carrier_database()?;
    let telemetry = isolated();
    let translator = Arc::new(translator(source, hook_type, telemetry));
    let shown = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-paging-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let rendered = translator
                .render_decision(response, Some((Uuid::new_v4(), &pool)))
                .await?;
            anyhow::Ok(rendered.context_shown)
        })?;
    let paging = telemetry
        .snapshot()
        .into_iter()
        .filter(|sample| sample.labels.contains(&("kind", "context_paged".into())))
        .collect();
    Ok((shown, paging))
}

/// degradation.py:201-213: a Grok answer paged through its carried queue counts one paging.
/// Grok renders no context with a pre-tool refusal (grok.rs:438-444), so the paged answer is
/// an allow.
#[test]
fn grok_paged_context_counts_its_paging() -> anyhow::Result<()> {
    assert_eq!(
        paged_render("grok", "pre_tool_use", two_pages(HookDecision::Allow))?,
        (
            true,
            vec![counted(
                "grok",
                "pre_tool_use",
                "context_paged",
                "context",
                "additionalContext"
            )]
        )
    );
    Ok(())
}

/// A Droid tool call pages through its deny-reason channel and counts it there.
#[test]
fn droid_paged_context_counts_its_paging() -> anyhow::Result<()> {
    assert_eq!(
        paged_render("droid", "PreToolUse", two_pages(HookDecision::Deny))?,
        (
            true,
            vec![counted(
                "droid",
                "PreToolUse",
                "context_paged",
                "context",
                "permissionDecisionReason"
            )]
        )
    );
    Ok(())
}

/// Without a readable carried queue, overflow stays an error and a denial still denies.
#[test]
fn queueless_overflow_counts_no_paging() -> anyhow::Result<()> {
    let database = carrier_database()?;
    connect_readwrite_without_grant(database.url())?
        .batch_execute("ALTER TABLE session_variables RENAME TO fixture_unreadable_variables")?;
    let telemetry = isolated();
    let translator = Arc::new(translator("claude", "pre-tool-use", telemetry));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-paging-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            for carrier in [None, Some((Uuid::new_v4(), &pool))] {
                let overlong = translator
                    .render_decision(two_pages(HookDecision::Allow), carrier)
                    .await;
                assert!(
                    overlong.is_err_and(|error| error.to_string().contains("queue unavailable"))
                );
                let denial = translator
                    .render_decision(two_pages(HookDecision::Deny), carrier)
                    .await?;
                assert!(!denial.context_shown);
                assert_eq!(
                    denial.response["hookSpecificOutput"]["permissionDecision"],
                    "deny"
                );
                assert!(denial.queue.session_variables.is_none());
            }
            let mut short = two_pages(HookDecision::Allow);
            short.context = Some("short context".into());
            let short = translator.render_decision(short, None).await?;
            assert_eq!(
                short.response["hookSpecificOutput"]["additionalContext"],
                "short context"
            );
            assert!(short.queue.session_variables.is_none());
            anyhow::Ok(())
        })?;
    assert!(
        !telemetry
            .snapshot()
            .iter()
            .any(|sample| { sample.labels.contains(&("kind", "context_paged".into())) })
    );
    Ok(())
}

use std::future::ready;

use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::sessions::lookup::{BindingOrigin, BindingRow, bind_lookup_row};
use gobby_workflows::event::{HookEvent, SessionSource};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::*;

const ROW: &str = "bdfd74c8-2c99-4d17-bcab-aa08c76709f6";
const HUB: &str = "f31d022d-4f49-42fd-83dd-315fa0735621";

fn binding(scope: EpochScope, machine: &str) -> BoundSession {
    let mut event = HookEvent {
        event_type: HookEventType::PreCompact,
        session_id: "external-session".into(),
        source: SessionSource::Claude,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data: [("session_id".into(), json!("payload-session"))]
            .into_iter()
            .collect(),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: [("_platform_session_id".into(), json!("payload-platform-id"))]
            .into_iter()
            .collect(),
        lifecycle: Default::default(),
    };
    bind_lookup_row(
        &mut event,
        scope,
        HUB,
        Some(BindingRow {
            id: ROW.into(),
            machine_id: Some(machine.into()),
            project_id: "21000000-0000-4000-8000-0000000000b1".into(),
            source: "claude".into(),
            external_id: "fixture".into(),
            session_type: "terminal".into(),
            terminal_context: None,
        }),
        BindingOrigin::Ordinary,
    )
    .expect("the fixture row belongs to the admitted machine")
}

#[tokio::test]
async fn pre_compact_writes_attention_for_the_admitted_local_row() -> anyhow::Result<()> {
    let local = binding(EpochScope::Local, HUB);
    let mut written = Vec::new();
    write_pre_compact_attention(
        HookEventType::PreCompact,
        Some(&local),
        HUB,
        |key, text, ttl| {
            written.push((key, text, ttl));
            ready(Ok(()))
        },
    )
    .await?;
    assert_eq!(written, [(format!("session:{ROW}"), "compacting", 60_000)]);
    Ok(())
}

#[tokio::test]
async fn pre_compact_skips_unbound_foreign_and_other_events() -> anyhow::Result<()> {
    let remote = Uuid::new_v4();
    let foreign = binding(EpochScope::Remote(remote), &remote.to_string());
    let local = binding(EpochScope::Local, HUB);
    for (kind, bound) in [
        (HookEventType::PreCompact, None),
        (HookEventType::PreCompact, Some(&foreign)),
        (HookEventType::PostCompact, Some(&local)),
    ] {
        write_pre_compact_attention(
            kind,
            bound,
            HUB,
            |_, _, _| -> std::future::Ready<Result<(), HandlerError>> {
                panic!("ineligible event reached the attention store")
            },
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn pre_compact_preserves_attention_store_failure() {
    let local = binding(EpochScope::Local, HUB);
    let error = HandlerError::Handler {
        message: "attention_metadata_store.set: synthetic outage".into(),
    };
    let result = write_pre_compact_attention(
        HookEventType::PreCompact,
        Some(&local),
        HUB,
        |_, _, _| -> std::future::Ready<Result<(), HandlerError>> { ready(Err(error.clone())) },
    )
    .await;
    assert_eq!(result, Err(error));
}

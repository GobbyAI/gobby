use std::convert::Infallible;

use gobby_workflows::definitions::PermissionDecision;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value, json};
use time::{OffsetDateTime, UtcOffset};

use crate::adapters::{Adapter, AdapterKind, normalize_adapter_response_reason, parse_enqueued_at};
use crate::envelope::{AdapterDelivery, nonempty_string};

const GIT_BLOCK_FALLBACK_REASON: &str = "Gobby refused this integration-branch update.";

pub struct GitAdapter;

impl Adapter for GitAdapter {
    type Event = HookEvent;
    type Response = HookResponse;
    type Error = Infallible;

    fn kind(&self) -> AdapterKind {
        AdapterKind::Git
    }

    fn translate_to_hook_event(
        &self,
        delivery: &AdapterDelivery<'_>,
    ) -> Result<Option<Self::Event>, Self::Error> {
        let input = &delivery.input_data;
        let platform_session = delivery
            .platform_session_id
            .as_deref()
            .filter(|id| !id.is_empty());
        let session_id =
            platform_session.or_else(|| input.get("session_id").and_then(Value::as_str));
        let staged_paths: Vec<_> = input
            .get("staged_paths")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let tool_input = input
            .get("tool_input")
            .and_then(Value::as_object)
            .cloned()
            .map(Value::Object)
            .unwrap_or_else(|| json!({"command": "git commit"}));
        let cwd = input.get("cwd").and_then(Value::as_str);
        let data = Map::from_iter([
            ("tool_name".into(), Value::from("Bash")),
            ("tool_input".into(), tool_input),
            ("staged_paths".into(), Value::from(staged_paths)),
            (
                "integration_branch".into(),
                Value::from(nonempty_string(input.get("integration_branch"))),
            ),
            ("cwd".into(), Value::from(cwd)),
        ]);
        let metadata = platform_session
            .map(|id| ("_platform_session_id".into(), Value::from(id)))
            .into_iter()
            .collect();

        Ok(Some(HookEvent {
            event_type: HookEventType::BeforeTool,
            session_id: session_id.unwrap_or_default().into(),
            source: SessionSource::Git,
            timestamp: delivery
                .enqueued_at
                .as_deref()
                .and_then(enqueued_at)
                .unwrap_or_else(OffsetDateTime::now_utc),
            data,
            machine_id: input
                .get("machine_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            cwd: cwd.map(str::to_owned),
            user_id: None,
            project_id: None,
            task_id: None,
            workflow_id: None,
            metadata,
            lifecycle: Default::default(),
        }))
    }

    fn translate_from_hook_response(
        &self,
        response: Self::Response,
    ) -> Result<Map<String, Value>, Self::Error> {
        if response.decision == HookDecision::Allow
            && response.permission_decision != Some(PermissionDecision::Deny)
        {
            return Ok(Map::from_iter([("decision".into(), Value::from("allow"))]));
        }
        let reason = normalize_adapter_response_reason(
            response.decision.as_str(),
            response.reason.as_deref(),
            "git",
            None,
            |_| {},
        )
        .unwrap_or(GIT_BLOCK_FALLBACK_REASON);
        Ok(Map::from_iter([
            ("decision".into(), Value::from("block")),
            ("reason".into(), Value::from(reason)),
        ]))
    }
}

fn enqueued_at(raw: &str) -> Option<OffsetDateTime> {
    let parsed = parse_enqueued_at(raw)?;
    let nanos = i128::from(parsed.timestamp()) * 1_000_000_000
        + i128::from(parsed.timestamp_subsec_nanos());
    let offset = UtcOffset::from_whole_seconds(parsed.offset().local_minus_utc()).ok()?;
    OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()?
        .checked_to_offset(offset)
}

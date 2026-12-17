use gobby_workflows::event::{HookEventType, HookResponse};

use super::apply_debug_echo;

#[test]
fn appends_final_context_at_each_python_response_boundary() {
    for event in [
        HookEventType::BeforeAgent,
        HookEventType::AfterAgent,
        HookEventType::Stop,
        HookEventType::SessionStart,
    ] {
        let mut response = HookResponse {
            context: Some("context one\n\ncontext two".into()),
            system_message: Some("existing message".into()),
            ..HookResponse::default()
        };
        apply_debug_echo(event, true, &mut response);
        assert_eq!(
            response.system_message.as_deref(),
            Some("existing message\n\n[DEBUG additionalContext]\ncontext one\n\ncontext two"),
            "{event:?}"
        );
        assert_eq!(
            response.context.as_deref(),
            Some("context one\n\ncontext two")
        );
    }
}

#[test]
fn uses_the_debug_block_when_the_system_message_is_absent_or_empty() {
    for system_message in [None, Some(String::new())] {
        let mut response = HookResponse {
            context: Some("context".into()),
            system_message,
            ..HookResponse::default()
        };
        apply_debug_echo(HookEventType::SessionStart, true, &mut response);
        assert_eq!(
            response.system_message.as_deref(),
            Some("\n\n[DEBUG additionalContext]\ncontext")
        );
    }
}

#[test]
fn leaves_disabled_empty_and_other_event_responses_alone() {
    for (event, enabled, context) in [
        (HookEventType::BeforeAgent, false, Some("context")),
        (HookEventType::BeforeAgent, true, None),
        (HookEventType::BeforeAgent, true, Some("")),
        (HookEventType::BeforeTool, true, Some("context")),
    ] {
        let mut response = HookResponse {
            context: context.map(str::to_owned),
            system_message: Some("existing message".into()),
            ..HookResponse::default()
        };
        apply_debug_echo(event, enabled, &mut response);
        assert_eq!(response.system_message.as_deref(), Some("existing message"));
    }
}

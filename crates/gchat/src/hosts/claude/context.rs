//! Texts the Claude host adds to a prompt: the chat mode and restored history.
use crate::wire::HistoryMessage;
use crate::ws_config::ChatMode;

/// Every mode gets a text. Without it Claude keeps following an earlier plan mode.
pub(super) fn mode_text(mode: ChatMode, approved: bool, feedback: Option<&str>) -> String {
    match mode {
        ChatMode::Bypass => concat!(
            "<chat-mode status=\"yolo\">\n",
            "You are in YOLO MODE. You may execute work, edit files, and use tools; ",
            "Gobby will not ask for approval before tool requests.\n",
            "</chat-mode>"
        )
        .into(),
        ChatMode::Normal => concat!(
            "<chat-mode status=\"act\">\n",
            "You are in ACT MODE. You may execute work, edit files, and use tools; ",
            "Gobby may ask the user to approve sensitive tool requests.\n",
            "</chat-mode>"
        )
        .into(),
        ChatMode::Plan if approved => concat!(
            "<plan-mode status=\"approved\">\n",
            "The user has approved your plan, but you are still in PLAN MODE.\n",
            "Do not execute changes until the session is explicitly switched to Act or YOLO.\n",
            "</plan-mode>"
        )
        .into(),
        ChatMode::Plan => {
            let feedback = feedback
                .filter(|feedback| !feedback.is_empty())
                .map(|feedback| format!("\nUSER FEEDBACK on previous plan:\n{feedback}\n"))
                .unwrap_or_default();
            format!("{PLAN_MODE}{feedback}</plan-mode>")
        }
    }
}

const PLAN_MODE: &str = concat!(
    "<plan-mode status=\"active\">\n",
    "You are in PLAN MODE. Your role is to research and design, not execute.\n\n",
    "ALLOWED: Read, Glob, Grep, gcode via Bash for code navigation (gcode outline/search/symbol), read-only Bash (ls, cat, grep, git status/log/diff, find), Write/Edit to .md files under CLI config dirs (.gobby/, .claude/, .codex/)\n",
    "BLOCKED: Edit, Write, NotebookEdit, write/destructive Bash (rm, mv, git add/commit/push, redirects)\n\n",
    "Present a structured plan with:\n",
    "1. Summary of changes needed\n",
    "2. Files to modify and what changes to make\n",
    "3. Implementation order\n",
    "4. Verification steps\n\n",
    "Follow the loaded plan skill to select depth. Lightweight planning needs no file or task.\n",
    "When your plan is complete, call ExitPlanMode with the plan text to submit it for user approval. ExitPlanMode will block until the user approves or requests changes.\n",
);

/// The prior conversation as one context part, with nothing cut.
pub(super) fn history_text(messages: &[HistoryMessage]) -> Option<String> {
    let entries: Vec<String> = messages
        .iter()
        .filter(|message| !message.content.is_empty())
        .filter_map(|message| {
            let speaker = match message.role.as_str() {
                "user" => "User",
                "assistant" => "Assistant",
                _ => return None,
            };
            Some(format!("**{speaker}:** {}", message.content))
        })
        .collect();
    (!entries.is_empty()).then(|| {
        format!(
            "<conversation-history>\n\
             The following is the prior conversation history for this session, restored \
             after session recreation. Use it to maintain continuity.\n\n\
             {}\n</conversation-history>",
            entries.join("\n\n")
        )
    })
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::wire::decode_optional_fields;

    const ACTIVE: &str = r#"<plan-mode status="active">
You are in PLAN MODE. Your role is to research and design, not execute.

ALLOWED: Read, Glob, Grep, gcode via Bash for code navigation (gcode outline/search/symbol), read-only Bash (ls, cat, grep, git status/log/diff, find), Write/Edit to .md files under CLI config dirs (.gobby/, .claude/, .codex/)
BLOCKED: Edit, Write, NotebookEdit, write/destructive Bash (rm, mv, git add/commit/push, redirects)

Present a structured plan with:
1. Summary of changes needed
2. Files to modify and what changes to make
3. Implementation order
4. Verification steps

Follow the loaded plan skill to select depth. Lightweight planning needs no file or task.
When your plan is complete, call ExitPlanMode with the plan text to submit it for user approval. ExitPlanMode will block until the user approves or requests changes.
"#;

    #[test]
    fn each_mode_has_the_text_python_sends() {
        let yolo = r#"<chat-mode status="yolo">
You are in YOLO MODE. You may execute work, edit files, and use tools; Gobby will not ask for approval before tool requests.
</chat-mode>"#;
        let act = r#"<chat-mode status="act">
You are in ACT MODE. You may execute work, edit files, and use tools; Gobby may ask the user to approve sensitive tool requests.
</chat-mode>"#;
        let approved = r#"<plan-mode status="approved">
The user has approved your plan, but you are still in PLAN MODE.
Do not execute changes until the session is explicitly switched to Act or YOLO.
</plan-mode>"#;
        let active = format!("{ACTIVE}</plan-mode>");
        let revised =
            format!("{ACTIVE}\nUSER FEEDBACK on previous plan:\nshorter please\n</plan-mode>");
        let cases = [
            (ChatMode::Bypass, false, None, yolo),
            (ChatMode::Normal, false, None, act),
            // Feedback and approval belong to plan mode only.
            (ChatMode::Normal, true, Some("shorter please"), act),
            (ChatMode::Plan, true, Some("shorter please"), approved),
            (ChatMode::Plan, false, None, active.as_str()),
            (ChatMode::Plan, false, Some("shorter please"), &revised),
        ];
        for (mode, plan_approved, feedback, expected) in cases {
            assert_eq!(mode_text(mode, plan_approved, feedback), expected);
        }
    }

    fn message(role: &str, content: &str) -> HistoryMessage {
        HistoryMessage {
            id: Uuid::nil(),
            conversation_id: "conversation".into(),
            role: role.into(),
            content: content.into(),
            seq: 1,
            created_at: chrono::DateTime::UNIX_EPOCH,
            optional: decode_optional_fields(None, None, None),
        }
    }

    #[test]
    fn history_holds_only_what_the_user_and_the_assistant_said() {
        let history = history_text(&[
            message("user", "hello"),
            message("system", "hidden"),
            message("assistant", ""),
            message("assistant", "hi\nthere"),
        ]);
        assert_eq!(
            history.as_deref(),
            Some(
                "<conversation-history>\n\
                 The following is the prior conversation history for this session, restored \
                 after session recreation. Use it to maintain continuity.\n\n\
                 **User:** hello\n\n\
                 **Assistant:** hi\nthere\n\
                 </conversation-history>"
            )
        );
    }

    #[test]
    fn history_without_any_text_adds_nothing() {
        assert_eq!(history_text(&[message("system", "hidden")]), None);
    }
}

//! `detect_plan_mode_from_context` (workflows/observer_plan_mode.py:320-470): plan-mode
//! markers in the turn prompt, with `<conversation-history>` blocks removed first.

use super::plan::{Mode, apply_resolved_mode, normalize_mode};
use super::values::{Scratch, py_eq_int};
use crate::normalize::pyre::py_isspace;

const PLAN_INDICATORS: [&str; 3] = [
    "Plan mode is active",
    "Plan mode still active",
    "You are in plan mode",
];
const BYPASS_INDICATORS: [&str; 6] = [
    "auto mode is active",
    "you are in auto mode",
    "yolo mode is active",
    "you are in yolo mode",
    "bypasspermissions",
    "permission mode is bypasspermissions",
];
const NORMAL_INDICATORS: [&str; 5] = [
    "act mode is active",
    "you are in act mode",
    "normal execution mode",
    "acceptedits",
    "permission mode is default",
];
const EXIT_INDICATORS: [&str; 2] = ["Exited Plan Mode", "Plan mode exited"];
const ACP_PLAN_INDICATORS: [&str; 2] = [
    "# Active Approval Mode: Plan",
    "You are operating in **Plan Mode**",
];
const ACP_EXIT_INDICATORS: [&str; 2] = ["Exited Plan Mode", "# Active Approval Mode: Execute"];

fn any_marker(text: &str, markers: &[&str]) -> bool {
    markers.iter().any(|marker| text.contains(marker))
}

/// The stored mode to return to on a plan exit: `_normalize_mode(chat_mode) or "bypass"`.
fn exit_mode(scratch: &Scratch<'_>) -> Mode {
    normalize_mode(scratch.get("chat_mode")).unwrap_or(Mode::Bypass)
}

pub(super) fn detect_plan_mode_from_context(prompt: Option<&str>, scratch: &mut Scratch<'_>) {
    let Some(prompt) = prompt.filter(|prompt| !prompt.is_empty()) else {
        return;
    };
    let cleaned = without_conversation_history(prompt);
    let reminder_text = system_reminders(&cleaned).join(" ");

    if any_marker(&reminder_text, &PLAN_INDICATORS) {
        apply_resolved_mode(scratch, Mode::Plan, false);
        return;
    }
    let reminder_lower = reminder_text.to_lowercase();
    if any_marker(&reminder_lower, &BYPASS_INDICATORS) {
        apply_resolved_mode(scratch, Mode::Bypass, true);
        return;
    }
    if any_marker(&reminder_lower, &NORMAL_INDICATORS) {
        apply_resolved_mode(scratch, Mode::Normal, true);
        return;
    }
    if any_marker(&reminder_text, &EXIT_INDICATORS) {
        let mode = exit_mode(scratch);
        apply_resolved_mode(scratch, mode, true);
        return;
    }
    if any_marker(&cleaned, &ACP_PLAN_INDICATORS) {
        apply_resolved_mode(scratch, Mode::Plan, false);
        return;
    }
    if any_marker(&cleaned, &ACP_EXIT_INDICATORS) {
        let mode = exit_mode(scratch);
        apply_resolved_mode(scratch, mode, true);
        return;
    }
    if cleaned.contains("<plan-mode status=\"active\">") {
        apply_resolved_mode(scratch, Mode::Plan, false);
        return;
    }
    if cleaned.contains("<plan-mode status=\"approved\">") {
        let mode = exit_mode(scratch);
        apply_resolved_mode(scratch, mode, true);
        return;
    }
    if has_plan_mode_tag(&cleaned) {
        apply_resolved_mode(scratch, Mode::Plan, false);
        return;
    }
    if cleaned.contains("<chat-mode status=\"yolo\">")
        || cleaned.contains("<chat-mode status=\"auto\">")
    {
        apply_resolved_mode(scratch, Mode::Bypass, true);
        return;
    }
    if cleaned.contains("<chat-mode status=\"act\">") {
        apply_resolved_mode(scratch, Mode::Normal, true);
        return;
    }
    // Heal a stale plan level when no marker names a mode (:463-470).
    if py_eq_int(scratch.get("mode_level"), 0) {
        let mode = exit_mode(scratch);
        if mode.level() != 0 {
            apply_resolved_mode(scratch, mode, true);
        }
    }
}

/// The byte offset of the next ASCII-case-insensitive `needle` at or after `from`. The needle
/// starts with `<`, so every match is a character boundary.
fn find_ascii_ci(haystack: &str, needle: &str, from: usize) -> Option<usize> {
    let hay = haystack.as_bytes();
    let needle = needle.as_bytes();
    (from..hay.len().saturating_sub(needle.len()).saturating_add(1)).find(|&start| {
        hay.get(start..start + needle.len())
            .is_some_and(|window| window.eq_ignore_ascii_case(needle))
    })
}

/// The end of an opener's optional `(?:\s[^>]*)?>` tail starting at `index`.
fn opener_end(text: &str, index: usize) -> Option<usize> {
    let rest = text.get(index..)?;
    let first = rest.chars().next()?;
    if first == '>' {
        return Some(index + 1);
    }
    if !py_isspace(first) {
        return None;
    }
    rest.find('>').map(|offset| index + offset + 1)
}

/// `re.sub(r"<conversation-history(?:\s[^>]*)?>.*?</conversation-history\s*>", "", text,
/// flags=DOTALL | IGNORECASE)` (:44-47, :329). Case folding is ASCII-only here; Python's
/// IGNORECASE also folds a few non-ASCII letters (U+017F, U+212A) onto ASCII ones.
fn without_conversation_history(text: &str) -> String {
    const OPEN: &str = "<conversation-history";
    const CLOSE: &str = "</conversation-history";
    let mut output = String::with_capacity(text.len());
    let mut copied = 0;
    let mut search = 0;
    while let Some(start) = find_ascii_ci(text, OPEN, search) {
        let end = opener_end(text, start + OPEN.len()).and_then(|body| {
            let mut from = body;
            while let Some(close) = find_ascii_ci(text, CLOSE, from) {
                let after = close + CLOSE.len();
                let tail = text.get(after..).unwrap_or("");
                let spaces: usize = tail
                    .chars()
                    .take_while(|ch| py_isspace(*ch))
                    .map(char::len_utf8)
                    .sum();
                if tail[spaces..].starts_with('>') {
                    return Some(after + spaces + 1);
                }
                from = close + 1;
            }
            None
        });
        match end {
            Some(end) => {
                output.push_str(&text[copied..start]);
                copied = end;
                search = end;
            }
            None => search = start + 1,
        }
    }
    output.push_str(&text[copied..]);
    output
}

/// `re.findall(r"<system-reminder>(.*?)</system-reminder>", text, re.DOTALL)` (:331).
fn system_reminders(text: &str) -> Vec<&str> {
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    let mut found = Vec::new();
    let mut search = 0;
    while let Some(offset) = text.get(search..).and_then(|rest| rest.find(OPEN)) {
        let body = search + offset + OPEN.len();
        let Some(length) = text.get(body..).and_then(|rest| rest.find(CLOSE)) else {
            break;
        };
        found.push(&text[body..body + length]);
        search = body + length + CLOSE.len();
    }
    found
}

/// `re.search(r"<plan-mode(?:\s[^>]*)?>", text, re.IGNORECASE)` (:443).
fn has_plan_mode_tag(text: &str) -> bool {
    const OPEN: &str = "<plan-mode";
    let mut search = 0;
    while let Some(start) = find_ascii_ci(text, OPEN, search) {
        if opener_end(text, start + OPEN.len()).is_some() {
            return true;
        }
        search = start + 1;
    }
    false
}

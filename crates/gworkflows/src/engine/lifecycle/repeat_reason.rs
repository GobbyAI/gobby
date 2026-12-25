//! Verbose-once block reasons (evaluation.py:396-406). Within a turn, a block whose rule and
//! reason its block scope has already shown renders only the header, the collapse note and the
//! reason's recovery directives (`_repeat_block_reason`, evaluation.py:141-152;
//! `recovery_directive_suffix`, blocked_tool_recovery.py:43-61). The shown set lives in the
//! block scope, so each session and each agent context sees its own first block in full; the
//! turn-start reset clears it (recovery.rs `turn_start`).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::event::{HookDecision, HookResponse};
use crate::evidence::hex;

use super::super::pass::GATE_HEADER;
use super::recovery::header_rule_name;
use super::state::State;

const SHOWN: &str = "_block_reasons_shown";
const COLLAPSE_NOTE: &str = "(full reason shown earlier this turn — scroll up).";
const FALLBACK_RULE: &str = "rule-engine-block";
/// `INSTRUCTION_CALL_PREFIXES` (instruction_requirements.py:106).
const INSTRUCTION_CALL_PREFIXES: [&str; 2] = ["get_skill(", "get_skill_file("];
/// The shared skill-fetch directive `format_skill_block_reason` keys on (formatting.py:45).
const SKILL_FETCH_CALL: &str = "call_tool(\"gobby-skills\", \"get_skill";
/// `SKILL_BLOCK_ATOMICITY_NOTICE` (formatting.py:37-40).
const ATOMICITY_NOTICE: &str = "The blocked tool call never executed. No compound-shell segment \
    ran. After loading the required instructions, rerun the entire tool call.";

static RULE_REASON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Rule enforced by Gobby: \[([^\]]+)\]").expect("rule reason header pattern")
});
static ACTION_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:ask|call|claim|clear|continue|create|load|retrieve|retry|run|use)\b")
        .expect("action word pattern")
});
static CALL_FORM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:call_tool|get_tool_schema|set_variable|[a-z_]+_(?:memory|review|stage|task))\s*\(",
    )
    .expect("call form pattern")
});
static BACKTICK_FORM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`[^`\n]+`").expect("backtick form pattern"));

/// The verbose-once step of `_finalize_block_response` (evaluation.py:315-317, 396-406), run
/// after the block's recovery state is recorded. The rule is `rule_name`, else the one in the
/// reason's standard header, else `rule-engine-block`. On a BeforeTool event the skill-block
/// atomicity notice is added last, after the collapse (evaluation.py:409-412), so the stored
/// signature keeps the reason without it.
pub(super) fn finalize(
    state: &mut State,
    rule_name: Option<&str>,
    before_tool: bool,
    response: &mut HookResponse,
) {
    if response.decision != HookDecision::Block {
        return;
    }
    let Some(reason) = response.reason.clone() else {
        return;
    };
    let rule_name = rule_name
        .filter(|name| !name.is_empty())
        .or_else(|| header_rule_name(&reason))
        .unwrap_or(FALLBACK_RULE);
    let signature = signature(rule_name, &reason);
    let mut shown = match state.scope_get(SHOWN) {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    if shown
        .iter()
        .any(|item| item.as_str() == Some(signature.as_str()))
    {
        response.reason = Some(repeat_reason(rule_name, &reason));
    } else {
        shown.push(Value::String(signature));
        state.scope_set(SHOWN, Value::Array(shown));
    }
    if before_tool && let Some(reason) = response.reason.as_deref().and_then(skill_block_reason) {
        response.reason = Some(reason);
    }
}

/// `format_skill_block_reason` (formatting.py:43-56): a reason carrying the shared skill-fetch
/// directive gains the atomicity notice once, under the header and any bare load-call line.
fn skill_block_reason(reason: &str) -> Option<String> {
    if !reason.contains(SKILL_FETCH_CALL) {
        return None;
    }
    let replaced = reason.replace(ATOMICITY_NOTICE, "");
    let guidance = py_strip(&replaced);
    if !guidance.starts_with("Rule enforced by Gobby: [") {
        return Some(format!("{ATOMICITY_NOTICE}\n{guidance}"));
    }
    let (header, guidance) = guidance.split_once('\n').unwrap_or((guidance, ""));
    let (lead, rest) = guidance.split_once('\n').unwrap_or((guidance, ""));
    if is_instruction_call_line(lead) {
        return Some(format!("{header}\n{lead}\n{ATOMICITY_NOTICE}\n{rest}"));
    }
    Some(format!("{header}\n{ATOMICITY_NOTICE}\n{guidance}"))
}

/// `block_reason_signature` (blocked_tool_recovery.py:125-127).
fn signature(rule_name: &str, reason: &str) -> String {
    let digest = hex(&Sha256::digest(reason.as_bytes()));
    format!("{rule_name}:{}", &digest[..16])
}

/// `_repeat_block_reason` (evaluation.py:141-152).
fn repeat_reason(rule_name: &str, reason: &str) -> String {
    let (first_line, remainder) = reason.split_once('\n').unwrap_or((reason, ""));
    let header = if first_line.starts_with("Rule enforced by Gobby: [") {
        first_line.to_owned()
    } else {
        format!("{GATE_HEADER}[{rule_name}]")
    };
    let lead = remainder
        .split_once('\n')
        .map_or(remainder, |(lead, _)| lead);
    let directive = recovery_directive_suffix(reason);
    if is_instruction_call_line(lead) {
        // A provider that clips the reason showed the earlier full text clipped too, so the
        // unloaded targets stay directly under the header.
        format!("{header}\n{lead}\n{COLLAPSE_NOTE}{directive}")
    } else {
        format!("{header} {COLLAPSE_NOTE}{directive}")
    }
}

/// `is_instruction_call_line` (instruction_requirements.py:123-125).
fn is_instruction_call_line(line: &str) -> bool {
    INSTRUCTION_CALL_PREFIXES
        .iter()
        .any(|prefix| line.starts_with(prefix))
}

/// `recovery_directive_suffix` (blocked_tool_recovery.py:43-61): the complete actionable
/// sentences of the reason, on one line.
fn recovery_directive_suffix(reason: &str) -> String {
    let text = RULE_REASON.replace(reason, "");
    let directives: Vec<String> = directive_sentences(py_strip(&text))
        .into_iter()
        .filter(|candidate| {
            let has_call = CALL_FORM.is_match(candidate);
            let actionable =
                has_call || BACKTICK_FORM.is_match(candidate) || ACTION_WORD.is_match(candidate);
            actionable && (!has_call || calls_are_complete(candidate))
        })
        .map(|candidate| {
            candidate
                .split(is_py_space)
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    if directives.is_empty() {
        return String::new();
    }
    format!("\nRecovery directive: {}", directives.join(" "))
}

/// `_directive_sentences` (blocked_tool_recovery.py:64-87): split at `.?!` followed by
/// whitespace or the end, outside parentheses and backticks.
fn directive_sentences(reason: &str) -> Vec<&str> {
    let mut sentences = Vec::new();
    let mut start = 0;
    let mut parenthesis_depth = 0usize;
    let mut in_backticks = false;
    let mut chars = reason.char_indices().peekable();
    while let Some((index, char)) = chars.next() {
        if char == '`' {
            in_backticks = !in_backticks;
        } else if !in_backticks {
            if char == '(' {
                parenthesis_depth += 1;
            } else if char == ')' && parenthesis_depth > 0 {
                parenthesis_depth -= 1;
            } else if matches!(char, '.' | '?' | '!')
                && parenthesis_depth == 0
                && chars.peek().is_none_or(|(_, next)| is_py_space(*next))
            {
                let end = index + char.len_utf8();
                sentences.push(py_strip(&reason[start..end]));
                start = end;
            }
        }
    }
    let tail = py_strip(&reason[start..]);
    if !tail.is_empty() {
        sentences.push(tail);
    }
    sentences
}

/// `_calls_are_complete` (blocked_tool_recovery.py:90-94).
fn calls_are_complete(directive: &str) -> bool {
    CALL_FORM
        .find_iter(directive)
        .all(|call| balanced_call_end(directive, call.start()))
}

/// `_balanced_call_end` (blocked_tool_recovery.py:97-122): the call's parentheses close,
/// outside quoted strings.
fn balanced_call_end(text: &str, start: usize) -> bool {
    let Some(open_at) = text[start..].find('(').map(|offset| start + offset) else {
        return false;
    };
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for char in text[open_at..].chars() {
        if let Some(open_quote) = quote {
            if escaped {
                escaped = false;
            } else if char == '\\' {
                escaped = true;
            } else if char == open_quote {
                quote = None;
            }
            continue;
        }
        match char {
            '"' | '\'' => quote = Some(char),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Python's `str.isspace`, which also counts U+001C..U+001F.
fn is_py_space(char: char) -> bool {
    char.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&char)
}

/// Python's `str.strip()`.
fn py_strip(text: &str) -> &str {
    text.trim_matches(is_py_space)
}

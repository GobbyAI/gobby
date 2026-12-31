//! The dormant SessionEnd completion decision.
//!
//! Ports the decision `SessionCoordinator.complete_agent_run`
//! (`src/gobby/hooks/session_coordinator.py:471-686`) makes before it settles a run whose
//! terminal-mode session ended: the result text, the counters, and whether the run completes
//! or fails. The caller reads every fact and passes it in; settling the run, the
//! `pending_terminal_action` deferral and the already-terminal early return stay with the settle
//! path (`termination::terminate_ended_session_run`).

use chrono::{DateTime, Utc};

/// The result sources one session row carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResultSources<'a> {
    pub summary_markdown: Option<&'a str>,
    pub last_assistant_content: Option<&'a str>,
}

/// The run's bound task, passed only when its `closed_at` is set, whatever its status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClosedTask<'a> {
    pub id: &'a str,
    pub seq_num: Option<i64>,
    pub closed_at: DateTime<Utc>,
    pub closed_commit_sha: Option<&'a str>,
}

/// The first incomplete step workflow of the session, already cleared when the session holds an
/// active coordination wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncompleteStep<'a> {
    pub workflow_name: &'a str,
    pub current_step: Option<&'a str>,
    pub exit_condition: Option<&'a str>,
    pub eval_error: Option<&'a str>,
}

/// Every fact the decision reads. Counters are tool calls, then turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionEndFacts<'a> {
    pub session: ResultSources<'a>,
    /// The newest message content this session sent, read only when the session row gives no
    /// result.
    pub message_fallback: Option<&'a str>,
    /// The session row read again after the stats flush, when one was read.
    pub refreshed: Option<ResultSources<'a>>,
    pub run_counters: [i64; 2],
    /// The counters of the refreshed session row when there is one, else of the ended one.
    pub session_counters: [i64; 2],
    pub transcript_counters: Option<[i64; 2]>,
    /// The caller ended the count for lack of time, so the transcript's activity is unknown.
    pub transcript_cut: bool,
    pub attested_turns: u32,
    pub closed_task: Option<ClosedTask<'a>>,
    pub incomplete_step: Option<IncompleteStep<'a>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEndAction {
    Complete,
    Fail { reason: String },
}

/// The decision, shaped for `SessionEndTermination`: the result is the settle path's prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEndDecision {
    pub action: SessionEndAction,
    pub result: String,
    pub tool_calls_count: i32,
    pub turns_used: i32,
}

const NO_ACTIVITY_ERROR: &str = "Agent completed with no activity (0 tool calls, 0 turns)";
/// Names no result text, unlike the no-activity error.
const UNKNOWN_ACTIVITY_ERROR: &str =
    "Agent transcript could not be counted in time, activity unknown";
const INCOMPLETE_STEP_WORKFLOW_ERROR: &str = "Agent session ended before step workflow completed";
/// `_AUTH_PROMPT_RE`'s literals, matched case-insensitively.
const AUTH_PROMPTS: [&str; 5] = [
    "/login",
    "press 1 to trust",
    "not authenticated",
    "invalid api key",
    "api key required",
];

#[must_use]
pub fn decide_session_end(facts: &SessionEndFacts<'_>) -> SessionEndDecision {
    let mut result = row_result(&facts.session)
        .or(facts.message_fallback)
        .unwrap_or("");
    if let Some(refreshed) = facts.refreshed.as_ref().and_then(row_result) {
        result = refreshed;
    }
    let transcript = facts.transcript_counters.unwrap_or([0, 0]);
    let counter = |index: usize| {
        facts.run_counters[index]
            .max(facts.session_counters[index])
            .max(transcript[index])
            .max(0)
    };
    let tool_calls = counter(0);
    let turns = counter(1).max(i64::from(facts.attested_turns));
    let idle = tool_calls == 0 && turns == 0;
    let (action, result) = if let Some(task) = &facts.closed_task {
        (SessionEndAction::Complete, closed_task_result(result, task))
    } else if let Some(step) = &facts.incomplete_step {
        let mut reason = incomplete_step_error(step);
        if idle {
            reason.push_str("\n\n");
            reason.push_str(&idle_error(facts, result));
        }
        (SessionEndAction::Fail { reason }, result.to_owned())
    } else if idle && !(facts.transcript_cut && shows_work(result)) {
        let reason = idle_error(facts, result);
        (SessionEndAction::Fail { reason }, result.to_owned())
    } else {
        (SessionEndAction::Complete, result.to_owned())
    };
    SessionEndDecision {
        action,
        result,
        tool_calls_count: saturate(tool_calls),
        turns_used: saturate(turns),
    }
}

/// `summary_markdown or assistant_text_tail(last_assistant_content)`; empty text falls through.
fn row_result<'a>(row: &ResultSources<'a>) -> Option<&'a str> {
    row.summary_markdown
        .filter(|text| !text.is_empty())
        .or_else(|| {
            row.last_assistant_content
                .map(char_tail)
                .filter(|text| !text.is_empty())
        })
}

/// The last 500 characters, as `text[-500:]` counts them.
fn char_tail(text: &str) -> &str {
    text.char_indices()
        .rev()
        .nth(499)
        .map_or(text, |(start, _)| &text[start..])
}

/// A non-negative counter in the run row's `int4` column.
fn saturate(count: i64) -> i32 {
    i32::try_from(count).unwrap_or(i32::MAX)
}

/// The line a closed task adds to its completed run's result.
pub fn closed_task_details(task: &ClosedTask<'_>) -> String {
    let reference = task.seq_num.map_or_else(
        || {
            let end = task
                .id
                .char_indices()
                .nth(8)
                .map_or(task.id.len(), |(end, _)| end);
            task.id[..end].to_owned()
        },
        |seq| format!("#{seq}"),
    );
    let sha = task
        .closed_commit_sha
        .filter(|sha| !sha.is_empty())
        .unwrap_or("<none>");
    format!(
        "Task completion: task={reference}; closed_at={}; commit_sha={sha}",
        isoformat(task.closed_at)
    )
}

/// `closed_task_completion_result` (`run_completion.py:221-234`).
fn closed_task_result(result: &str, task: &ClosedTask<'_>) -> String {
    let suffix = closed_task_details(task);
    let base = result.trim_end_matches(is_python_space);
    if base.ends_with(&suffix) {
        base.to_owned()
    } else if base.is_empty() {
        suffix
    } else {
        format!("{base}\n\n{suffix}")
    }
}

/// Python's `datetime.isoformat()` for an aware UTC value.
fn isoformat(at: DateTime<Utc>) -> String {
    let seconds = at.format("%Y-%m-%dT%H:%M:%S");
    match at.timestamp_subsec_micros() {
        0 => format!("{seconds}+00:00"),
        micros => format!("{seconds}.{micros:06}+00:00"),
    }
}

/// `_format_incomplete_step_workflow_error` (`session_completion.py:45-63`).
fn incomplete_step_error(step: &IncompleteStep<'_>) -> String {
    let current = step
        .current_step
        .filter(|text| !text.is_empty())
        .unwrap_or("unknown");
    let exit = step
        .exit_condition
        .filter(|text| !text.is_empty())
        .unwrap_or("<none>");
    let mut reason = format!(
        "{INCOMPLETE_STEP_WORKFLOW_ERROR}; workflow={}; current_step={current}; \
         exit_condition={exit}",
        step.workflow_name
    );
    if let Some(error) = step.eval_error {
        reason.push_str("; exit_condition_error=");
        reason.push_str(error);
    }
    reason
}

/// Why a run without any counted activity failed.
fn idle_error(facts: &SessionEndFacts<'_>, result: &str) -> String {
    if facts.transcript_cut {
        UNKNOWN_ACTIVITY_ERROR.to_owned()
    } else {
        no_activity_error(result)
    }
}

/// A result that stands for a run whose activity is unknown. An auth prompt does not.
fn shows_work(result: &str) -> bool {
    !is_blank(result) && !has_auth_prompt(&last_lines(result))
}

fn is_blank(text: &str) -> bool {
    text.trim_matches(is_python_space).is_empty()
}

fn last_lines(result: &str) -> String {
    let lines = python_lines(result);
    lines[lines.len().saturating_sub(20)..].join("\n")
}

fn has_auth_prompt(tail: &str) -> bool {
    let folded = tail.to_lowercase();
    AUTH_PROMPTS.iter().any(|prompt| folded.contains(prompt))
}

/// `format_no_activity_error` (`session_completion.py:32-42`).
fn no_activity_error(result: &str) -> String {
    if is_blank(result) {
        return NO_ACTIVITY_ERROR.to_owned();
    }
    let tail = last_lines(result);
    if has_auth_prompt(&tail) {
        return format!(
            "{NO_ACTIVITY_ERROR} - auth/trust prompt detected in pane output. Check \
             daemon-visible API/provider credentials or Claude Code login state."
        );
    }
    format!("{NO_ACTIVITY_ERROR} - last pane output:\n{tail}")
}

/// `str.isspace`: Unicode `White_Space` plus the four information separators.
fn is_python_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `str.splitlines()`.
fn python_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if !matches!(
            c,
            '\n' | '\r'
                | '\u{b}'
                | '\u{c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        ) {
            continue;
        }
        lines.push(&text[start..index]);
        start = index + c.len_utf8();
        if c == '\r' && chars.peek().is_some_and(|&(_, next)| next == '\n') {
            chars.next();
            start += 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

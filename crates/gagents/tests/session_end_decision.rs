//! `decide_session_end` against `SessionCoordinator.complete_agent_run`
//! (`src/gobby/hooks/session_coordinator.py:471-686`) and its helpers in
//! `src/gobby/hooks/session_completion.py`, `src/gobby/agents/run_completion.py:221-234`,
//! `src/gobby/agents/completion_stats.py:32-57` and `src/gobby/utils/assistant_text.py`.

use chrono::{DateTime, TimeZone, Utc};
use gobby_agents::session_end_decision::{
    ClosedTask, IncompleteStep, ResultSources, SessionEndAction, SessionEndDecision,
    SessionEndFacts, decide_session_end,
};

const NO_ACTIVITY: &str = "Agent completed with no activity (0 tool calls, 0 turns)";
const STEP: &str = "Agent session ended before step workflow completed";

fn facts() -> SessionEndFacts<'static> {
    SessionEndFacts {
        session: ResultSources::default(),
        message_fallback: None,
        refreshed: None,
        run_counters: [0, 0],
        session_counters: [0, 0],
        transcript_counters: None,
        transcript_cut: false,
        attested_turns: 0,
        closed_task: None,
        incomplete_step: None,
    }
}

fn active() -> SessionEndFacts<'static> {
    SessionEndFacts {
        run_counters: [2, 1],
        ..facts()
    }
}

fn complete(result: &str, tool_calls_count: i32, turns_used: i32) -> SessionEndDecision {
    SessionEndDecision {
        action: SessionEndAction::Complete,
        result: result.to_owned(),
        tool_calls_count,
        turns_used,
    }
}

fn fail(reason: &str, result: &str, tool_calls_count: i32, turns_used: i32) -> SessionEndDecision {
    SessionEndDecision {
        action: SessionEndAction::Fail {
            reason: reason.to_owned(),
        },
        result: result.to_owned(),
        tool_calls_count,
        turns_used,
    }
}

fn at(micros: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 17, 10, 0, 0)
        .single()
        .expect("valid time")
        + chrono::Duration::microseconds(i64::from(micros))
}

fn closed(seq_num: Option<i64>, micros: u32, sha: Option<&'static str>) -> ClosedTask<'static> {
    ClosedTask {
        id: "8f1dd81e-1975-43cf-8a1b-705396dd6923",
        seq_num,
        closed_at: at(micros),
        closed_commit_sha: sha,
    }
}

/// `session_coordinator.py:521-544`: the summary, then the last 500 characters of the last
/// assistant message, then the newest message this session sent; empty text falls through.
#[test]
fn the_result_falls_back_from_summary_to_assistant_tail_to_message() {
    let summary = SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some("summary"),
            last_assistant_content: Some("assistant"),
        },
        message_fallback: Some("message"),
        ..active()
    };
    assert_eq!(decide_session_end(&summary), complete("summary", 2, 1));

    let long = format!("{}{}", "a".repeat(10), "é".repeat(500));
    let tail = SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some(""),
            last_assistant_content: Some(&long),
        },
        message_fallback: Some("message"),
        ..active()
    };
    assert_eq!(decide_session_end(&tail), complete(&"é".repeat(500), 2, 1));

    let message = SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some(""),
            last_assistant_content: Some(""),
        },
        message_fallback: Some("message"),
        ..active()
    };
    assert_eq!(decide_session_end(&message), complete("message", 2, 1));
}

/// `session_coordinator.py:578-585`: the session row read after the flush replaces the result
/// when it carries one and keeps the earlier result when it does not.
#[test]
fn the_refreshed_session_row_replaces_the_result_only_when_it_has_one() {
    let replaced = SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some("before"),
            last_assistant_content: None,
        },
        refreshed: Some(ResultSources {
            summary_markdown: None,
            last_assistant_content: Some("after"),
        }),
        ..active()
    };
    assert_eq!(decide_session_end(&replaced), complete("after", 2, 1));

    let kept = SessionEndFacts {
        refreshed: Some(ResultSources {
            summary_markdown: Some(""),
            last_assistant_content: Some(""),
        }),
        ..replaced
    };
    assert_eq!(decide_session_end(&kept), complete("before", 2, 1));
}

/// `completion_stats.py:32-57` and `session_coordinator.py:612`: each counter is the largest of
/// the run, session and transcript values with negatives read as zero, and the turns are at
/// least the attested turns.
#[test]
fn counters_take_the_largest_source_and_the_attested_turns() {
    let merged = SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some("done"),
            last_assistant_content: None,
        },
        run_counters: [3, -1],
        session_counters: [1, 4],
        transcript_counters: Some([5, 2]),
        attested_turns: 7,
        ..facts()
    };
    assert_eq!(decide_session_end(&merged), complete("done", 5, 7));

    let saturated = SessionEndFacts {
        run_counters: [i64::MAX, 1],
        ..merged
    };
    assert_eq!(
        decide_session_end(&saturated),
        complete("done", i32::MAX, 7)
    );

    let negative = SessionEndFacts {
        run_counters: [i64::MIN, i64::MIN],
        session_counters: [i64::MIN, i64::MIN],
        transcript_counters: Some([i64::MIN, i64::MIN]),
        attested_turns: 0,
        ..merged
    };
    assert_eq!(
        decide_session_end(&negative),
        fail(
            &format!("{NO_ACTIVITY} - last pane output:\ndone"),
            "done",
            0,
            0
        )
    );
}

/// `session_coordinator.py:612-617`: attested turns alone are activity.
#[test]
fn attested_turns_alone_complete_the_run() {
    let attested = SessionEndFacts {
        attested_turns: 2,
        ..facts()
    };
    assert_eq!(decide_session_end(&attested), complete("", 0, 2));
}

/// `session_coordinator.py:614-617` and `run_completion.py:221-234`: a closed bound task
/// completes the run even with an incomplete step and no activity, and its close line follows
/// the right-trimmed result once.
#[test]
fn a_closed_task_completes_with_its_close_line() {
    let suffix =
        "Task completion: task=#42; closed_at=2026-12-17T10:00:00+00:00; commit_sha=abc123";
    let task = SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some("base  \n"),
            last_assistant_content: None,
        },
        closed_task: Some(closed(Some(42), 0, Some("abc123"))),
        incomplete_step: Some(IncompleteStep {
            workflow_name: "wf",
            current_step: None,
            exit_condition: None,
            eval_error: None,
        }),
        ..facts()
    };
    assert_eq!(
        decide_session_end(&task),
        complete(&format!("base\n\n{suffix}"), 0, 0)
    );

    let repeated = format!("base\n\n{suffix}\n");
    let once = SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some(&repeated),
            last_assistant_content: None,
        },
        ..task
    };
    assert_eq!(
        decide_session_end(&once),
        complete(&format!("base\n\n{suffix}"), 0, 0)
    );

    let bare = SessionEndFacts {
        session: ResultSources::default(),
        closed_task: Some(closed(None, 123_456, Some(""))),
        ..task
    };
    assert_eq!(
        decide_session_end(&bare),
        complete(
            "Task completion: task=8f1dd81e; closed_at=2026-12-17T10:00:00.123456+00:00; \
             commit_sha=<none>",
            0,
            0
        )
    );
}

/// `session_completion.py:45-63` and `session_coordinator.py:618-640`: an incomplete step
/// fails the run with the step line.
#[test]
fn an_incomplete_step_fails_the_run_with_its_step_line() {
    let unknown = SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some("partial"),
            last_assistant_content: None,
        },
        incomplete_step: Some(IncompleteStep {
            workflow_name: "wf",
            current_step: Some(""),
            exit_condition: Some(""),
            eval_error: None,
        }),
        ..active()
    };
    assert_eq!(
        decide_session_end(&unknown),
        fail(
            &format!("{STEP}; workflow=wf; current_step=unknown; exit_condition=<none>"),
            "partial",
            2,
            1
        )
    );

    let named = SessionEndFacts {
        incomplete_step: Some(IncompleteStep {
            workflow_name: "wf",
            current_step: Some("build"),
            exit_condition: Some("done"),
            eval_error: Some(""),
        }),
        ..unknown
    };
    assert_eq!(
        decide_session_end(&named),
        fail(
            &format!(
                "{STEP}; workflow=wf; current_step=build; exit_condition=done; \
                 exit_condition_error="
            ),
            "partial",
            2,
            1
        )
    );
}

/// `session_coordinator.py:622-623`: with no activity the step line is followed by the
/// no-activity line.
#[test]
fn an_incomplete_step_without_activity_adds_the_no_activity_line() {
    let idle = SessionEndFacts {
        incomplete_step: Some(IncompleteStep {
            workflow_name: "wf",
            current_step: Some("build"),
            exit_condition: None,
            eval_error: None,
        }),
        ..facts()
    };
    assert_eq!(
        decide_session_end(&idle),
        fail(
            &format!(
                "{STEP}; workflow=wf; current_step=build; exit_condition=<none>\n\n{NO_ACTIVITY}"
            ),
            "",
            0,
            0
        )
    );
}

/// `session_completion.py:32-42` and `session_coordinator.py:642-660`: no activity fails the
/// run, naming the last 20 lines of the result, or an auth prompt found in them.
#[test]
fn no_activity_fails_the_run_with_the_pane_tail() {
    let blank = SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some(" \n\t"),
            last_assistant_content: None,
        },
        ..facts()
    };
    assert_eq!(decide_session_end(&blank), fail(NO_ACTIVITY, " \n\t", 0, 0));

    let lines: Vec<String> = (1..=25).map(|n| format!("line {n}")).collect();
    let pane = lines.join("\r\n");
    let output = SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some(&pane),
            last_assistant_content: None,
        },
        ..facts()
    };
    let tail = lines[5..].join("\n");
    assert_eq!(
        decide_session_end(&output),
        fail(
            &format!("{NO_ACTIVITY} - last pane output:\n{tail}"),
            &pane,
            0,
            0
        )
    );

    let prompt = "starting\rPress 1 To TRUST this folder\n";
    let auth = SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some(prompt),
            last_assistant_content: None,
        },
        ..facts()
    };
    assert_eq!(
        decide_session_end(&auth),
        fail(
            &format!(
                "{NO_ACTIVITY} - auth/trust prompt detected in pane output. Check daemon-visible \
                 API/provider credentials or Claude Code login state."
            ),
            prompt,
            0,
            0
        )
    );

    let early = format!("/login\n{}", lines.join("\n"));
    let scrolled = SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some(&early),
            last_assistant_content: None,
        },
        ..facts()
    };
    assert_eq!(
        decide_session_end(&scrolled),
        fail(
            &format!("{NO_ACTIVITY} - last pane output:\n{tail}"),
            &early,
            0,
            0
        )
    );
}

/// `str.isspace` counts `\x1c`-`\x1f` as whitespace and `str.splitlines` splits on
/// `\x0b \x0c \x1c \x1d \x1e \x85 \u2028 \u2029`, `\r\n` and a lone `\r`.
#[test]
fn python_whitespace_and_line_separators_are_matched() {
    let separators =
        "a\u{b}b\u{c}c\u{1c}d\u{1d}e\u{1e}f\u{85}g\u{2028}h\u{2029}i\r\nj\rk\nl\u{1f}m";
    let split = SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some(separators),
            last_assistant_content: None,
        },
        ..facts()
    };
    assert_eq!(
        decide_session_end(&split),
        fail(
            &format!(
                "{NO_ACTIVITY} - last pane output:\na\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\u{1f}m"
            ),
            separators,
            0,
            0
        )
    );

    let separators_only = "\u{1c}\u{1f} \u{3000}";
    let blank = SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some(separators_only),
            last_assistant_content: None,
        },
        ..facts()
    };
    assert_eq!(
        decide_session_end(&blank),
        fail(NO_ACTIVITY, separators_only, 0, 0)
    );

    let task = SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some("base\u{1f}\u{1c}"),
            last_assistant_content: None,
        },
        closed_task: Some(closed(Some(7), 0, None)),
        ..facts()
    };
    assert_eq!(
        decide_session_end(&task),
        complete(
            "base\n\nTask completion: task=#7; closed_at=2026-12-17T10:00:00+00:00; \
             commit_sha=<none>",
            0,
            0
        )
    );
}

const UNKNOWN: &str = "Agent transcript could not be counted in time, activity unknown";

fn left(text: &'static str) -> SessionEndFacts<'static> {
    SessionEndFacts {
        session: ResultSources {
            summary_markdown: Some(text),
            last_assistant_content: None,
        },
        ..facts()
    }
}

/// #27453, no Python counterpart: a count cut for lack of time never reads as no activity. A result
/// completes the run, unless it is an auth prompt, and the failure text carries none of it.
#[test]
fn a_cut_count_leaves_the_activity_unknown() {
    let cut = |text| SessionEndFacts {
        transcript_cut: true,
        ..left(text)
    };
    assert_eq!(decide_session_end(&cut("done")), complete("done", 0, 0));
    for text in ["", " \n\u{1c}", "Not authenticated"] {
        assert_eq!(decide_session_end(&cut(text)), fail(UNKNOWN, text, 0, 0));
    }

    let closed_task = Some(closed(Some(7), 0, None));
    let counted = SessionEndFacts {
        closed_task,
        ..left("")
    };
    let unknown = SessionEndFacts {
        closed_task,
        ..cut("")
    };
    let decision = decide_session_end(&unknown);
    assert_eq!(decision.action, SessionEndAction::Complete);
    assert_eq!(decision, decide_session_end(&counted));
}

/// An unfinished step fails the run whatever the count. Only a cut count says that the activity is
/// unknown; a finished count of nothing keeps the no-activity text.
#[test]
fn an_unfinished_step_names_what_the_count_found() {
    let step = Some(IncompleteStep {
        workflow_name: "wf",
        current_step: Some("polish"),
        exit_condition: None,
        eval_error: None,
    });
    let line = format!("{STEP}; workflow=wf; current_step=polish; exit_condition=<none>");
    for (transcript_cut, activity) in [
        (true, UNKNOWN.to_owned()),
        (false, format!("{NO_ACTIVITY} - last pane output:\npartial")),
    ] {
        let facts = SessionEndFacts {
            transcript_cut,
            incomplete_step: step,
            ..left("partial")
        };
        assert_eq!(
            decide_session_end(&facts),
            fail(&format!("{line}\n\n{activity}"), "partial", 0, 0)
        );
    }
}

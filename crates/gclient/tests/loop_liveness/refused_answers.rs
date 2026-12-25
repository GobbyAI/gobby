//! What the open attention dialog does when the daemon refuses its answer (#27291).

use super::*;

const RESPOND: &str = "/api/attention/run:1/respond";
const ROSTER: &str = "/api/attention/roster";
const CHANGED: &str = "Prompt changed. Your answer was not sent.";
const FAILED: &str = "Your answer was not delivered.";
const UNCERTAIN: &str = "Your answer may not have arrived. Check the terminal.";
const UNAVAILABLE: &str = "Daemon unavailable.";

/// The prompt that replaced the one in `attention_roster`.
fn changed_roster(attention_id: &str, fingerprint: &str) -> Value {
    json!({
        "epoch": "attention-1",
        "seq": 2,
        "entries": [{
            "entry_id": "run:1",
            "attention": {
                "attention_id": attention_id,
                "state": "blocked",
                "kind": "actionable",
                "fingerprint": fingerprint,
                "payload": {
                    "prompt": "Delete the branch?",
                    "options": [
                        {"option": 7, "label": "Keep it"},
                        {"option": 8, "label": "Delete it"}
                    ]
                }
            }
        }]
    })
}

/// How the daemon says that the prompt changed: for a local terminal, for a
/// remote one, and for an episode that ended before the answer came.
fn changed_refusals() -> [(u16, Value); 3] {
    [
        (
            409,
            json!({"detail": {
                "code": "prompt_changed", "attention_id": "att-2", "fingerprint": "fp-2",
            }}),
        ),
        (
            503,
            json!({"detail": {"code": "prompt_changed", "stage": "none"}}),
        ),
        (409, json!({"detail": {"code": "stale_episode"}})),
    ]
}

enum Step {
    Press(KeyCode),
    /// Wait until the screen shows this text.
    Shows(&'static str),
    /// Give an answer nobody asked for the time to reach the mock.
    Settle,
}
use Step::{Press, Settle, Shows};

/// The state after the loop ended.
struct Ended {
    chrome: Chrome,
    screen: String,
    answers: Vec<Value>,
    roster_reads: usize,
}

impl Ended {
    fn titles(&self) -> Vec<&str> {
        self.chrome
            .alert_log
            .iter()
            .map(|toast| toast.title.as_str())
            .collect()
    }
}

/// Answer "Ship this change?" once and have the daemon refuse it with
/// `refusal`. A roster read after that gets `after`. The steps in `sending`
/// run while the answer is on its way, those in `refused` after the refusal.
async fn refuse(
    refusal: (u16, Value),
    after: (u16, Value),
    sending: &[Step],
    refused: &[Step],
) -> Ended {
    let mock = MockDaemon::start("local-token").await;
    // One read when the loop starts, one when the dialog opens.
    for _ in 0..2 {
        mock.enqueue("GET", ROSTER, 200, attention_roster());
    }
    mock.enqueue("GET", ROSTER, after.0, after.1);
    let refusal_held = mock.enqueue_held("POST", RESPOND, refusal.0, refusal.1);
    mock.enqueue("POST", RESPOND, 200, json!({"ok": true}));
    let (mut workspace, home) = two_pane_workspace(&mock, None).await;
    let (backend, draws, frames) = DrawRecorder::new(96, 30);
    let screens = frames.clone();
    let mut terminal = Terminal::new(backend).expect("test terminal");
    let mut chrome = Chrome::dark();
    let (input_tx, input_rx) = mpsc::channel(1);

    let driver = async {
        let probe = LivenessProbe::new(&mock, &input_tx, draws, frames).with_native_hosts(&home);
        probe.ready(2).await;
        probe.key(KeyCode::Char('b'), KeyModifiers::CONTROL).await;
        probe.key(KeyCode::Char('a'), KeyModifiers::NONE).await;
        probe.shows("Ship this change?").await;
        probe.key(KeyCode::Enter, KeyModifiers::NONE).await;
        for (steps, last) in [(sending, false), (refused, true)] {
            for step in steps.iter().chain([&Settle]) {
                match step {
                    Press(code) => probe.key(*code, KeyModifiers::NONE).await,
                    Shows(text) => probe.shows(text).await,
                    Settle => probe.draws_continue().await,
                }
            }
            if !last {
                refusal_held.notify_one();
            }
        }
        drop(input_tx);
    };

    let mut switch = TerminalGuard::recording().0;
    let (result, ()) = tokio::join!(
        run_live_loop(
            &mut workspace,
            &mut terminal,
            &mut chrome,
            input_rx,
            &mut switch
        ),
        driver
    );
    result.expect("live loop exits cleanly");
    let requests = mock.requests();
    let screen = screens.lock().expect("recorded frames").last().cloned();
    let ended = Ended {
        chrome,
        screen: screen.expect("the loop drew a frame"),
        answers: requests
            .iter()
            .filter(|request| request.method == "POST" && request.target == RESPOND)
            .map(|request| request.body.clone().expect("an answer has a body"))
            .collect(),
        roster_reads: requests
            .iter()
            .filter(|request| request.method == "GET" && request.target == ROSTER)
            .count(),
    };
    mock.shutdown().await;
    ended
}

fn first_answer() -> Value {
    json!({"attention_id": "att-1", "fingerprint": "fp-1", "answer": {"option": 1}})
}

#[tokio::test]
async fn a_changed_prompt_replaces_the_refused_one_and_takes_only_a_new_answer() {
    // A new episode, and the same episode showing another prompt.
    for (attention_id, fingerprint) in [("att-2", "fp-2"), ("att-1", "fp-2")] {
        for refusal in changed_refusals() {
            let ended = refuse(
                refusal.clone(),
                (200, changed_roster(attention_id, fingerprint)),
                &[],
                &[
                    Shows("Delete the branch?"),
                    Shows("Prompt changed."),
                    Press(KeyCode::Down),
                    Shows(" ▸ Keep it"),
                    Press(KeyCode::Enter),
                    Shows("Response sent."),
                ],
            )
            .await;
            assert_eq!(
                ended.answers,
                [
                    first_answer(),
                    json!({
                        "attention_id": attention_id,
                        "fingerprint": fingerprint,
                        "answer": {"option": 7},
                    }),
                ],
                "{refusal:?}: the new prompt gets its own answer, never the old one"
            );
            assert_eq!(ended.titles(), [CHANGED, "Response sent."], "{refusal:?}");
            assert!(ended.chrome.dialog.is_none(), "{refusal:?}");
        }
    }
}

/// Whoever presses Enter twice has not read the prompt that came in between.
#[tokio::test]
async fn enter_does_not_answer_a_replaced_prompt_before_a_selection() {
    let sending: [(&str, &[Step]); 3] = [
        ("nothing pressed", &[]),
        // The selection of the old prompt is not one of the new prompt.
        ("Down before the swap", &[Press(KeyCode::Down)]),
        ("Up before the swap", &[Press(KeyCode::Up)]),
    ];
    for refusal in changed_refusals() {
        for (case, sending) in &sending {
            let ended = refuse(
                refusal.clone(),
                (200, changed_roster("att-2", "fp-2")),
                sending,
                &[
                    Shows("Delete the branch?"),
                    Shows("Prompt changed."),
                    Press(KeyCode::Enter),
                    Settle,
                    Press(KeyCode::Enter),
                ],
            )
            .await;
            assert_eq!(ended.answers, [first_answer()], "{refusal:?}, {case}");
            assert!(ended.chrome.dialog.is_some(), "{refusal:?}, {case}: open");
            assert_eq!(ended.titles(), [CHANGED], "{refusal:?}, {case}");
            for label in ["Keep it", "Delete it"] {
                assert!(
                    ended.screen.contains(&format!("   {label}"))
                        && !ended.screen.contains(&format!("▸ {label}")),
                    "{refusal:?}, {case}: {label:?} is drawn and not marked"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_replaced_prompt_takes_the_option_that_the_screen_marks() {
    let rows: [(&[KeyCode], &'static str, u64); 4] = [
        (&[KeyCode::Down], " ▸ Keep it", 7),
        (&[KeyCode::Down, KeyCode::Down], " ▸ Delete it", 8),
        (&[KeyCode::Up], " ▸ Delete it", 8),
        (&[KeyCode::Up, KeyCode::Up], " ▸ Keep it", 7),
    ];
    for (keys, marked, option) in rows {
        let mut steps = vec![Shows("Delete the branch?"), Shows("Prompt changed.")];
        steps.extend(keys.iter().map(|code| Press(*code)));
        steps.extend([
            Shows(marked),
            Press(KeyCode::Enter),
            Shows("Response sent."),
        ]);
        let [refusal, ..] = changed_refusals();
        let after = (200, changed_roster("att-2", "fp-2"));
        let ended = refuse(refusal, after, &[], &steps).await;
        assert_eq!(
            ended.answers,
            [
                first_answer(),
                json!({
                    "attention_id": "att-2",
                    "fingerprint": "fp-2",
                    "answer": {"option": option},
                }),
            ],
            "{keys:?}"
        );
        assert!(ended.chrome.dialog.is_none(), "{keys:?}");
    }
}

#[tokio::test]
async fn a_replaced_prompt_without_options_waits_for_text() {
    let mut roster = changed_roster("att-2", "fp-2");
    roster["entries"][0]["attention"]["payload"]["options"] = json!([]);
    let [refusal, ..] = changed_refusals();
    let ended = refuse(
        refusal,
        (200, roster),
        &[],
        &[
            Shows("Delete the branch?"),
            Shows("Prompt changed."),
            Press(KeyCode::Enter),
            Settle,
            Press(KeyCode::Char('n')),
            Press(KeyCode::Char('o')),
            Shows(" > no"),
            Press(KeyCode::Enter),
            Shows("Response sent."),
        ],
    )
    .await;
    assert_eq!(
        ended.answers,
        [
            first_answer(),
            json!({"attention_id": "att-2", "fingerprint": "fp-2", "answer": {"text": "no"}}),
        ]
    );
}

#[tokio::test]
async fn a_changed_prompt_closes_the_dialog_when_no_new_prompt_is_known() {
    let gone = json!({"epoch": "attention-1", "seq": 2, "entries": []});
    let mut unanswerable = changed_roster("att-2", "fp-2");
    unanswerable["entries"][0]["attention"]["kind"] = json!("non_actionable");
    let mut another_run = changed_roster("att-2", "fp-2");
    another_run["entries"][0]["entry_id"] = json!("run:2");
    let rosters = [
        ("the refused prompt again", (200, attention_roster())),
        ("no entry", (200, gone)),
        ("nothing to answer", (200, unanswerable)),
        ("another run's prompt", (200, another_run)),
        ("no roster", (503, json!({"detail": "down"}))),
    ];
    for refusal in changed_refusals() {
        for (case, after) in &rosters {
            let refused = [Shows("Prompt changed.")];
            let ended = refuse(refusal.clone(), after.clone(), &[], &refused).await;
            assert!(
                ended.chrome.dialog.is_none(),
                "{refusal:?}, {case}: the refused prompt is no longer open"
            );
            assert_eq!(ended.answers, [first_answer()], "{refusal:?}, {case}");
            assert_eq!(ended.titles(), [CHANGED], "{refusal:?}, {case}");
            assert_eq!(ended.roster_reads, 3, "{refusal:?}, {case}: one new read");
        }
    }
}

#[tokio::test]
async fn any_other_refusal_names_its_cause_and_keeps_the_dialog() {
    let coded = |code: &str, stage: &str| json!({"detail": {"code": code, "stage": stage}});
    let rows = [
        (502, coded("injection_indeterminate", "partial"), UNCERTAIN),
        (502, coded("injection_failed", "none"), FAILED),
        (
            503,
            json!({"detail": {"code": "attention_unavailable"}}),
            UNAVAILABLE,
        ),
        (503, json!({"detail": "down"}), UNAVAILABLE),
        (502, json!("bad gateway"), UNAVAILABLE),
    ];
    for (status, body, title) in rows {
        let ended = refuse(
            (status, body.clone()),
            (200, changed_roster("att-2", "fp-2")),
            &[],
            // The first words, short enough to stay on one row of the toast.
            &[Shows(&title[..18])],
        )
        .await;
        assert_eq!(ended.titles(), [title], "{status} {body}");
        assert!(ended.chrome.dialog.is_some(), "{status} {body}");
        assert_eq!(ended.answers, [first_answer()], "{status} {body}");
        assert_eq!(ended.roster_reads, 2, "{status} {body}: no new read");
    }
}

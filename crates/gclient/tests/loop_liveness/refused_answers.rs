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
                    "options": [{"option": 7, "label": "Keep it"}]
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

/// The state after the loop ended.
struct Ended {
    chrome: Chrome,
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
/// `refusal`. A roster read after that gets `after`. Once the screen shows
/// `expect`, and with `answer_next`, answer the prompt that is open by then.
async fn refuse(
    refusal: (u16, Value),
    after: (u16, Value),
    expect: &[&str],
    answer_next: bool,
) -> Ended {
    let mock = MockDaemon::start("local-token").await;
    // One read when the loop starts, one when the dialog opens.
    for _ in 0..2 {
        mock.enqueue("GET", ROSTER, 200, attention_roster());
    }
    mock.enqueue("GET", ROSTER, after.0, after.1);
    mock.enqueue("POST", RESPOND, refusal.0, refusal.1);
    mock.enqueue("POST", RESPOND, 200, json!({"ok": true}));
    let (mut workspace, home) = two_pane_workspace(&mock, None).await;
    let (backend, draws, frames) = DrawRecorder::new(96, 30);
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
        for text in expect {
            probe.shows(text).await;
        }
        if answer_next {
            probe.key(KeyCode::Enter, KeyModifiers::NONE).await;
            probe.shows("Response sent.").await;
        }
        // Time for an answer nobody asked for to reach the mock.
        probe.draws_continue().await;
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
    let ended = Ended {
        chrome,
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
                &["Delete the branch?", "Keep it", "Prompt changed."],
                true,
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
            let ended = refuse(refusal.clone(), after.clone(), &["Prompt changed."], false).await;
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
            // The first words, short enough to stay on one row of the toast.
            &[&title[..18]],
            false,
        )
        .await;
        assert_eq!(ended.titles(), [title], "{status} {body}");
        assert!(ended.chrome.dialog.is_some(), "{status} {body}");
        assert_eq!(ended.answers, [first_answer()], "{status} {body}");
        assert_eq!(ended.roster_reads, 2, "{status} {body}: no new read");
    }
}

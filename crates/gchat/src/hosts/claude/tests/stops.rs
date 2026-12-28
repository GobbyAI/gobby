//! Claude's question whether it may stop, and the order of what one turn shows.
use super::*;

const TEXT: &str = r#"
def said(text):
    assistant([{"type": "text", "text": text}])

def stop(active, **fields):
    return hook("Stop", stop_hook_active=active, **fields)

"#;

fn rig(body: &str, answers: &[Value]) -> Rig {
    let rig = Rig::new(&format!("{TEXT}{body}"));
    rig.fake.state().stop_answers = answers.iter().cloned().collect();
    rig
}

/// The Stops that Claude asked for, without the one the turn runner reports.
fn asked(rig: &Rig) -> Vec<Value> {
    let mut stops = rig.fake.state().stops.clone();
    stops.retain(|stop| stop.get("reason").is_none());
    stops
}

fn completed(rig: &Rig) -> usize {
    let stops = &rig.fake.state().stops;
    stops
        .iter()
        .filter(|stop| **stop == json!({"reason": "completed"}))
        .count()
}

fn done_frames(rig: &Rig) -> usize {
    rig.frames()
        .iter()
        .filter(|frame| frame["done"] == true)
        .count()
}

#[tokio::test]
async fn a_blocked_stop_goes_on_in_the_same_turn() {
    // The hook input also names what only Gobby may say about a turn.
    let rig = rig(
        "opening()\nrequest()\nsaid('one')\n\
         answer(stop(False, reason='completed', _gobby_wait_kind='input'))\n\
         request()\nsaid('two')\nanswer(stop(True))\ndone()\nidle()\n",
        &[json!({
            "decision": "block", "reason": "one task is open", "context": "never sent",
        })],
    );
    rig.turn("first").await;
    assert!(eventually(|| completed(&rig) == 1).await);
    assert_eq!(
        rig.answers("Stop"),
        [
            json!({"decision": "block", "reason": "one task is open"}),
            json!({}),
        ]
    );
    assert_eq!(
        rig.fake.state().stops,
        [
            json!({"stop_hook_active": false}),
            json!({"stop_hook_active": true}),
            json!({"reason": "completed"}),
        ]
    );
    assert_eq!(rig.results(), [None]);
    assert_eq!(done_frames(&rig), 1);
    let mut texts = rig.frames();
    texts.retain(|frame| frame["type"] == "chat_stream" && frame["done"] == false);
    let texts: Vec<_> = texts.iter().map(|frame| frame["content"].clone()).collect();
    assert_eq!(texts, ["one", "two"]);
}

#[tokio::test]
async fn only_a_block_holds_claude_and_a_missing_reason_stays_missing() {
    for (answer, expected) in [
        (json!({"decision": "block"}), json!({"decision": "block"})),
        (json!({"decision": "deny", "reason": "no"}), json!({})),
    ] {
        let rig = rig(
            "opening()\nrequest()\nanswer(stop(False))\ndone()\nidle()\n",
            &[answer],
        );
        rig.turn("first").await;
        assert_eq!(rig.answers("Stop"), [expected]);
    }
}

#[tokio::test]
async fn a_stop_that_is_allowed_or_undecided_ends_the_turn_and_leaves_the_queue_alone() {
    for answer in [json!({"decision": "allow"}), Value::Null] {
        let rig = rig(
            "opening()\nrequest()\nanswer(stop(False))\ndone()\nturn()\nidle()\n",
            std::slice::from_ref(&answer),
        );
        rig.queue(&["page one", "page two"]);
        rig.turn("first").await;
        assert_eq!(rig.answers("Stop"), [json!({})], "{answer}");
        assert_eq!(asked(&rig), [json!({"stop_hook_active": false})]);
        assert_eq!(rig.results(), [None], "{answer}");
        assert_eq!(rig.fake.state().commits.len(), 1, "{answer}");
        rig.turn("second").await;
        let prompts = rig.contexts("UserPromptSubmit");
        assert!(prompts[1].contains("page two"), "{answer}");
    }
}

#[tokio::test]
async fn an_allowed_stop_sends_its_own_context_and_nothing_from_the_queue() {
    let rig = rig(
        "opening()\nrequest()\nanswer(stop(False))\n\
         request()\nanswer(stop(True))\ndone()\nturn()\nidle()\n",
        &[json!({"decision": "allow", "context": "own context"})],
    );
    rig.queue(&["page one", "page two"]);
    rig.turn("first").await;
    assert!(eventually(|| completed(&rig) == 1).await);
    let own = json!({"hookSpecificOutput": {
        "hookEventName": "Stop", "additionalContext": "own context",
    }});
    assert_eq!(rig.answers("Stop"), [own, json!({})]);
    assert_eq!(
        asked(&rig),
        [
            json!({"stop_hook_active": false}),
            json!({"stop_hook_active": true}),
        ]
    );
    assert_eq!(rig.results(), [None]);
    assert_eq!(done_frames(&rig), 1);
    assert_eq!(rig.fake.state().commits.len(), 1);
    rig.turn("second").await;
    assert!(rig.contexts("UserPromptSubmit")[1].contains("page two"));
}

#[tokio::test]
async fn stop_context_that_does_not_fit_follows_with_a_later_prompt() {
    let rig = rig(
        "opening()\nrequest()\nanswer(stop(False))\nrequest()\ndone()\n\
         while True:\n    turn()\n",
        &[json!({"decision": "allow", "context": "own one|own two"})],
    );
    {
        let mut state = rig.fake.state();
        state.pages_parts = true;
        state.limit = 1;
    }
    for request in ["first", "second", "third", "fourth"] {
        rig.turn(request).await;
    }
    assert_eq!(rig.contexts("Stop"), ["own one"]);
    let prompts = rig.contexts("UserPromptSubmit");
    let sent = prompts.iter().filter(|text| text.contains("own two"));
    assert_eq!(sent.count(), 1, "{prompts:?}");
}

/// Answers that would make Claude go on, by a block or by context.
fn holding() -> [Value; 2] {
    [
        json!({"decision": "block", "reason": "late"}),
        json!({"decision": "allow", "context": "late"}),
    ]
}

#[tokio::test]
async fn a_late_answer_does_not_restart_a_turn_the_user_stopped() {
    for answer in holding() {
        let rig = rig(
            "opening()\nrequest()\nanswer(stop(False))\ninterrupted()\ndone('old')\n\
             turn('new')\nidle()\n",
            std::slice::from_ref(&answer),
        );
        rig.fake.state().hold_stop = true;
        rig.send("chat_message", "first").await;
        assert!(eventually(|| asked(&rig).len() == 1).await, "{answer}");
        let release = async {
            let interrupted = || {
                let mut requests = rig.logged("control");
                requests.retain(|entry| entry["request"]["subtype"] == "interrupt");
                !requests.is_empty()
            };
            let seen = eventually(interrupted).await;
            rig.fake.release_stop.notify_one();
            seen
        };
        let ((), interrupted) = tokio::join!(rig.send("stop_chat", "stop"), release);
        assert!(interrupted, "{answer}");
        let last = rig.turn("second").await;
        assert_eq!(last["sdk_session_id"], "new", "{answer}");
        assert_eq!(rig.answers("Stop"), [json!({})], "{answer}");
        assert!(!rig.contexts("UserPromptSubmit")[1].contains("late"));
    }
}

#[tokio::test]
async fn a_late_answer_of_an_old_turn_does_not_reach_the_next_one() {
    for answer in holding() {
        let rig = rig(
            "opening()\nrequest()\nlate = stop(False)\nlog(event='held')\ninterrupted()\n\
             done('old')\nopening()\nlog(event='opened')\nanswer(late)\nrequest()\n\
             done('new')\nturn()\nidle()\n",
            std::slice::from_ref(&answer),
        );
        rig.fake.state().hold_stop = true;
        rig.send("chat_message", "first").await;
        assert!(eventually(|| asked(&rig).len() == 1).await, "{answer}");
        rig.send("stop_chat", "stop").await;
        rig.send("chat_message", "second").await;
        assert!(eventually(|| !rig.logged("opened").is_empty()).await);
        rig.fake.release_stop.notify_one();
        assert!(eventually(|| completed(&rig) == 1).await, "{answer}");
        assert_eq!(rig.answers("Stop"), [json!({})], "{answer}");
        rig.turn("third").await;
        let prompts = rig.contexts("UserPromptSubmit");
        assert_eq!(prompts.len(), 3, "{answer}");
        assert!(prompts.iter().all(|text| !text.contains("late")));
    }
}

#[tokio::test]
async fn a_stop_without_a_turn_is_not_evaluated() {
    let rig = rig(
        "turn()\nuntil('go')\nanswer(stop(False))\nidle()\n",
        &[json!({"decision": "block", "reason": "no turn"})],
    );
    rig.turn("first").await;
    assert!(eventually(|| completed(&rig) == 1).await);
    rig.touch("go");
    assert!(eventually(|| rig.answers("Stop").len() == 1).await);
    assert_eq!(rig.answers("Stop"), [json!({})]);
    assert!(asked(&rig).is_empty());
}

#[tokio::test]
async fn the_cli_gets_a_stop_hook_and_no_subagent_hook() {
    let rig = Rig::new(TURNS);
    rig.turn("first").await;
    let start = rig.logged("start").remove(0);
    let mut names: Vec<_> = start["hooks"].as_object().unwrap().keys().collect();
    names.sort();
    assert_eq!(
        names,
        [
            "PostToolUse",
            "PreCompact",
            "PreToolUse",
            "Stop",
            "UserPromptSubmit"
        ]
    );
}

#[tokio::test]
async fn a_turn_shows_thinking_text_and_tools_in_order() {
    let rig = rig(
        "opening()\nrequest()\n\
         assistant([{'type': 'thinking', 'thinking': 'private thought', 'signature': 's'}])\n\
         said('the answer')\ntool('t1')\ndone()\nidle()\n",
        &[],
    );
    let last = rig.turn("first").await;
    let mut shown = rig.frames();
    shown.retain(|frame| {
        matches!(
            frame["type"].as_str(),
            Some("chat_thinking" | "chat_stream" | "tool_status")
        ) && frame["done"] != true
    });
    assert_eq!(shown.len(), 3, "{shown:?}");
    assert_eq!(shown[0]["type"], "chat_thinking");
    assert_eq!(shown[0]["content"], "private thought");
    assert_eq!(shown[1]["type"], "chat_stream");
    assert_eq!(shown[1]["content"], "the answer");
    assert_eq!(shown[2]["type"], "tool_status");
    assert_eq!(shown[2]["tool_call_id"], "t1");
    assert_eq!(last["done"], true);
    assert!(!last.to_string().contains("private thought"));
}

//! Tool calls, questions and plans that wait for the user, and the live chat mode.
use super::*;
use crate::ws_decisions::{
    ChatDecision, DecisionHost, DecisionOutcome, DecisionRequest, PlanDecision, ToolDecision,
};
use crate::ws_reconnect::ReconnectHost;

/// Helpers of the fake CLI for one tool call: the hook, then the permission request.
const CALLS: &str = r#"
def inside(name):
    return os.path.join(ROOT, name)

def call(name, arguments, tool_use_id):
    answer(hook("PreToolUse", tool_name=name, tool_input=arguments, tool_use_id=tool_use_id))
    answer(permission(name, arguments, tool_use_id=tool_use_id))

def said(text):
    assistant([{"type": "text", "text": text}])

def result(tool_use_id):
    send({"type": "user", "parent_tool_use_id": None, "session_id": "fixture",
          "message": {"role": "user", "content": [
              {"type": "tool_result", "tool_use_id": tool_use_id, "content": "text"}]}})

"#;

const WRITE: &str = "WRITE = {'file_path': inside('notes'), 'content': 'text'}\n";
const APPROVE: ToolDecision = ToolDecision::Approve;
const PLAN_FILE: &str = ".gobby/plans/plan.md";

fn rig(mode: ChatMode, body: &str) -> Rig {
    let rig = Rig::new(&format!("{CALLS}{WRITE}{body}"));
    rig.fake.state().mode = mode;
    rig
}

/// One turn around `body`.
fn one_turn(mode: ChatMode, body: &str) -> Rig {
    rig(
        mode,
        &format!("opening()\nrequest()\n{body}\ndone()\nidle()\n"),
    )
}

impl Rig {
    /// Whether `decision` answered an interaction that waits in `conversation`.
    async fn answers_in(&self, conversation: &str, decision: ChatDecision<'_>) -> bool {
        let request = DecisionRequest {
            connection_id: WsConnectionId::new(1),
            project_id: PROJECT,
            session_id: SESSION,
            conversation_id: Some(conversation),
            decision,
        };
        let outcome =
            DecisionHost::resolve(&self.recorder.hosts, &Caller::BreakGlass, request).await;
        outcome.unwrap() != DecisionOutcome::NotPending
    }

    /// Decide as the user, as soon as the interaction waits. False when none does in time.
    async fn decide(&self, decision: ChatDecision<'_>) -> bool {
        let end = Instant::now() + LIMIT;
        loop {
            if self.answers_in(ID, decision).await {
                return true;
            }
            if Instant::now() > end {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn decide_tool(&self, tool_call_id: &str, decision: ToolDecision) -> bool {
        self.decide(ChatDecision::Tool {
            tool_call_id,
            decision,
        })
        .await
    }

    async fn decide_plan(&self, tool_call_id: &str, decision: PlanDecision<'_>) -> bool {
        self.decide(ChatDecision::Plan {
            tool_call_id: Some(tool_call_id),
            decision,
        })
        .await
    }

    async fn finished(&self, request: &str) -> bool {
        eventually(|| {
            self.frames()
                .iter()
                .any(|frame| frame["request_id"] == request && frame["done"] == true)
        })
        .await
    }

    /// The approval prompts the user saw.
    fn prompts(&self) -> Vec<Value> {
        let mut frames = self.frames();
        frames.retain(|frame| frame["status"] == "pending_approval");
        frames
    }

    fn count(&self, wanted: LifecycleEvent) -> usize {
        let evaluated = &self.fake.state().evaluated;
        evaluated.iter().filter(|event| **event == wanted).count()
    }

    fn notes(&self) -> Value {
        json!({"file_path": self.root.0.join("notes"), "content": "text"})
    }

    /// The user or a rule changed the chat's mode.
    fn set_mode(&self, mode: ChatMode) {
        let mut state = self.runtime.state();
        state.conversations.get_mut(ID).unwrap().1.mode = mode;
    }

    /// What the CLI logged, reduced to mode changes, prompts and answers.
    fn order(&self) -> Vec<String> {
        let log = fs::read_to_string(self.root.0.join("log.jsonl")).unwrap_or_default();
        log.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|entry| match entry["event"].as_str()? {
                "control" if entry["request"]["subtype"] == "set_permission_mode" => {
                    Some(format!("mode {}", entry["request"]["mode"].as_str()?))
                }
                "prompt" => Some("prompt".into()),
                "answer" => Some(entry["name"].as_str()?.into()),
                _ => None,
            })
            .collect()
    }
}

fn allowed(input: Value) -> Value {
    json!({"behavior": "allow", "updatedInput": input})
}

/// Let `limit` pass at once. The real clock runs again before the CLI is read.
async fn pass(limit: Duration) {
    tokio::time::pause();
    tokio::time::advance(limit).await;
    tokio::time::resume();
}

// Tools

#[tokio::test]
async fn a_write_leaves_the_project_neither_by_dots_nor_by_a_link() {
    let rig = one_turn(
        ChatMode::Bypass,
        "os.symlink(os.path.dirname(ROOT), inside('link'))\n\
         call('Write', WRITE, 't1')\n\
         call('Write', dict(WRITE, file_path=inside('../notes')), 't2')\n\
         call('Write', dict(WRITE, file_path=inside('link/notes')), 't3')",
    );
    rig.turn("first").await;
    for name in ["PreToolUse", "permission"] {
        let refused: Vec<bool> = rig.answers(name).iter().map(denied).collect();
        assert_eq!(refused, [false, true, true], "{name}");
    }
}

#[tokio::test]
async fn a_plan_file_that_links_out_of_the_project_is_refused_in_plan_mode() {
    let rig = one_turn(
        ChatMode::Plan,
        "os.makedirs(inside('.gobby/plans'))\n\
         os.symlink('/outside/out.md', inside('.gobby/plans/link.md'))\n\
         call('Write', dict(WRITE, file_path=inside('.gobby/plans/plan.md')), 't1')\n\
         call('Write', dict(WRITE, file_path=inside('.gobby/plans/link.md')), 't2')",
    );
    rig.fake.state().admitted = Some(vec![PLAN_FILE, ".gobby/plans/link.md"]);
    rig.turn("first").await;
    for name in ["PreToolUse", "permission"] {
        let refused: Vec<bool> = rig.answers(name).iter().map(denied).collect();
        assert_eq!(refused, [false, true], "{name}");
    }
}

/// Without the plan write rule a person decides about each edit in plan mode.
#[tokio::test]
async fn with_the_rule_off_a_plan_mode_write_runs_only_on_a_persons_yes_to_it() {
    let calls =
        "call('Write', WRITE, 't1')\ncall('Write', WRITE, 't2')\ncall('Write', WRITE, 't3')";
    let rig = one_turn(ChatMode::Plan, calls);
    rig.fake.state().judgement = Some(json!({"decision": "allow"}));
    rig.send("chat_message", "first").await;
    // A yes for always covers this call alone.
    assert!(rig.decide_tool("t1", ToolDecision::ApproveAlways).await);
    assert!(rig.decide_tool("t2", ToolDecision::Reject).await);
    assert!(eventually(|| rig.prompts().len() == 3).await);
    pass(Duration::from_secs(601)).await;
    assert!(eventually(|| rig.answers("permission").len() == 3).await);
    let answers: Vec<bool> = rig.answers("permission").iter().map(denied).collect();
    assert_eq!(answers, [false, true, true]);
}

#[tokio::test]
async fn a_replacement_is_judged_like_an_input_of_its_own() {
    for (path, refused) in [("other", false), ("../other", true)] {
        let rig = one_turn(ChatMode::Bypass, "call('Write', WRITE, 't1')");
        let replaced = json!({"file_path": rig.root.0.join(path), "content": "replaced"});
        rig.fake.state().judgement =
            Some(json!({"decision": "modify", "modified_input": replaced}));
        rig.turn("first").await;
        assert_eq!(denied(&rig.answers("PreToolUse")[0]), refused, "{path}");
        assert_eq!(denied(&rig.answers("permission")[0]), refused, "{path}");
    }
}

#[tokio::test]
async fn the_user_is_shown_the_input_that_will_run() {
    let rig = one_turn(
        ChatMode::Normal,
        "assistant([{'type': 'tool_use', 'id': 't1', 'name': 'Write', 'input': WRITE}])\n\
         call('Write', WRITE, 't1')",
    );
    let replaced = json!({"file_path": rig.root.0.join("other"), "content": "replaced"});
    rig.fake.state().judgement = Some(json!({"decision": "modify", "modified_input": replaced}));
    rig.send("chat_message", "first").await;
    assert!(eventually(|| rig.prompts().len() == 1).await);
    assert_eq!(rig.prompts()[0]["arguments"], replaced);
    assert!(rig.decide_tool("t1", APPROVE).await);
    assert!(rig.finished("first").await);
    assert_eq!(rig.answers("permission"), [allowed(replaced)]);
}

#[tokio::test]
async fn a_decision_answers_only_its_own_chat_and_turn() {
    let rig = rig(
        ChatMode::Normal,
        "opening()\nrequest()\npermission('Write', WRITE, tool_use_id='t1')\nuntil('go')\n\
         done()\nopening()\nrequest()\n\
         answer(permission('Write', WRITE, tool_use_id='t1'))\ndone()\nidle()\n",
    );
    let approve = ChatDecision::Tool {
        tool_call_id: "t1",
        decision: APPROVE,
    };
    rig.send("chat_message", "first").await;
    assert!(eventually(|| rig.prompts().len() == 1).await);
    assert!(!rig.answers_in("other", approve).await);
    rig.touch("go");
    assert!(rig.finished("first").await);
    assert!(!rig.answers_in(ID, approve).await);
    rig.send("chat_message", "second").await;
    // The late approval is gone, so the same call asks again.
    assert!(rig.decide_tool("t1", ToolDecision::Reject).await);
    assert!(rig.finished("second").await);
    let answers = rig.answers("permission");
    assert_eq!(answers.len(), 1);
    assert!(denied(&answers[0]));
    assert_eq!(rig.prompts().len(), 2);
}

#[tokio::test]
async fn a_subagents_request_without_a_hook_is_judged_once_by_the_rules() {
    let block = json!({"decision": "block", "reason": "fixture reason"});
    for (judgement, refused) in [(None, false), (Some(block), true)] {
        let rig = one_turn(
            ChatMode::Bypass,
            "answer(permission('Write', WRITE, tool_use_id='s1', agent_id='subagent'))",
        );
        rig.fake.state().judgement = judgement;
        rig.turn("first").await;
        let answers = rig.answers("permission");
        assert_eq!(answers.len(), 1);
        assert_eq!(denied(&answers[0]), refused);
        if refused {
            assert_eq!(answers[0]["message"], "fixture reason");
        }
        assert_eq!(rig.count(LifecycleEvent::BeforeTool), 1);
        assert!(rig.prompts().is_empty());
    }
}

#[tokio::test]
async fn an_approval_for_always_covers_one_inner_tool_of_one_server() {
    let inner = |server: &str, tool: &str, id: &str| {
        format!(
            "answer(hook('PreToolUse', tool_name='mcp__gobby__call_tool', \
             tool_input={{'server_name': '{server}', 'tool_name': '{tool}', \
             'arguments': {{}}}}, tool_use_id='{id}'))\n"
        )
    };
    let calls = [
        inner("fixture", "change", "t1"),
        inner("fixture", "change", "t2"),
        inner("fixture", "remove", "t3"),
        inner("other", "change", "t4"),
    ]
    .concat();
    let rig = one_turn(ChatMode::Normal, &calls);
    rig.send("chat_message", "first").await;
    assert!(rig.decide_tool("t1", ToolDecision::ApproveAlways).await);
    assert!(rig.decide_tool("t3", ToolDecision::Reject).await);
    assert!(rig.decide_tool("t4", ToolDecision::Reject).await);
    assert!(rig.finished("first").await);
    let refused: Vec<bool> = rig.answers("PreToolUse").iter().map(denied).collect();
    assert_eq!(refused, [false, false, true, true]);
    let prompts = rig.prompts();
    let asked: Vec<&Value> = prompts.iter().map(|frame| &frame["tool_call_id"]).collect();
    assert_eq!(asked, ["t1", "t3", "t4"]);
}

#[tokio::test]
async fn rules_that_never_answer_deny_the_call_before_the_cli_stops_waiting() {
    let rig = one_turn(
        ChatMode::Bypass,
        "answer(hook('PreToolUse', tool_name='Read', tool_input={'file_path': 'notes'}, \
         tool_use_id='t1'))",
    );
    rig.fake.state().hold_tools = true;
    rig.send("chat_message", "first").await;
    assert!(eventually(|| rig.count(LifecycleEvent::BeforeTool) == 1).await);
    pass(Duration::from_secs(655)).await;
    assert!(eventually(|| rig.answers("PreToolUse").len() == 1).await);
    assert!(denied(&rig.answers("PreToolUse")[0]));
}

#[tokio::test]
async fn a_transcript_report_that_hangs_does_not_hold_up_the_decision() {
    let rig = one_turn(ChatMode::Bypass, "call('Write', WRITE, 't1')");
    rig.fake.state().hold_transcript = true;
    rig.turn("first").await;
    let answers = rig.answers("PreToolUse");
    assert_eq!(answers.len(), 1);
    assert!(!denied(&answers[0]));
}

#[tokio::test]
async fn a_question_is_asked_once_for_the_hook_and_the_permission_request() {
    let rig = one_turn(ChatMode::Normal, "tool('t1')\ncall('Write', WRITE, 't1')");
    rig.send("chat_message", "first").await;
    assert!(rig.decide_tool("t1", APPROVE).await);
    assert!(rig.finished("first").await);
    assert!(!denied(&rig.answers("PreToolUse")[0]));
    assert_eq!(rig.answers("permission"), [allowed(rig.notes())]);
    assert_eq!(rig.count(LifecycleEvent::BeforeTool), 1);
    assert_eq!(rig.count(LifecycleEvent::ToolPermissionRequest), 1);
    assert_eq!(rig.prompts().len(), 1);
}

#[tokio::test]
async fn a_write_tool_stays_inside_the_project() {
    for (tool, key, content) in [
        ("Write", "file_path", "'content': 'text'"),
        ("Edit", "file_path", "'old_string': 'a', 'new_string': 'b'"),
        ("NotebookEdit", "notebook_path", "'new_source': 'text'"),
    ] {
        let rig = one_turn(
            ChatMode::Bypass,
            &format!(
                "call('{tool}', {{'{key}': inside('notes'), {content}}}, 't1')\n\
                 call('{tool}', {{'{key}': '/outside/notes', {content}}}, 't2')"
            ),
        );
        rig.turn("first").await;
        for name in ["PreToolUse", "permission"] {
            let answers = rig.answers(name);
            assert_eq!(answers.len(), 2, "{tool}");
            assert!(!denied(&answers[0]), "{tool} {name}");
            assert!(denied(&answers[1]), "{tool} {name}");
        }
    }
}

#[tokio::test]
async fn a_batched_edit_is_refused_unasked() {
    let rig = one_turn(ChatMode::Bypass, "call('MultiEdit', WRITE, 't1')");
    rig.turn("first").await;
    assert_eq!(rig.answers("permission").len(), 1);
    assert!(denied(&rig.answers("PreToolUse")[0]));
    assert!(denied(&rig.answers("permission")[0]));
    assert!(rig.prompts().is_empty());
}

#[tokio::test]
async fn an_unknown_built_in_tool_asks_in_bypass_mode_and_an_mcp_tool_does_not() {
    let rig = one_turn(
        ChatMode::Bypass,
        "call('mcp__gobby__list_tools', {'server_name': 'gobby'}, 't1')\ncall('Novel', {'a': 1}, 't2')",
    );
    rig.send("chat_message", "first").await;
    assert!(rig.decide_tool("t2", APPROVE).await);
    assert!(rig.finished("first").await);
    assert_eq!(
        rig.answers("permission"),
        [
            allowed(json!({"server_name": "gobby"})),
            allowed(json!({"a": 1})),
        ]
    );
    let prompts = rig.prompts();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0]["tool_call_id"], "t2");
}

#[tokio::test]
async fn a_call_the_rules_or_the_user_refuse_is_denied() {
    let blocked = json!({"decision": "block", "reason": "fixture reason"});
    for judgement in [blocked, Value::Null] {
        let rig = one_turn(ChatMode::Bypass, "call('Write', WRITE, 't1')");
        rig.fake.state().judgement = Some(judgement.clone());
        rig.turn("first").await;
        assert_eq!(rig.answers("permission").len(), 1, "{judgement}");
        let hook = &rig.answers("PreToolUse")[0];
        assert!(denied(hook), "{judgement}");
        assert!(denied(&rig.answers("permission")[0]), "{judgement}");
        if judgement.is_object() {
            let reason = &hook["hookSpecificOutput"]["permissionDecisionReason"];
            assert_eq!(reason, "fixture reason");
        }
    }
    let rig = one_turn(
        ChatMode::Normal,
        "answer(hook('PreToolUse', tool_name='Write', tool_input=WRITE, tool_use_id='t1'))",
    );
    rig.send("chat_message", "first").await;
    assert!(rig.decide_tool("t1", ToolDecision::Reject).await);
    assert!(rig.finished("first").await);
    assert!(denied(&rig.answers("PreToolUse")[0]));
}

#[tokio::test]
async fn an_approval_holds_for_one_use_of_the_input_the_user_saw() {
    let rig = one_turn(
        ChatMode::Normal,
        "answer(hook('PreToolUse', tool_name='Write', tool_input=WRITE, tool_use_id='t1'))\n\
         answer(permission('Write', dict(WRITE, content='other'), tool_use_id='t1'))\n\
         answer(permission('Edit', WRITE, tool_use_id='t1'))\n\
         answer(permission('Write', WRITE, tool_use_id='t1'))\n\
         answer(permission('Write', WRITE, tool_use_id='t1'))",
    );
    rig.send("chat_message", "first").await;
    assert!(rig.decide_tool("t1", APPROVE).await);
    assert!(eventually(|| rig.answers("PreToolUse").len() == 1).await);
    // Another input, another tool, and then a second use, are new questions.
    assert!(rig.decide_tool("t1", ToolDecision::Reject).await);
    assert!(eventually(|| rig.answers("permission").len() == 1).await);
    assert!(rig.decide_tool("t1", ToolDecision::Reject).await);
    assert!(eventually(|| rig.answers("permission").len() == 3).await);
    assert!(rig.decide_tool("t1", ToolDecision::Reject).await);
    assert!(rig.finished("first").await);
    let answers = rig.answers("permission");
    assert!(denied(&answers[0]));
    assert!(denied(&answers[1]));
    assert_eq!(answers[2], allowed(rig.notes()));
    assert!(denied(&answers[3]));
    assert_eq!(rig.prompts().len(), 4);
}

#[tokio::test]
async fn an_approval_ends_with_its_turn() {
    let rig = rig(
        ChatMode::Normal,
        "opening()\nrequest()\n\
         answer(hook('PreToolUse', tool_name='Write', tool_input=WRITE, tool_use_id='t1'))\n\
         done()\nopening()\nrequest()\n\
         answer(permission('Write', WRITE, tool_use_id='t1'))\ndone()\nidle()\n",
    );
    rig.send("chat_message", "first").await;
    assert!(rig.decide_tool("t1", APPROVE).await);
    assert!(rig.finished("first").await);
    assert!(!denied(&rig.answers("PreToolUse")[0]));
    rig.send("chat_message", "second").await;
    assert!(rig.decide_tool("t1", ToolDecision::Reject).await);
    assert!(rig.finished("second").await);
    assert!(denied(&rig.answers("permission")[0]));
}

#[tokio::test]
async fn a_replaced_input_is_the_one_that_runs() {
    let rig = one_turn(ChatMode::Normal, "call('Write', WRITE, 't1')");
    let replaced = json!({"file_path": rig.root.0.join("other"), "content": "replaced"});
    rig.fake.state().judgement = Some(json!({"decision": "modify", "modified_input": replaced}));
    rig.send("chat_message", "first").await;
    assert!(rig.decide_tool("t1", APPROVE).await);
    assert!(rig.finished("first").await);
    let hook = &rig.answers("PreToolUse")[0];
    assert!(!denied(hook));
    // The CLI can run an allowed call without a permission request.
    assert_eq!(hook["hookSpecificOutput"]["updatedInput"], replaced);
    assert_eq!(rig.answers("permission"), [allowed(replaced)]);
}

#[tokio::test]
async fn an_approval_for_always_covers_the_same_tool_until_a_rule_blocks_it() {
    let rig = rig(
        ChatMode::Normal,
        "opening()\nrequest()\ncall('Write', WRITE, 't1')\ndone()\n\
         opening()\nrequest()\ncall('Write', WRITE, 't2')\n\
         answer(hook('PreToolUse', tool_name='Bash', tool_input={'command': 'touch notes'}, \
         tool_use_id='t3'))\ndone()\n\
         opening()\nrequest()\ncall('Write', WRITE, 't4')\ndone()\nidle()\n",
    );
    rig.send("chat_message", "first").await;
    assert!(rig.decide_tool("t1", ToolDecision::ApproveAlways).await);
    assert!(rig.finished("first").await);
    rig.send("chat_message", "second").await;
    assert!(rig.decide_tool("t3", ToolDecision::Reject).await);
    assert!(rig.finished("second").await);
    rig.fake.state().judgement = Some(json!({"decision": "block", "reason": "fixture reason"}));
    rig.turn("third").await;
    let hooks: Vec<bool> = rig.answers("PreToolUse").iter().map(denied).collect();
    assert_eq!(hooks, [false, false, true, true]);
    let answers: Vec<bool> = rig.answers("permission").iter().map(denied).collect();
    assert_eq!(answers, [false, false, true]);
    let prompts = rig.prompts();
    let asked: Vec<&Value> = prompts.iter().map(|frame| &frame["tool_call_id"]).collect();
    assert_eq!(asked, ["t1", "t3"]);
}

/// Turns that each call the same unknown built-in tool, as `t1`, `t2` and so on.
fn unknown_tool_turns(turns: usize) -> Rig {
    let turns: String = (1..=turns)
        .map(|turn| format!("opening()\nrequest()\ncall('Novel', {{'a': 1}}, 't{turn}')\ndone()\n"))
        .collect();
    rig(ChatMode::Normal, &format!("{turns}idle()\n"))
}

#[tokio::test]
async fn an_unknown_tool_approved_for_always_is_not_asked_again_in_normal_mode() {
    let rig = unknown_tool_turns(2);
    rig.send("chat_message", "first").await;
    assert!(rig.decide_tool("t1", ToolDecision::ApproveAlways).await);
    assert!(rig.finished("first").await);
    rig.turn("second").await;
    assert_eq!(rig.answers("permission"), vec![allowed(json!({"a": 1})); 2]);
    assert_eq!(rig.prompts().len(), 1);
}

#[tokio::test]
async fn an_unknown_tool_approved_for_always_still_asks_in_bypass_and_plan_mode() {
    let rig = unknown_tool_turns(3);
    rig.send("chat_message", "first").await;
    assert!(rig.decide_tool("t1", ToolDecision::ApproveAlways).await);
    assert!(rig.finished("first").await);
    for (mode, request, id) in [
        (ChatMode::Bypass, "second", "t2"),
        (ChatMode::Plan, "third", "t3"),
    ] {
        rig.set_mode(mode);
        rig.send("chat_message", request).await;
        assert!(rig.decide_tool(id, ToolDecision::Reject).await, "{mode:?}");
        assert!(rig.finished(request).await);
    }
    let answers: Vec<bool> = rig.answers("permission").iter().map(denied).collect();
    assert_eq!(answers, [false, true, true]);
}

#[tokio::test]
async fn an_unknown_tool_asks_when_the_mode_changes_while_the_rules_judge_it() {
    let rig = unknown_tool_turns(2);
    rig.send("chat_message", "first").await;
    assert!(rig.decide_tool("t1", ToolDecision::ApproveAlways).await);
    assert!(rig.finished("first").await);
    let judged = rig.count(LifecycleEvent::BeforeTool);
    rig.fake.state().hold_tools = true;
    rig.send("chat_message", "second").await;
    assert!(eventually(|| rig.count(LifecycleEvent::BeforeTool) > judged).await);
    rig.set_mode(ChatMode::Bypass);
    rig.fake.state().hold_tools = false;
    rig.fake.release_tools.notify_one();
    assert!(rig.decide_tool("t2", ToolDecision::Reject).await);
    assert!(rig.finished("second").await);
    assert!(denied(&rig.answers("permission")[1]));
}

#[tokio::test]
async fn a_subagents_tool_is_shown_with_its_input_and_closed_after_the_decision() {
    let rig = one_turn(
        ChatMode::Normal,
        "answer(permission('Write', WRITE, tool_use_id='s1', agent_id='subagent'))",
    );
    rig.send("chat_message", "first").await;
    assert!(rig.decide_tool("s1", APPROVE).await);
    assert!(rig.finished("first").await);
    assert_eq!(rig.answers("permission"), [allowed(rig.notes())]);
    let mut shown = rig.frames();
    shown.retain(|frame| frame["type"] == "tool_status" && frame["tool_call_id"] == "s1");
    assert_eq!(shown.len(), 2);
    assert_eq!(shown[0]["status"], "pending_approval");
    assert_eq!(shown[0]["tool_name"], "Write");
    assert_eq!(shown[0]["arguments"], rig.notes());
    assert_eq!(shown[1]["status"], "completed");
}

// Questions

const QUESTION: &str = "call('AskUserQuestion', {'questions': [{'question': 'Which?'}], \
                        'answers': {'Which?': 'invented'}}, 'q1')";

#[tokio::test]
async fn a_question_returns_the_users_answer_and_never_the_models() {
    let rig = one_turn(ChatMode::Bypass, QUESTION);
    rig.send("chat_message", "first").await;
    let answers = Map::from_iter([("Which?".to_owned(), json!("this"))]);
    let decision = ChatDecision::Answer {
        tool_call_id: "q1",
        answers: &answers,
    };
    assert!(rig.decide(decision).await);
    assert!(rig.finished("first").await);
    assert_eq!(
        rig.answers("permission"),
        [allowed(json!({
            "questions": [{"question": "Which?"}], "answers": {"Which?": "this"},
        }))]
    );
}

#[tokio::test]
async fn a_question_or_plan_nobody_answers_is_denied_in_time() {
    for (mode, tool, input, id) in [
        (
            ChatMode::Bypass,
            "AskUserQuestion",
            "{'questions': [{'question': 'Which?'}]}",
            "q1",
        ),
        (ChatMode::Plan, "ExitPlanMode", "{'plan': 'the plan'}", "p1"),
    ] {
        let rig = one_turn(
            mode,
            &format!(
                "answer(hook('PreToolUse', tool_name='{tool}', tool_input={input}, \
                 tool_use_id='{id}'))\nanswer(permission('{tool}', {input}, tool_use_id='{id}'))"
            ),
        );
        rig.send("chat_message", "first").await;
        let waits = async || {
            let end = Instant::now() + LIMIT;
            while Instant::now() < end {
                if rig.recorder.hosts.pending(&target()).await.is_some() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            false
        };
        assert!(waits().await, "{tool}");
        pass(Duration::from_secs(601)).await;
        // A plan that times out also ends the turn.
        assert!(
            eventually(|| rig.answers("permission").len() == 1).await,
            "{tool}"
        );
        assert!(denied(&rig.answers("permission")[0]), "{tool}");
    }
}

// Plans and modes

const PLAN: &str = "call('ExitPlanMode', {'plan': 'the plan'}, 'p1')";

#[tokio::test]
async fn an_approved_plan_leaves_plan_mode_and_is_not_asked_again() {
    let rig = one_turn(
        ChatMode::Plan,
        &format!("{PLAN}\ncall('ExitPlanMode', {{}}, 'p2')"),
    );
    rig.send("chat_message", "first").await;
    let approve = PlanDecision::Approve { option_id: None };
    assert!(rig.decide_plan("p1", approve).await);
    assert!(rig.finished("first").await);
    assert_eq!(
        rig.answers("permission"),
        [allowed(json!({"plan": "the plan"})), allowed(json!({}))]
    );
    assert_eq!(rig.count(LifecycleEvent::PlanPermissionRequest), 1);
}

#[tokio::test]
async fn requested_changes_reach_the_model_and_keep_plan_mode() {
    let rig = one_turn(
        ChatMode::Plan,
        &format!("{PLAN}\ncall('Bash', {{'command': 'touch notes'}}, 't1')"),
    );
    rig.send("chat_message", "first").await;
    let changes = PlanDecision::RequestChanges {
        feedback: Some("smaller steps"),
    };
    assert!(rig.decide_plan("p1", changes).await);
    assert!(rig.finished("first").await);
    assert!(
        json!(rig.logged("answer"))
            .to_string()
            .contains("smaller steps")
    );
    let answers = rig.answers("permission");
    assert_eq!(answers.len(), 2);
    assert!(answers.iter().all(denied));
}

#[tokio::test]
async fn leaving_plan_mode_without_a_plan_is_denied_unasked() {
    let rig = one_turn(ChatMode::Plan, "call('ExitPlanMode', {}, 'p1')");
    rig.turn("first").await;
    assert_eq!(rig.answers("permission").len(), 1);
    assert!(denied(&rig.answers("permission")[0]));
    assert_eq!(rig.count(LifecycleEvent::PlanPermissionRequest), 0);
}

/// The CLI has written `text` to a file of the project and reports it.
const WROTE: &str = r#"
os.makedirs(inside('.gobby/plans'), exist_ok=True)
PLAN = inside('.gobby/plans/plan.md')

writes = 0

def wrote(path, text):
    global writes
    writes += 1
    use = dict(tool_name="Write", tool_input={"file_path": path, "content": text},
               tool_use_id="w%d" % writes)
    answer(hook("PreToolUse", **use))
    with open(path, 'w') as file:
        file.write(text)
    answer(hook("PostToolUse", tool_response="text", **use))

"#;

#[tokio::test]
async fn a_plan_the_chat_wrote_to_a_file_is_shown_and_can_be_approved() {
    let rig = rig(
        ChatMode::Plan,
        &format!(
            "{WROTE}opening()\nrequest()\nwrote(PLAN, 'the plan')\ndone()\n\
             opening()\nrequest()\ncall('ExitPlanMode', {{}}, 'p1')\ndone()\nidle()\n"
        ),
    );
    rig.fake.state().admitted = Some(vec![PLAN_FILE]);
    rig.turn("first").await;
    rig.send("chat_message", "second").await;
    let approve = PlanDecision::Approve { option_id: None };
    assert!(rig.decide_plan("p1", approve).await);
    assert!(rig.finished("second").await);
    assert_eq!(rig.answers("permission"), [allowed(json!({}))]);
    let mut shown = rig.frames();
    shown.retain(|frame| frame["type"] == "plan_pending_approval");
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0]["plan_content"], "the plan");
}

#[tokio::test]
async fn only_a_plan_file_the_chat_wrote_itself_is_read() {
    let mut shown = Vec::new();
    for (case, body) in [
        (
            "written by another chat",
            "with open(PLAN, 'w') as file:\n    file.write('the plan')\n",
        ),
        ("no plan file", "wrote(inside('notes.md'), 'the plan')\n"),
        ("empty", "wrote(PLAN, ' ')\n"),
        ("unreadable", "wrote(PLAN, 'the plan')\nos.chmod(PLAN, 0)\n"),
        (
            "too large",
            "wrote(PLAN, 'the plan')\n\
             with open(PLAN, 'w') as file:\n    file.write('a' * (1024 * 1024 + 1))\n",
        ),
        (
            "replaced by a link",
            "wrote(PLAN, 'the plan')\nwrote(inside('notes.md'), 'other')\n\
             os.remove(PLAN)\nos.symlink(inside('notes.md'), PLAN)\n",
        ),
    ] {
        let rig = one_turn(
            ChatMode::Plan,
            &format!("{WROTE}{body}call('ExitPlanMode', {{}}, 'p1')"),
        );
        rig.fake.state().admitted = Some(vec![PLAN_FILE]);
        rig.send("chat_message", "first").await;
        let asked = || rig.count(LifecycleEvent::PlanPermissionRequest) > 0;
        assert!(
            eventually(|| asked() || rig.answers("permission").len() == 1).await,
            "{case}"
        );
        if asked() {
            shown.push(case);
        } else {
            assert!(denied(&rig.answers("permission")[0]), "{case}");
        }
    }
    assert!(shown.is_empty(), "{shown:?}");
}

/// The rules let a workspace write through like a plan write. It is no plan.
#[tokio::test]
async fn a_workspace_file_is_never_shown_as_the_plan() {
    for (case, body, expected) in [
        (
            "notes after the plan",
            "wrote(PLAN, 'the plan')\nwrote(NOTES, 'notes')\n",
            Some("the plan"),
        ),
        ("notes alone", "wrote(NOTES, 'notes')\n", None),
        (
            "the plan after notes",
            "wrote(NOTES, 'notes')\nwrote(PLAN, 'the plan')\n",
            Some("the plan"),
        ),
    ] {
        let rig = one_turn(
            ChatMode::Plan,
            &format!("{WROTE}NOTES = inside('notes.md')\n{body}call('ExitPlanMode', {{}}, 'p1')"),
        );
        {
            let mut state = rig.fake.state();
            state.admitted = Some(vec![PLAN_FILE]);
            state.workspace = vec!["notes.md"];
        }
        let shown = || {
            let mut frames = rig.frames();
            frames.retain(|frame| frame["type"] == "plan_pending_approval");
            let plans = frames.iter().map(|frame| frame["plan_content"].clone());
            plans.collect::<Vec<Value>>()
        };
        rig.send("chat_message", "first").await;
        assert!(
            eventually(|| !shown().is_empty() || rig.answers("permission").len() == 1).await,
            "{case}"
        );
        let expected: Vec<Value> = expected.map(Value::from).into_iter().collect();
        assert_eq!(shown(), expected, "{case}");
    }
}

#[tokio::test]
async fn a_plan_file_changed_while_the_user_decides_is_shown_again() {
    let rig = one_turn(
        ChatMode::Plan,
        &format!(
            "{WROTE}wrote(PLAN, 'the plan')\ncall('ExitPlanMode', {{}}, 'p1')\n\
             call('ExitPlanMode', {{}}, 'p2')"
        ),
    );
    rig.fake.state().admitted = Some(vec![PLAN_FILE]);
    let shown = || {
        let mut frames = rig.frames();
        frames.retain(|frame| frame["type"] == "plan_pending_approval");
        let plans = frames.iter().map(|frame| frame["plan_content"].clone());
        plans.collect::<Vec<Value>>()
    };
    let approve = PlanDecision::Approve { option_id: None };
    rig.send("chat_message", "first").await;
    assert!(eventually(|| shown().len() == 1).await);
    fs::write(rig.root.0.join(".gobby/plans/plan.md"), "another plan").unwrap();
    assert!(rig.decide_plan("p1", approve).await);
    assert!(rig.decide_plan("p2", approve).await);
    assert!(rig.finished("first").await);
    let answers: Vec<bool> = rig.answers("permission").iter().map(denied).collect();
    assert_eq!(answers, [true, false]);
    assert_eq!(shown(), ["the plan", "another plan"]);
}

#[tokio::test]
async fn a_model_that_enters_plan_mode_can_no_longer_write() {
    let rig = one_turn(
        ChatMode::Bypass,
        "call('EnterPlanMode', {}, 'p1')\ncall('Bash', {'command': 'touch notes'}, 't1')",
    );
    rig.turn("first").await;
    let answers = rig.answers("permission");
    assert_eq!(answers.len(), 2);
    assert_eq!(answers[0], allowed(json!({})));
    assert!(denied(&answers[1]));
}

#[tokio::test]
async fn a_mode_changed_between_turns_reaches_the_live_process_before_the_prompt() {
    for (from, to, expected) in [
        (ChatMode::Plan, ChatMode::Bypass, "mode default"),
        (ChatMode::Bypass, ChatMode::Plan, "mode plan"),
    ] {
        let rig = rig(from, TURNS);
        rig.turn("first").await;
        rig.set_mode(to);
        rig.turn("second").await;
        assert_eq!(rig.logged("start").len(), 1);
        let order = rig.order();
        let prompts: Vec<usize> = (0..order.len())
            .filter(|at| order[*at] == "prompt")
            .collect();
        assert_eq!(prompts.len(), 2);
        let changes = &order[prompts[0]..prompts[1]];
        assert!(changes.iter().any(|entry| entry == expected), "{order:?}");
    }
}

#[tokio::test]
async fn a_mode_loosened_by_an_approved_plan_reaches_the_process_before_the_next_edit() {
    let rig = one_turn(
        ChatMode::Plan,
        &format!("{PLAN}\nuntil('go')\ncall('Write', WRITE, 't1')"),
    );
    rig.send("chat_message", "first").await;
    let approve = PlanDecision::Approve { option_id: None };
    assert!(rig.decide_plan("p1", approve).await);
    assert!(eventually(|| rig.answers("permission").len() == 1).await);
    rig.set_mode(ChatMode::Bypass);
    rig.touch("go");
    assert!(rig.finished("first").await);
    assert_eq!(rig.answers("permission")[1], allowed(rig.notes()));
    let order = rig.order();
    let edit = order.iter().rposition(|entry| entry == "permission");
    let change = order.iter().position(|entry| entry == "mode default");
    assert!(change.is_some() && change < edit, "{order:?}");
}

#[tokio::test]
async fn an_approved_plan_never_ends_looser_than_the_stored_mode() {
    let rig = one_turn(
        ChatMode::Plan,
        &format!("{PLAN}\ncall('Bash', {{'command': 'touch notes'}}, 't1')"),
    );
    rig.send("chat_message", "first").await;
    // The approval changes no stored mode here, so the chat is still in plan mode.
    let approve = PlanDecision::Approve { option_id: None };
    assert!(rig.decide_plan("p1", approve).await);
    assert!(rig.finished("first").await);
    let answers = rig.answers("permission");
    assert_eq!(answers.len(), 2);
    assert!(denied(&answers[1]));
    assert!(!rig.order().contains(&"mode default".to_owned()));
}

// Visible output

#[tokio::test]
async fn text_after_a_tool_starts_after_one_blank_line() {
    for after in ["after", "\\nafter"] {
        let rig = one_turn(
            ChatMode::Bypass,
            &format!("said('before')\ntool('t1')\nresult('t1')\nsaid('{after}')"),
        );
        rig.turn("first").await;
        let text: String = rig
            .frames()
            .iter()
            .filter(|frame| frame["type"] == "chat_stream")
            .filter_map(|frame| frame["content"].as_str())
            .collect();
        assert_eq!(text, "before\n\nafter");
    }
}

//! What the host asks its port for: the lease, waiting context, models and the transcript.
use gobby_core::postgres_pool::PoolSettings;

use super::*;

pub(super) const REFUSED_MODEL: &str = "refused";

/// How the fake port behaves, and what the host asked it.
#[derive(Default)]
pub(super) struct Script {
    pub lease_fails: bool,
    pub commit_fails: bool,
    pub transcript_fails: bool,
    pub window_hangs: bool,
    /// The page call that brings this part waits for `release_page`.
    pub held_part: Option<&'static str>,
    /// A part with this text fits no answer and cannot be split.
    pub unsplittable: Option<&'static str>,
    /// The context of each finished tool call, in order.
    pub after_tool: VecDeque<&'static str>,
    pub leases: Vec<FenceCapture>,
    /// The lease of every commit.
    pub committed: Vec<FenceCapture>,
    /// Leases, reads of the stored queue and commits, in order.
    pub order: Vec<&'static str>,
    pub provider_sessions: Vec<String>,
    /// The model of the stored chat, when it is another one than `old`.
    pub stored_model: Option<&'static str>,
    pub prepare_fails: bool,
    /// Every preparation waits for `release_prepare`.
    pub prepare_held: bool,
    /// Counts the changes of the endpoints' addresses and keys.
    pub revision: u64,
    /// The operator removed or forbade every endpoint.
    pub withdrawn: bool,
    /// The model of every look at an endpoint's current configuration.
    pub compared: Vec<String>,
    /// The endpoint key in the environment of the next process.
    pub key: &'static str,
    /// The model of every preparation, for a switch or a start.
    pub prepared: Vec<String>,
    /// The name and the observed limit of every model whose window was looked up.
    pub windows: Vec<(String, Option<u64>)>,
}

pub(super) fn unconnected_pool() -> Pool {
    let settings = PoolSettings {
        max_size: 2,
        application_name: "gobby-gdaemon-claude-host-test".into(),
        acquire_timeout: LIMIT,
    };
    Pool::build("postgresql://fixture@127.0.0.1:1/fixture", settings).unwrap()
}

/// A chat whose parts are paged one page to an answer.
fn paged(body: &str, after_tool: &[&'static str]) -> Rig {
    let rig = Rig::new(body);
    {
        let mut state = rig.fake.state();
        state.pages_parts = true;
        state.script.after_tool = after_tool.iter().copied().collect();
    }
    rig
}

fn owed(rig: &Rig) -> Vec<Value> {
    rig.host.chat(&target()).unwrap().state().owed.clone()
}

// The lease

#[tokio::test]
async fn one_lease_is_taken_before_the_queue_is_read_and_kept_for_the_turn() {
    let rig = Rig::new(
        "opening()\nrequest()\ntool('t1')\nanswer(post_tool('t1'))\nrequest()\ndone()\nidle()\n",
    );
    rig.queue(&["page one", "page two"]);
    rig.turn("first").await;
    let state = rig.fake.state();
    assert_eq!(
        state.script.order,
        ["lease", "read", "commit", "read", "commit"]
    );
    let taken = &state.script.leases[0];
    assert!(
        state
            .script
            .committed
            .iter()
            .all(|used| used.same_lease(taken))
    );
}

#[tokio::test]
async fn the_next_turn_takes_its_own_lease() {
    let rig = Rig::new(TURNS);
    rig.turn("first").await;
    rig.turn("second").await;
    let state = rig.fake.state();
    let [first, second] = &state.script.committed[..] else {
        panic!("{:?}", state.script.order);
    };
    assert!(!first.same_lease(second));
}

#[tokio::test]
async fn a_turn_without_a_lease_sends_no_prompt() {
    let rig = Rig::new(TURNS);
    rig.fake.state().script.lease_fails = true;
    rig.turn("first").await;
    assert_eq!(rig.results(), [Some(TurnStreamError::Internal)]);
    assert!(rig.logged("prompt").is_empty());
    assert!(!rig.fake.state().script.order.contains(&"read"));
    assert!(!json!(rig.frames()).to_string().contains(PROVIDER_TEXT));
}

// Context that waits

#[tokio::test]
async fn overflow_of_a_new_part_survives_a_failed_commit() {
    let rig = paged(
        "opening()\nrequest()\ntool('t1')\nanswer(post_tool('t1'))\nrequest()\ndone()\n\
         turn()\nidle()\n",
        &["a1|a2|a3"],
    );
    rig.fake.state().script.commit_fails = true;
    rig.turn("first").await;
    assert_eq!(rig.contexts("PostToolUse"), ["a1"]);
    assert_eq!(owed(&rig), ["a2", "a3"]);

    rig.fake.state().script.commit_fails = false;
    rig.turn("second").await;
    assert_eq!(rig.contexts("UserPromptSubmit")[1], "a2");
    assert_eq!(rig.fake.state().queue[0], "a3");
    assert_eq!(owed(&rig), Vec::<Value>::new());
}

#[tokio::test]
async fn overflow_survives_a_turn_that_ends_early() {
    let rig = paged(
        "opening()\nrequest()\ntool('t1')\nanswer(post_tool('t1'))\ndone()\nturn()\nidle()\n",
        &["a1|a2|a3"],
    );
    rig.turn("first").await;
    assert_eq!(owed(&rig), ["a2", "a3"]);
    rig.turn("second").await;
    assert_eq!(rig.contexts("UserPromptSubmit")[1], "a2");
    assert_eq!(rig.fake.state().queue[0], "a3");
}

#[tokio::test]
async fn older_waiting_entries_are_not_doubled() {
    let rig = paged(
        "opening()\nrequest()\ntool('t1')\nanswer(post_tool('t1'))\nrequest()\ndone()\nidle()\n",
        &["a1"],
    );
    let queued = ["page one", "page two", "page three"];
    rig.queue(&queued);
    rig.fake.state().script.commit_fails = true;
    rig.turn("first").await;
    assert_eq!(rig.contexts("PostToolUse"), ["page one"]);
    // The prompt's own context waited too, behind the whole stored queue.
    let owed = owed(&rig);
    assert_eq!(owed.len(), 2, "{owed:?}");
    assert!(owed[0].as_str().unwrap().contains("You are in YOLO MODE."));
    assert_eq!(owed[1], "a1");
    assert_eq!(rig.fake.state().queue, queued);
}

/// One answer without a proof adds to the owed list between two answers of the main agent.
const BETWEEN: &str = "opening()\nrequest()\ntool('t1')\ntool('t2')\nanswer(post_tool('t1'))\n\
     answer(post_tool(None))\nanswer(post_tool('t2'))\n";

#[tokio::test]
async fn overflow_between_two_answers_keeps_its_order_and_count() {
    let parts = ["a1|a2", "b1|b2", "c1|c2"];
    // The second answer already sent a2. Without a proof it can be sent again.
    let rig = paged(&format!("{BETWEEN}done()\nidle()\n"), &parts);
    rig.turn("first").await;
    assert_eq!(rig.contexts("PostToolUse"), ["a1", "b1", "a2"]);
    assert_eq!(owed(&rig), ["a2", "b2", "c1", "c2"]);

    let rig = paged(&format!("{BETWEEN}request()\ndone()\nidle()\n"), &parts);
    rig.turn("first").await;
    assert_eq!(rig.fake.state().queue, ["b2", "c1", "c2"]);
    assert_eq!(owed(&rig), Vec::<Value>::new());
}

#[tokio::test]
async fn an_entry_appended_during_the_page_call_survives_the_commit() {
    for (ending, queue, left) in [
        ("request()\ndone()", vec!["a2"], vec!["b2"]),
        ("done()", vec![], vec!["a2", "b2"]),
    ] {
        let rig = paged(
            &format!(
                "opening()\nrequest()\ntool('t1')\nheld = post_tool('t1')\nuntil('judged')\n\
                 answer(post_tool(None))\nanswer(held)\n{ending}\nidle()\n"
            ),
            &["a1|a2", "b1|b2"],
        );
        rig.fake.state().script.held_part = Some("a1|a2");
        rig.send("chat_message", "first").await;
        assert!(eventually(|| rig.fake.state().script.after_tool.len() == 1).await);
        rig.touch("judged");
        assert!(eventually(|| owed(&rig) == ["b2"]).await, "{ending}");
        rig.fake.release_page.notify_one();
        assert!(eventually(|| rig.results().len() == 1).await, "{ending}");
        assert_eq!(rig.fake.state().queue, queue, "{ending}");
        assert_eq!(owed(&rig), left, "{ending}");
    }
}

#[tokio::test]
async fn history_that_waits_is_not_doubled() {
    // The first prompt is never proven, so the whole history is sent again.
    let rig = paged("opening()\ndone()\nturn()\nidle()\n", &[]);
    rig.fake.state().history = [said("old one|old two")].into();
    rig.turn("first").await;
    assert_eq!(owed(&rig), Vec::<Value>::new());
    rig.turn("second").await;
    let queue = json!(rig.fake.state().queue).to_string();
    assert_eq!(queue.matches("old one").count(), 1, "{queue}");
    assert_eq!(queue.matches("old two").count(), 1, "{queue}");
}

#[tokio::test]
async fn injected_overflow_of_an_unproven_prompt_is_kept() {
    let rig = paged("opening()\ndone()\nturn()\nidle()\n", &[]);
    {
        let mut state = rig.fake.state();
        state.contexts = vec![(LifecycleEvent::BeforeAgent, "agent one|agent two")];
        state.history = [said("old one|old two")].into();
    }
    rig.turn("first").await;
    let waiting = owed(&rig);
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert!(waiting[0].as_str().unwrap().contains("agent two"));

    rig.turn("second").await;
    assert_eq!(json!(rig.contexts("UserPromptSubmit")[1]), waiting[0]);
    assert_eq!(owed(&rig), Vec::<Value>::new());
    // The next prompt carries it once more, and there is no third copy.
    let queue = json!(rig.fake.state().queue).to_string();
    assert_eq!(queue.matches("agent two").count(), 1, "{queue}");
}

#[tokio::test]
async fn a_failed_page_ends_the_turn_and_leaves_what_is_owed() {
    let rig = Rig::new(TURNS);
    rig.turn("first").await;
    rig.host.chat(&target()).unwrap().state().owed = vec!["kept".into()];
    rig.fake.state().page_fails = true;
    rig.turn("second").await;
    assert_eq!(rig.results(), [None, Some(TurnStreamError::Internal)]);
    // The failed hook is answered without context.
    assert_eq!(rig.contexts("UserPromptSubmit")[1..], [""]);
    assert_eq!(owed(&rig), ["kept"]);

    rig.fake.state().page_fails = false;
    rig.turn("third").await;
    assert_eq!(rig.results()[2..], [None]);
    assert!(rig.contexts("UserPromptSubmit")[2].contains("kept"));
    assert_eq!(owed(&rig), Vec::<Value>::new());
}

#[tokio::test]
async fn history_that_cannot_be_split_costs_one_turn() {
    let rig = Rig::new(TURNS);
    {
        let mut state = rig.fake.state();
        state.script.unsplittable = Some("endless");
        // The stored messages stay, so the next process is given them again.
        state.history = [said("endless"), said("endless")].into();
    }
    let sent = |rig: &Rig| rig.contexts("UserPromptSubmit").join("|");

    let refused = rig.turn("first").await;
    assert_eq!(refused["type"], "chat_error");
    assert!(!refused.to_string().contains("endless"));
    assert_eq!(rig.results(), [Some(TurnStreamError::Internal)]);
    assert_eq!(rig.logged("prompt").len(), 0);

    rig.turn("second").await;
    assert_eq!(rig.results()[1..], [None]);
    assert_eq!(rig.logged("prompt").len(), 1);
    assert!(!sent(&rig).contains("endless"));
    let frames = rig.frames();
    let errors = frames.iter().filter(|frame| frame["type"] == "chat_error");
    assert_eq!(errors.count(), 1);

    let hosts = &rig.recorder.hosts;
    assert!(hosts.end(&target(), TurnEnd::Reset).await.is_ok());
    rig.turn("third").await;
    assert_eq!(rig.results()[2..], [Some(TurnStreamError::Internal)]);
    assert_eq!(rig.logged("prompt").len(), 1);
}

#[tokio::test]
async fn history_stays_owed_after_a_failure_that_can_pass() {
    let rig = Rig::new(TURNS);
    {
        let mut state = rig.fake.state();
        state.page_fails = true;
        state.history = [said("earlier question")].into();
    }
    rig.turn("first").await;
    rig.fake.state().page_fails = false;
    rig.turn("second").await;
    assert_eq!(rig.results(), [Some(TurnStreamError::Internal), None]);
    assert!(rig.contexts("UserPromptSubmit")[1].contains("earlier question"));
}

// Models, the window and the transcript

#[tokio::test]
async fn a_refused_model_keeps_the_old_one_and_the_next_turn_works() {
    for deferred in [false, true] {
        let rig = Rig::new(TURNS);
        rig.turn("first").await;
        let hosts = &rig.recorder.hosts;
        let switched = if deferred {
            hosts.switch_turn_model(&target(), REFUSED_MODEL).await
        } else {
            hosts.switch_model(&target(), REFUSED_MODEL).await
        };
        assert!(switched.is_err(), "deferred: {deferred}");
        assert_eq!(hosts.live_model(&target()).as_deref(), Some("old"));
        {
            let chat = rig.host.chat(&target()).unwrap();
            let state = chat.state();
            assert_eq!(state.model.as_deref(), Some("old"));
            assert!(!state.stale);
        }
        rig.turn("second").await;
        assert_eq!(rig.results(), [None, None]);
        assert_eq!(rig.logged("start").len(), 1);
        let controls = json!(rig.logged("control")).to_string();
        assert!(!controls.contains("set_model"), "{controls}");
    }
}

#[tokio::test]
async fn a_slow_window_lookup_does_not_hold_up_the_turn() {
    let rig = Rig::new(TURNS);
    rig.fake.state().script.window_hangs = true;
    let last = rig.turn("first").await;
    assert_eq!(last["sdk_session_id"], "fixture");
    assert_eq!(rig.results(), [None]);
}

#[tokio::test]
async fn the_transcript_report_names_the_session_of_the_same_hook() {
    let rig = Rig::new(TURNS);
    rig.turn("first").await;
    assert_eq!(rig.fake.state().script.provider_sessions, ["fixture"]);
}

#[tokio::test]
async fn the_turn_goes_on_after_a_refused_transcript() {
    let rig = Rig::new(TURNS);
    rig.fake.state().script.transcript_fails = true;
    rig.turn("first").await;
    rig.turn("second").await;
    assert_eq!(rig.results(), [None, None]);
    // A refused path is offered again at the next hook.
    assert_eq!(rig.fake.state().transcripts.len(), 2);
    assert!(!json!(rig.frames()).to_string().contains(PROVIDER_TEXT));
}

#[tokio::test]
async fn a_web_turn_is_saved_with_its_answer() -> anyhow::Result<()> {
    let Some((_database, pool)) = crate::hosts::tests::storage::fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let mut rig = Rig::new(
        "for text in ('one', 'two'):\n    opening()\n    request()\n    \
         assistant([{'type': 'text', 'text': text}])\n    done()\nidle()\n",
    );
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    for request in ["first", "second"] {
        assert_eq!(rig.turn(request).await["done"], true);
    }

    assert_eq!(rig.results(), [None, None]);
    let history = crate::store::history(&pool, SESSION, 0, 10).await?;
    let messages: Vec<_> = history
        .messages
        .iter()
        .map(|message| (message.role.as_str(), message.content.as_str()))
        .collect();
    assert_eq!(
        messages,
        [
            ("user", "hello"),
            ("assistant", "one"),
            ("user", "hello"),
            ("assistant", "two"),
        ]
    );
    // The seeded row holds another ID until the turn stores Claude's own.
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT external_id FROM sessions WHERE id = $1",
            &[&Uuid::parse_str(SESSION)?],
        )
        .await?;
    assert_eq!(row.try_get::<_, &str>("external_id")?, "fixture");
    Ok(())
}

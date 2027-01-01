//! The chat responder against recording fakes: Python's
//! `tests/communications/test_responder.py` and the answer turns of
//! `tests/communications/test_telegram_decisions.py`, plus the lease rules native adds.
//!
//! Time is paused, so a wait costs nothing and a retry delay is exact. The pool never connects;
//! only its fence is used.

#[path = "responder/fakes.rs"]
mod fakes;

use std::time::Duration;

use anyhow::Result;
use fakes::{Rig, answer, group_message, message};
use gobby_comms::responder::{
    BUSY_RESPONSE, MAX_PENDING_TURNS, RETRY_DELAYS, STATUS_GRACE, STOP_LIMIT,
};
use gobby_comms::telegram_decisions::Responder;
use serde_json::{Value, json};

const CHAT: &str = "chat-1";

fn sent(conversation: &str, content: &str) -> Value {
    json!({"channel": "main", "conversation": conversation, "session": fakes::SESSION, "content": content})
}

#[tokio::test(start_paused = true)]
async fn a_turn_replies_once_in_its_own_conversation() -> Result<()> {
    let rig =
        Rig::new(json!({"responder": {"enabled": true, "agent": "a"}, "allow_from": ["owner"]}))?;
    rig.backend.reply("hello", "reply");
    rig.responder.handle_message(message("hello")).await;
    rig.responder.drain().await;

    assert_eq!(rig.comms.sent(), [sent(CHAT, "reply")]);
    let contexts = rig.backend.contexts();
    assert_eq!(contexts.len(), 1);
    assert_eq!(contexts[0].conversation_id, CHAT);
    assert_eq!(contexts[0].sender_id, "owner");
    assert!(!contexts[0].is_group);
    assert_eq!(contexts[0].responder_config["agent"], "a");

    // A blank reply sends nothing.
    rig.backend.reply("quiet", " \n");
    rig.responder.handle_message(message("quiet")).await;
    rig.responder.drain().await;
    assert_eq!(rig.backend.turns(), ["hello", "quiet"]);
    assert_eq!(rig.comms.sent().len(), 1);
    Ok(())
}

/// The core is the same for every channel type.
#[tokio::test(start_paused = true)]
async fn a_channel_of_another_type_is_answered_too() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.comms.channel_type("discord");
    rig.responder.handle_message(message("hello")).await;
    rig.responder.drain().await;
    assert_eq!(rig.backend.turns(), ["hello"]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn will_respond_says_what_handle_message_does() -> Result<()> {
    let open = Rig::open();
    let mut reaction = message("\u{1f44d}");
    reaction.content_type = "reaction".into();
    let mut stranger = message("hello");
    stranger.metadata_json["external_user_id"] = json!("stranger");
    let mut unknown = message("hello");
    unknown
        .metadata_json
        .as_object_mut()
        .unwrap()
        .remove("external_user_id");
    let mut mailbox = message("approve");
    mailbox.metadata_json["answer_delivery"] = json!("mailbox");
    let everyone = json!({"responder": {"enabled": true}, "allow_from": ["*"]});
    let disabled = json!({"responder": {"enabled": false}, "allow_from": ["owner"]});
    let truthy = json!({"responder": {"enabled": 1}, "allow_from": ["owner"]});
    let operator = json!({
        "responder": {"enabled": true}, "allow_from": ["owner"], "operator_project_id": "p"
    });
    for (name, config, message, expected) in [
        ("turn", &open, message("hello"), true),
        ("command", &open, message("/status"), true),
        ("anyone", &everyone, stranger.clone(), true),
        ("stranger", &open, stranger, false),
        ("no sender", &everyone, unknown, false),
        ("blank", &open, message("  \n"), false),
        ("reaction", &open, reaction, false),
        ("mailbox answer", &open, mailbox, false),
        ("disabled", &disabled, message("hello"), false),
        ("enabled is not true", &truthy, message("hello"), false),
        ("operator's own chat", &operator, message("hello"), false),
    ] {
        let rig = Rig::new(config.clone())?;
        let said = rig.responder.will_respond(&message).await;
        rig.responder.handle_message(message).await;
        rig.responder.drain().await;
        let did = !(rig.backend.turns().is_empty() && rig.backend.commands().is_empty());
        assert_eq!((said, did), (expected, expected), "{name}");
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_group_is_answered_by_its_own_policy() -> Result<()> {
    for (name, policy, groups, sender, mentioned, expected) in [
        (
            "disabled",
            "disabled",
            json!({CHAT: {}}),
            "owner",
            true,
            false,
        ),
        (
            "group not listed",
            "allowlist",
            json!({}),
            "owner",
            true,
            false,
        ),
        (
            "sender not listed",
            "allowlist",
            json!({CHAT: {}}),
            "stranger",
            true,
            false,
        ),
        (
            "not mentioned",
            "allowlist",
            json!({CHAT: {}}),
            "owner",
            false,
            false,
        ),
        (
            "mentioned",
            "allowlist",
            json!({CHAT: {}}),
            "owner",
            true,
            true,
        ),
        (
            "mention not required",
            "allowlist",
            json!({CHAT: {"require_mention": false}}),
            "owner",
            false,
            true,
        ),
        ("open", "open", json!({}), "stranger", true, true),
    ] {
        let rig = Rig::new(json!({
            "responder": {"enabled": true}, "allow_from": ["owner"], "group_policy": policy,
            "require_mention": true, "groups": groups,
        }))?;
        rig.responder
            .handle_message(group_message("hello", sender, mentioned))
            .await;
        rig.responder.drain().await;
        assert_eq!(!rig.backend.turns().is_empty(), expected, "{name}");
    }

    // A group's responder settings override the channel's one by one.
    let rig = Rig::new(json!({
        "responder": {"enabled": true, "agent": "channel", "model": "m"},
        "group_policy": "open",
        "groups": {CHAT: {"responder": {"agent": "group"}}},
    }))?;
    rig.responder
        .handle_message(group_message("hello", "owner", true))
        .await;
    rig.responder.drain().await;
    let contexts = rig.backend.contexts();
    assert!(contexts[0].is_group);
    assert_eq!(
        Value::Object(contexts[0].responder_config.clone()),
        json!({"enabled": true, "agent": "group", "model": "m"})
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_command_runs_at_once_and_anything_else_is_a_turn() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    for (content, command) in [
        ("/new", "new"),
        ("/reset@gobby_bot please", "reset"),
        ("  /STOP now", "stop"),
        ("/status", "status"),
        ("/help\nme", "help"),
    ] {
        rig.responder.handle_message(message(content)).await;
        // Without draining: a command never waits in the queue.
        assert_eq!(
            rig.backend.commands().last().map(String::as_str),
            Some(command),
            "{content}"
        );
        assert_eq!(rig.comms.sent().last(), Some(&sent(CHAT, command)));
    }
    let texts = ["/start", "/newer", "/ new", "say /stop"];
    for content in texts {
        rig.responder.handle_message(message(content)).await;
    }
    rig.responder.drain().await;
    assert_eq!(rig.backend.turns(), texts);
    assert_eq!(rig.backend.commands().len(), 5);
    Ok(())
}

/// Receiving goes on while a turn runs, and `/stop` arrives during that turn.
#[tokio::test(start_paused = true)]
async fn a_slow_turn_holds_up_neither_the_next_message_nor_stop() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.backend.hold("slow");
    let received = async {
        rig.responder.handle_message(message("slow")).await;
        rig.pass().await;
        rig.responder.handle_message(message("next")).await;
        rig.responder.handle_message(message("/stop")).await;
    };
    tokio::time::timeout(Duration::from_secs(1), received).await?;
    assert_eq!(rig.backend.turns(), ["slow"], "one turn at a time");
    assert_eq!(rig.backend.commands(), ["stop"]);

    rig.backend.release();
    rig.responder.drain().await;
    assert_eq!(rig.backend.turns(), ["slow", "next"]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn conversations_do_not_wait_for_each_other() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.backend.hold("slow");
    rig.responder.handle_message(message("slow")).await;
    let mut other = message("elsewhere");
    other.metadata_json["platform_channel_id"] = json!("chat-2");
    rig.backend.reply("elsewhere", "done");
    rig.responder.handle_message(other).await;
    rig.pass().await;
    assert_eq!(rig.comms.sent(), [sent("chat-2", "done")]);
    rig.backend.release();
    rig.responder.drain().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn the_ninth_message_of_a_conversation_is_told_to_wait() -> Result<()> {
    assert_eq!(MAX_PENDING_TURNS, 8);
    let rig = Rig::new(Rig::open())?;
    rig.backend.hold("m0");
    for n in 0..MAX_PENDING_TURNS {
        rig.responder
            .handle_message(message(&format!("m{n}")))
            .await;
    }
    rig.pass().await;
    assert!(rig.comms.sent().is_empty());
    rig.responder.handle_message(message("m8")).await;
    assert_eq!(rig.comms.sent(), [sent(CHAT, BUSY_RESPONSE)]);

    rig.backend.release();
    rig.responder.drain().await;
    let accepted: Vec<_> = (0..MAX_PENDING_TURNS).map(|n| format!("m{n}")).collect();
    assert_eq!(rig.backend.turns(), accepted);
    // The finished turns gave their places back.
    rig.responder.handle_message(message("m9")).await;
    rig.responder.drain().await;
    assert_eq!(rig.backend.turns().last().map(String::as_str), Some("m9"));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_failed_turn_says_nothing_and_lets_the_next_one_run() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.backend.fail("bad");
    rig.backend.reply("good", "fine");
    rig.responder.handle_message(message("bad")).await;
    rig.responder.handle_message(message("good")).await;
    rig.responder.drain().await;
    assert_eq!(rig.backend.turns(), ["bad", "good"]);
    assert_eq!(rig.comms.sent(), [sent(CHAT, "fine")]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_configured_reaction_marks_the_message_while_its_turn_runs() -> Result<()> {
    let config = json!({
        "responder": {"enabled": true, "ack_reaction": " \u{1f440} "}, "allow_from": ["owner"]
    });
    let marked = [
        json!({"channel": "main", "conversation": CHAT, "message": "platform-1", "reaction": "\u{1f440}"}),
        json!({"channel": "main", "conversation": CHAT, "message": "platform-1", "reaction": null}),
    ];
    let rig = Rig::new(config.clone())?;
    rig.backend.fail("bad");
    rig.responder.handle_message(message("bad")).await;
    rig.responder.drain().await;
    assert_eq!(
        rig.comms.reactions(),
        marked,
        "cleared after a failed turn too"
    );

    // A refused reaction is not cleared and does not stop the turn.
    let rig = Rig::new(config)?;
    rig.comms.fail("reaction", 1);
    rig.responder.handle_message(message("hello")).await;
    rig.responder.drain().await;
    assert_eq!(rig.backend.turns(), ["hello"]);
    assert_eq!(rig.comms.reactions(), marked[..1]);

    let rig = Rig::new(Rig::open())?;
    rig.responder.handle_message(message("hello")).await;
    rig.responder.drain().await;
    assert_eq!(rig.backend.turns(), ["hello"]);
    assert!(rig.comms.reactions().is_empty(), "none unless configured");
    Ok(())
}

/// The policy is read again when a queued turn starts.
#[tokio::test(start_paused = true)]
async fn a_sender_removed_while_waiting_gets_no_turn() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    rig.backend.hold("slow");
    rig.responder.handle_message(message("slow")).await;
    rig.responder.handle_message(message("waiting")).await;
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    rig.responder.handle_message(owed.clone()).await;
    rig.pass().await;

    rig.comms
        .configure(json!({"responder": {"enabled": true}, "allow_from": ["someone"]}));
    rig.backend.release();
    rig.responder.drain().await;
    assert_eq!(rig.backend.turns(), ["slow"]);
    assert_eq!(rig.answers.outcome(owed.id), "blocked");
    assert_eq!(rig.comms.shown(), ["1:blocked"]);
    Ok(())
}

// ---- answers to decisions ----------------------------------------------------------------------

/// The arriving message only starts a pass over the ledger's own list.
#[tokio::test(start_paused = true)]
async fn only_an_answer_the_ledger_lists_is_ever_claimed() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    let listed = rig.answers.owe(answer("listed", "pending", 1));
    let foreign = rig
        .answers
        .owe_elsewhere(answer("another machine's", "pending", 1));
    let forged = answer("forged", "pending", 1);
    rig.responder.handle_message(forged).await;
    rig.responder.drain().await;
    rig.responder.handle_message(foreign.clone()).await;
    rig.responder.drain().await;

    assert_eq!(rig.answers.claims(), [listed.id]);
    assert_eq!(rig.backend.turns(), ["listed"]);
    assert_eq!(rig.answers.outcome(listed.id), "delivered");
    assert_eq!(rig.answers.outcome(foreign.id), "pending");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_answer_runs_one_turn_however_often_it_is_queued() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    // Its text looks like a command; an accepted answer is always a turn.
    let owed = rig.answers.owe(answer("/reset", "pending", 1));
    rig.backend.hold("/reset");
    rig.responder.handle_message(owed.clone()).await;
    rig.responder.handle_message(owed.clone()).await;
    rig.bind(1).await;
    rig.pass().await;
    rig.backend.release();
    rig.responder.drain().await;
    rig.responder.handle_message(owed.clone()).await;
    rig.responder.drain().await;

    assert_eq!(rig.backend.turns(), ["/reset"]);
    assert_eq!(rig.answers.claims(), [owed.id], "it was queued once");
    assert!(rig.backend.commands().is_empty());
    assert_eq!(rig.answers.outcome(owed.id), "delivered");
    assert!(
        rig.comms.shown().is_empty(),
        "a first delivery needs no status"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_claim_lost_to_another_turn_runs_nothing() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    let lost = rig.answers.owe(answer("lost", "pending", 1));
    rig.answers.taken_before_claim(lost.id);
    let owed = rig.answers.owe(answer("mine", "pending", 1));
    rig.responder.handle_message(owed).await;
    rig.responder.drain().await;
    assert_eq!(rig.answers.claims().len(), 2);
    assert_eq!(rig.backend.turns(), ["mine"]);
    assert_eq!(rig.answers.outcome(lost.id), "started");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_retried_answer_warns_the_agent_about_the_earlier_attempt() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    let owed = rig.answers.owe(answer("approve", "pending", 2));
    rig.responder.handle_message(owed.clone()).await;
    rig.responder.drain().await;
    assert_eq!(
        rig.backend.turns(),
        [
            "[Retry of a Telegram decision answer, attempt 2. An earlier attempt may have partly \
          run; check what already happened before repeating actions.]\napprove"
        ]
    );
    assert_eq!(rig.comms.shown(), ["2:delivered"]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_failed_answer_is_shown_and_never_run_again() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    rig.backend.fail("approve");
    rig.responder.handle_message(owed.clone()).await;
    rig.responder.drain().await;
    rig.bind(1).await;
    rig.responder.drain().await;
    assert_eq!(rig.backend.turns(), ["approve"]);
    assert_eq!(rig.answers.outcome(owed.id), "failed");
    assert_eq!(rig.comms.shown(), ["1:failed"]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_command_that_panics_says_nothing_and_lets_the_next_one_run() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.backend.panic("status");
    rig.responder.handle_message(message("/status")).await;
    rig.responder.handle_message(message("/help")).await;
    assert_eq!(rig.backend.commands(), ["help"]);
    assert_eq!(rig.comms.sent(), [sent(CHAT, "help")]);
    Ok(())
}

/// A panic ends one turn, and its conversation goes on.
#[tokio::test(start_paused = true)]
async fn a_turn_that_panics_is_a_failed_turn() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    rig.backend.panic("approve");
    rig.backend.panic("chat");
    rig.backend.reply("next", "done");
    rig.responder.handle_message(owed.clone()).await;
    rig.responder.handle_message(message("chat")).await;
    rig.responder.handle_message(message("next")).await;
    rig.wait(Duration::from_secs(5)).await;
    assert_eq!(rig.answers.outcome(owed.id), "failed");
    assert_eq!(rig.comms.shown(), ["1:failed"]);
    assert_eq!(rig.backend.turns(), ["approve", "chat", "next"]);
    assert_eq!(rig.comms.sent(), [sent(CHAT, "done")]);
    Ok(())
}

/// The turn ran, so an answer whose reply is lost is not run again either.
#[tokio::test(start_paused = true)]
async fn an_answer_whose_reply_cannot_be_sent_is_failed() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    rig.backend.reply("approve", "done");
    rig.comms.fail("send", 1);
    rig.responder.handle_message(owed.clone()).await;
    rig.responder.drain().await;
    rig.bind(1).await;
    rig.responder.drain().await;
    assert_eq!(rig.backend.turns(), ["approve"]);
    assert_eq!(rig.answers.outcome(owed.id), "failed");
    assert_eq!(rig.comms.shown(), ["1:failed"]);
    assert!(rig.comms.sent().is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_answer_the_policy_refuses_is_blocked_and_says_so() -> Result<()> {
    for config in [
        json!({"responder": {"enabled": false}, "allow_from": ["owner"]}),
        json!({"responder": {"enabled": true}, "allow_from": ["someone"]}),
    ] {
        let rig = Rig::new(config)?;
        let owed = rig.answers.owe(answer("approve", "pending", 1));
        rig.bind(1).await;
        rig.responder.drain().await;
        assert_eq!(rig.answers.outcome(owed.id), "blocked");
        assert_eq!(rig.comms.shown(), ["1:blocked"]);
        assert!(rig.answers.claims().is_empty());
        assert!(rig.backend.turns().is_empty());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_answer_behind_a_full_conversation_waits_for_a_place() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    rig.backend.hold("m0");
    for n in 0..MAX_PENDING_TURNS {
        rig.responder
            .handle_message(message(&format!("m{n}")))
            .await;
    }
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    rig.responder.handle_message(owed.clone()).await;
    rig.pass().await;
    assert_eq!(rig.answers.outcome(owed.id), "pending");
    assert!(
        rig.comms.sent().is_empty(),
        "an answer is never told to wait"
    );

    rig.backend.release();
    rig.wait(Duration::from_secs(2)).await;
    assert_eq!(rig.answers.outcome(owed.id), "delivered");
    assert_eq!(
        rig.backend.turns().last().map(String::as_str),
        Some("approve")
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_claim_that_fails_is_tried_again() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    rig.answers.fail("claim", 1);
    rig.responder.handle_message(owed.clone()).await;
    rig.pass().await;
    assert_eq!(rig.answers.outcome(owed.id), "pending");
    rig.wait(RETRY_DELAYS[0]).await;
    assert_eq!(rig.answers.outcome(owed.id), "delivered");
    assert_eq!(rig.backend.turns(), ["approve"]);
    Ok(())
}

/// Start-up recovery backs off as Python does, and the last delay repeats.
#[tokio::test(start_paused = true)]
async fn recovery_is_retried_with_growing_delays_and_claims_nothing_before_its_sweep() -> Result<()>
{
    let rig = Rig::new(Rig::open())?;
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    // Before the lease is bound, an arriving answer waits.
    rig.responder.handle_message(owed.clone()).await;
    rig.pass().await;
    assert!(rig.answers.claims().is_empty());

    rig.answers.fail("sweep", 9);
    let start = tokio::time::Instant::now();
    rig.bind(1).await;
    // A message that arrives between two attempts does not get around the sweep.
    rig.responder.handle_message(owed.clone()).await;
    rig.wait(Duration::from_secs(400)).await;

    let at: Vec<u64> = rig
        .answers
        .sweeps()
        .iter()
        .map(|sweep| sweep.duration_since(start).as_secs())
        .collect();
    assert_eq!(at, [0, 1, 3, 7, 15, 31, 63, 123, 183, 243]);
    assert_eq!(rig.answers.claims(), [owed.id]);
    assert!(rig.answers.claimed_after_sweep());
    assert_eq!(rig.answers.outcome(owed.id), "delivered");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_status_telegram_lost_is_shown_again_without_a_second_turn() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.comms.fail("status", 2);
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    rig.backend.fail("approve");
    rig.bind(1).await;
    rig.responder.drain().await;
    assert!(rig.comms.shown().is_empty());
    rig.wait(RETRY_DELAYS[0] + RETRY_DELAYS[1]).await;
    assert_eq!(rig.comms.shown(), ["1:failed"]);
    assert_eq!(rig.backend.turns(), ["approve"]);
    assert_eq!(rig.answers.outcome(owed.id), "failed");

    // One an earlier daemon never showed is shown when the lease starts.
    let rig = Rig::new(Rig::open())?;
    rig.answers.owe(answer("approve", "in_doubt", 1));
    rig.bind(1).await;
    rig.pass().await;
    assert_eq!(rig.comms.shown(), ["1:in_doubt"]);
    assert!(rig.backend.turns().is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn stopping_leaves_the_running_answer_in_doubt_within_the_grace() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    let running = rig.answers.owe(answer("running", "pending", 1));
    let waiting = rig.answers.owe(answer("waiting", "pending", 1));
    rig.backend.hold("running");
    rig.responder.handle_message(running.clone()).await;
    rig.pass().await;
    assert_eq!(rig.answers.outcome(running.id), "started");

    // Telegram does not answer; the stop still ends after the grace.
    rig.comms.hang_status();
    let start = tokio::time::Instant::now();
    rig.responder.stop().await;
    assert_eq!(start.elapsed(), STATUS_GRACE);
    assert_eq!(rig.answers.outcome(running.id), "in_doubt");
    assert_eq!(rig.answers.outcome(waiting.id), "pending");
    rig.responder.handle_message(message("late")).await;
    rig.wait(Duration::from_secs(120)).await;
    assert_eq!(
        rig.backend.turns(),
        ["running"],
        "nothing starts after a stop"
    );
    Ok(())
}

// ---- the lease ---------------------------------------------------------------------------------

/// The lease is lost and won again after the claim and before the turn.
#[tokio::test(start_paused = true)]
async fn an_answer_claimed_under_a_lost_lease_never_starts_its_turn() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    rig.answers.lease_changes_after_claim(2);
    rig.responder.handle_message(owed.clone()).await;
    rig.responder.drain().await;
    assert_eq!(rig.answers.claims(), [owed.id]);
    assert!(rig.backend.turns().is_empty());

    rig.bind(2).await;
    rig.responder.drain().await;
    assert_eq!(rig.answers.outcome(owed.id), "in_doubt");
    assert_eq!(rig.comms.shown(), ["1:in_doubt"]);
    assert!(rig.backend.turns().is_empty());
    Ok(())
}

/// A sweep still being retried when its lease is lost writes nothing under the next one.
#[tokio::test(start_paused = true)]
async fn a_sweep_of_a_lost_lease_writes_nothing() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    let mut started = answer("approve", "started", 1);
    started.metadata_json["answer_epoch"] = json!("earlier");
    let started = rig.answers.owe(started);
    let waiting = rig.answers.owe(answer("waiting", "pending", 1));
    rig.answers.fail("sweep", 1);
    rig.bind(1).await;
    assert_eq!(rig.answers.sweeps().len(), 1);

    rig.change_lease(2);
    rig.wait(Duration::from_secs(120)).await;
    assert_eq!(rig.answers.outcome(started.id), "started");
    assert_eq!(rig.answers.outcome(waiting.id), "pending");
    assert!(rig.comms.shown().is_empty());
    assert!(rig.backend.turns().is_empty());

    rig.bind(2).await;
    rig.responder.drain().await;
    assert_eq!(rig.answers.outcome(started.id), "in_doubt");
    assert_eq!(rig.answers.outcome(waiting.id), "delivered");
    assert_eq!(rig.backend.turns(), ["waiting"]);
    Ok(())
}

/// A turn that outlives its lease cannot record how it ended.
#[tokio::test(start_paused = true)]
async fn a_turn_of_an_earlier_lease_does_not_settle_its_answer() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    rig.backend.hold("approve");
    rig.responder.handle_message(owed.clone()).await;
    rig.pass().await;
    assert_eq!(rig.answers.outcome(owed.id), "started");

    rig.bind(2).await;
    assert_eq!(rig.answers.outcome(owed.id), "in_doubt");
    rig.backend.release();
    rig.responder.drain().await;
    assert_eq!(rig.answers.outcome(owed.id), "in_doubt");
    assert_eq!(rig.backend.turns(), ["approve"]);
    Ok(())
}

/// The same before the next lease has swept: the answer is still started, so only the lease the
/// turn began under refuses the write.
#[tokio::test(start_paused = true)]
async fn a_turn_of_an_earlier_lease_does_not_settle_before_the_next_sweep() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    rig.backend.hold("approve");
    rig.responder.handle_message(owed.clone()).await;
    rig.pass().await;
    assert_eq!(rig.backend.turns(), ["approve"]);

    rig.change_lease(2);
    rig.backend.release();
    rig.responder.drain().await;
    assert_eq!(rig.answers.outcome(owed.id), "started");

    rig.bind(2).await;
    rig.responder.drain().await;
    assert_eq!(rig.answers.outcome(owed.id), "in_doubt");
    assert_eq!(rig.backend.turns(), ["approve"]);
    Ok(())
}

/// No turn goes on acting beside the daemon that holds the next lease.
#[tokio::test(start_paused = true)]
async fn losing_the_lease_stops_the_running_turns() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    rig.backend.hold("approve");
    rig.backend.hold("chat");
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    rig.responder.handle_message(owed.clone()).await;
    rig.pass().await;
    rig.responder.handle_message(message("waiting")).await;
    assert_eq!(rig.backend.running(), 1);

    rig.change_lease(2);
    rig.responder.lose_lease().await;
    assert_eq!(rig.backend.running(), 0);
    assert_eq!(rig.answers.outcome(owed.id), "started");

    rig.bind(2).await;
    rig.responder.drain().await;
    assert_eq!(rig.answers.outcome(owed.id), "in_doubt");
    let shown = rig.comms.shown();
    assert_eq!(shown, ["1:in_doubt"], "a stopped turn did not fail");
    rig.responder.handle_message(message("chat")).await;
    rig.pass().await;
    assert_eq!(rig.backend.running(), 1);

    // The next lease stops them too when nobody reported the loss.
    rig.bind(3).await;
    assert_eq!(rig.backend.running(), 0);
    assert_eq!(rig.backend.turns(), ["approve", "chat"]);
    Ok(())
}

/// Nobody reported the loss yet, so the command itself goes on.
#[tokio::test(start_paused = true)]
async fn a_command_admitted_before_a_lost_lease_neither_writes_nor_replies_after_it() -> Result<()>
{
    for (content, name, ran) in [("/new", "new", 0), ("/status", "status", 1)] {
        let rig = Rig::new(Rig::open())?;
        rig.bind(1).await;
        rig.backend.hold(name);
        let lost = async {
            rig.pass().await;
            assert_eq!(rig.backend.running(), 1);
            rig.change_lease(2);
            rig.backend.release();
        };
        tokio::join!(rig.responder.handle_message(message(content)), lost);
        assert_eq!(rig.backend.commands().len(), ran, "{content}");
        assert!(rig.comms.sent().is_empty(), "{content}");
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn losing_the_lease_stops_a_running_command() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    rig.backend.hold("status");
    let lost = async {
        rig.pass().await;
        assert_eq!(rig.backend.running(), 1);
        rig.change_lease(2);
        rig.responder.lose_lease().await;
        assert_eq!(rig.backend.running(), 0);
    };
    tokio::join!(rig.responder.handle_message(message("/status")), lost);
    assert!(rig.backend.commands().is_empty());
    assert!(rig.comms.sent().is_empty());
    Ok(())
}

/// The platform may have the reply already, so it is not sent a second time.
#[tokio::test(start_paused = true)]
async fn an_answer_whose_reply_was_being_sent_is_in_doubt_after_a_lost_lease() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    rig.backend.reply("approve", "done");
    rig.comms.hang_send();
    rig.responder.handle_message(owed.clone()).await;
    rig.pass().await;
    assert_eq!(rig.comms.sent(), [sent(CHAT, "done")]);

    rig.change_lease(2);
    rig.responder.lose_lease().await;
    rig.bind(2).await;
    rig.wait(Duration::from_secs(120)).await;
    assert_eq!(rig.answers.outcome(owed.id), "in_doubt");
    assert_eq!(rig.comms.shown(), ["1:in_doubt"]);
    assert_eq!(rig.backend.turns(), ["approve"]);
    assert_eq!(rig.comms.sent().len(), 1);
    Ok(())
}

/// In real time, because a turn that blocks its thread also blocks a paused clock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_that_does_not_stop_holds_up_the_end_of_its_lease_only_so_long() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    rig.backend.stick("stuck");
    rig.backend.reply("stuck", "late");
    rig.responder.handle_message(message("stuck")).await;
    while rig.backend.running() == 0 {
        rig.pass().await;
    }

    rig.change_lease(2);
    let start = std::time::Instant::now();
    rig.responder.lose_lease().await;
    assert!(start.elapsed() < STOP_LIMIT * 2);
    assert_eq!(rig.backend.running(), 1, "it is still stuck");

    rig.backend.release();
    while rig.backend.running() > 0 {
        rig.pass().await;
    }
    rig.pass().await;
    assert!(rig.comms.sent().is_empty());
    Ok(())
}

/// Work queued under a lost lease does not claim under the next one.
#[tokio::test(start_paused = true)]
async fn an_answer_still_queued_when_the_lease_changes_runs_once_under_the_new_one() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    rig.backend.hold("slow");
    rig.responder.handle_message(message("slow")).await;
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    rig.responder.handle_message(owed.clone()).await;
    rig.pass().await;

    rig.bind(2).await;
    rig.backend.release();
    rig.wait(Duration::from_secs(5)).await;
    assert_eq!(rig.backend.turns(), ["slow", "approve"]);
    assert_eq!(rig.answers.outcome(owed.id), "delivered");
    assert!(rig.answers.epoch(owed.id).ends_with(":2"));
    Ok(())
}

/// A restart of the terminals ends the services and starts them again under the same lease.
#[tokio::test(start_paused = true)]
async fn an_answer_interrupted_before_a_restart_under_the_same_lease_is_in_doubt() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    rig.backend.hold("approve");
    rig.responder.handle_message(owed.clone()).await;
    rig.pass().await;
    assert_eq!(rig.answers.outcome(owed.id), "started");

    rig.responder.lose_lease().await;
    rig.bind(1).await;
    rig.responder.drain().await;
    assert_eq!(rig.answers.outcome(owed.id), "in_doubt");
    assert_eq!(rig.comms.shown(), ["1:in_doubt"]);
    assert_eq!(rig.backend.turns(), ["approve"], "it does not run again");
    Ok(())
}

/// The daemon revokes the pool's fence only after its services have ended, so the fence alone
/// would still admit a message here.
#[tokio::test(start_paused = true)]
async fn between_two_leases_no_message_starts_anything() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    rig.responder.lose_lease().await;
    rig.responder.handle_message(message("early")).await;
    rig.responder.handle_message(message("/status")).await;
    rig.pass().await;
    assert!(rig.backend.turns().is_empty());
    assert!(rig.backend.commands().is_empty());
    assert!(rig.comms.sent().is_empty());

    rig.bind(1).await;
    rig.responder.handle_message(message("later")).await;
    rig.responder.drain().await;
    assert_eq!(rig.backend.turns(), ["later"]);
    Ok(())
}

/// The channels of a lease connect one after another, and the responder is bound after the last.
#[tokio::test(start_paused = true)]
async fn a_message_between_the_first_channel_and_the_bind_is_answered() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    rig.responder.lose_lease().await;
    rig.responder.open();
    rig.backend.reply("first", "reply");
    rig.backend.hold("first");
    rig.responder.handle_message(message("first")).await;
    rig.pass().await;
    assert_eq!(rig.backend.turns(), ["first"]);

    rig.bind(1).await;
    rig.backend.release();
    rig.responder.drain().await;
    assert_eq!(rig.comms.sent(), [sent(CHAT, "reply")]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_repeated_sweep_leaves_the_current_leases_turn_alone() -> Result<()> {
    let rig = Rig::new(Rig::open())?;
    rig.bind(1).await;
    let owed = rig.answers.owe(answer("approve", "pending", 1));
    rig.backend.hold("approve");
    rig.responder.handle_message(owed.clone()).await;
    rig.pass().await;
    rig.bind(1).await;
    rig.pass().await;
    assert_eq!(rig.answers.outcome(owed.id), "started");
    rig.backend.release();
    rig.responder.drain().await;
    assert_eq!(rig.answers.outcome(owed.id), "delivered");
    assert_eq!(rig.backend.turns(), ["approve"]);
    Ok(())
}

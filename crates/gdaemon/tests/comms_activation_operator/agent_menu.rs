//! The operator's agent menu: the typed `/agent`, its pages, and what a choice answers.
//! Python: `TelegramActionController._send_agent_menu` and `_handle_agent_target_callback`.

use anyhow::{Context, Result};
use gobby_comms::model::ChannelConfig;
use serde_json::{Value, json};
use uuid::Uuid;

use super::native_actions::Native;
use super::{deliver_telegram_update, telegram_channel};

const NOT_AUTHORIZED: &str = "Agent controls require an authorized private chat.";

/// A keyboard as its rows of (text, callback data).
type Keyboard = Vec<Vec<(String, String)>>;

fn keyboard(body: &Value) -> Keyboard {
    let rows = body["reply_markup"]["inline_keyboard"].as_array();
    rows.into_iter()
        .flatten()
        .map(|row| {
            let text = |button: &Value, key: &str| button[key].as_str().unwrap_or("").to_owned();
            let buttons = row.as_array().into_iter().flatten();
            buttons
                .map(|button| (text(button, "text"), text(button, "callback_data")))
                .collect()
        })
        .collect()
}

fn texts(keyboard: &Keyboard) -> Vec<Vec<&str>> {
    keyboard
        .iter()
        .map(|row| row.iter().map(|(text, _)| text.as_str()).collect())
        .collect()
}

fn says(body: &Value, text: &str) -> bool {
    body["text"]
        .as_str()
        .is_some_and(|sent| sent.contains(text))
}

impl Native {
    /// A live top-level seat that runs the definition `name`.
    async fn named_seat(&self, name: &str) -> Result<Uuid> {
        let seat = self.seat("active").await?;
        self.rig
            .pool
            .get()
            .await?
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[&seat, &json!({"_agent_type": name})],
            )
            .await?;
        Ok(seat)
    }

    async fn typed(&self, channel: &ChannelConfig, id: i64, text: &str) -> Result<()> {
        let update = json!({
            "update_id": id,
            "message": {
                "message_id": id,
                "chat": {"id": 4200, "type": "private"},
                "from": {"id": 4200},
                "text": text,
            },
        });
        deliver_telegram_update(&self.rig, channel, &update).await?;
        let client = self.rig.pool.get().await?;
        let stored: i64 = client
            .query_one(
                "SELECT count(*) FROM comms_messages WHERE channel_id = $1 \
                 AND direction = 'inbound' AND platform_message_id = $2",
                &[&channel.id, &id.to_string()],
            )
            .await?
            .get(0);
        assert_eq!(stored, 1, "{text} was not admitted");
        Ok(())
    }

    /// Presses the button `text` of `keyboard` on the menu that was sent last.
    async fn press(&self, channel: &ChannelConfig, keyboard: &Keyboard, text: &str) -> Result<()> {
        let (_, data) = keyboard
            .iter()
            .flatten()
            .find(|(label, _)| label == text)
            .with_context(|| format!("no button {text}"))?;
        let menu = self.menu_ids(channel).await?;
        let menu: i64 = menu.last().context("a stored menu")?.parse()?;
        let id = 20_000 + i64::try_from(self.loopback.requests.lock().unwrap().calls.len())?;
        let update = json!({
            "update_id": id,
            "callback_query": {
                "id": format!("press-{id}"),
                "from": {"id": 4200},
                "message": {"message_id": menu, "chat": {"id": 4200, "type": "private"}},
                "data": data,
            },
        });
        deliver_telegram_update(&self.rig, channel, &update).await
    }

    /// The platform ids of the stored menus, oldest first.
    async fn menu_ids(&self, channel: &ChannelConfig) -> Result<Vec<String>> {
        let client = self.rig.pool.get().await?;
        let rows = client
            .query(
                "SELECT platform_message_id FROM comms_messages \
                 WHERE channel_id = $1 AND direction = 'outbound' AND status = 'sent' \
                   AND metadata_json->>'callback_action' = 'agent_target' \
                 ORDER BY platform_message_id::bigint",
                &[&channel.id],
            )
            .await?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    fn sends(&self) -> Vec<Value> {
        self.loopback.calls("sendMessage")
    }

    fn edits(&self) -> Vec<Value> {
        self.loopback.calls("editMessageText")
    }

    /// The menu that a typed `/agent` sent, which must be the only message so far.
    async fn opened(&self, channel: &ChannelConfig) -> Result<Keyboard> {
        self.typed(channel, 901, "/agent").await?;
        let sent = self.sends();
        assert_eq!(sent.len(), 1, "one menu: {sent:?}");
        Ok(keyboard(&sent[0]))
    }
}

#[tokio::test]
async fn a_typed_agent_command_lists_the_live_seats_and_marks_the_current_one() -> Result<()> {
    let native = Native::new().await?;
    let lane = native.named_seat("lane-bravo").await?;
    let current = native.named_seat("alpha-seat").await?;
    let ended = native.named_seat("ended-seat").await?;
    native.rig.set_status(ended, "ended").await?;
    let foreign = native.rig.project().await?;
    native.rig.session(foreign, "active", "grok", None).await?;
    let responder = native.rig.session(native.project, "active", "comms", None);
    responder.await?;
    let channel = native.saved_channel("menu-typed", current).await?;
    native.start(&channel).await?;

    for (id, text) in [(901, "/agent"), (902, " /AGENT@fixture_bot list")] {
        native.typed(&channel, id, text).await?;
        let sent = native.sends();
        let menu = sent.last().context("a menu")?;
        assert_eq!(sent.len(), usize::try_from(id - 900)?, "{text}: {sent:?}");
        assert!(
            says(menu, "Active agent: Alpha Seat\nChoose an agent:"),
            "{menu}"
        );
        assert_eq!(texts(&keyboard(menu)), [["✓ Alpha Seat", "Lane Bravo"]]);
    }
    assert_eq!(native.target(&channel).await?, json!(current));
    assert!(
        native.mailbox().await?.is_empty(),
        "a command is no message"
    );
    assert!(native.rig.pending(&channel).await?.is_empty());

    for seat in [lane, current] {
        native.rig.set_status(seat, "ended").await?;
    }
    native.typed(&channel, 903, "/agent").await?;
    let sent = native.sends();
    let empty = sent.last().context("an answer")?;
    assert!(says(empty, "No agents are running."), "{empty}");
    assert!(keyboard(empty).iter().flatten().next().is_none());
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// Labels stay within Telegram's button, and equal ones get their session's number.
#[tokio::test]
async fn equal_or_long_labels_are_told_apart() -> Result<()> {
    let native = Native::new().await?;
    let long = "a-very-long-definition-name-that-does-not-fit-a-button";
    let seats = [
        native.named_seat(long).await?,
        native.seat("active").await?,
        native.seat("paused").await?,
        native.named_seat("default").await?,
    ];
    let client = native.rig.pool.get().await?;
    for (number, seat) in (71_i32..).zip(seats) {
        let number = (number != 74).then_some(number);
        client
            .execute(
                "UPDATE sessions SET seq_num = $2 WHERE id = $1",
                &[&seat, &number],
            )
            .await?;
    }
    drop(client);
    let channel = native.saved_channel("menu-labels", seats[1]).await?;
    native.start(&channel).await?;
    let menu = native.opened(&channel).await?;
    let mut shown: Vec<_> = texts(&menu).concat();
    shown.sort_unstable();
    let unnumbered = format!("Codex #{}", &seats[3].to_string()[..8]);
    let mut expected = vec![
        "A Very Long Definition Name That Does Not #71",
        "✓ Codex #72",
        "Codex #73",
        &unnumbered,
    ];
    expected.sort_unstable();
    assert_eq!(shown, expected);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn the_page_buttons_turn_the_menu_in_place() -> Result<()> {
    let native = Native::new().await?;
    let mut seats = Vec::new();
    for number in 10..26 {
        seats.push(native.named_seat(&format!("seat-{number}")).await?);
    }
    let channel = native.saved_channel("menu-pages", seats[0]).await?;
    native.start(&channel).await?;

    let first = native.opened(&channel).await?;
    assert_eq!(first.len(), 8, "seven rows of two and the page row");
    assert_eq!(texts(&first)[0], ["✓ Seat 10", "Seat 11"]);
    assert_eq!(texts(&first)[7], ["Next"]);

    native.press(&channel, &first, "Next").await?;
    let edits = native.edits();
    assert_eq!(edits.len(), 1, "{edits:?}");
    assert!(says(&edits[0], "Active agent: Seat 10\nChoose an agent:"));
    let second = keyboard(&edits[0]);
    assert_eq!(
        texts(&second),
        [vec!["Seat 24", "Seat 25"], vec!["Previous"]]
    );

    native.press(&channel, &second, "Previous").await?;
    let edits = native.edits();
    assert_eq!(edits.len(), 2, "{edits:?}");
    assert_eq!(texts(&keyboard(&edits[1])), texts(&first));
    assert_eq!(native.target(&channel).await?, json!(seats[0]));
    assert_eq!(native.sends().len(), 1, "a page press sends nothing new");
    native.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn a_choice_moves_the_chat_refreshes_the_menu_and_says_so() -> Result<()> {
    for refused in [false, true] {
        let native = Native::new().await?;
        let current = native.named_seat("alpha-seat").await?;
        let lane = native.named_seat("lane-bravo").await?;
        let channel = native.saved_channel("menu-choice", current).await?;
        native.start(&channel).await?;
        let menu = native.opened(&channel).await?;
        native.loopback.requests.lock().unwrap().refuse_edits = refused;

        native.press(&channel, &menu, "Lane Bravo").await?;
        assert_eq!(native.target(&channel).await?, json!(lane));
        let sent = native.sends();
        let refreshed = if refused {
            assert_eq!(sent.len(), 3, "a new menu and the answer: {sent:?}");
            assert_eq!(native.menu_ids(&channel).await?.len(), 2);
            let answer = "Active agent: Lane Bravo. A new menu was sent because the old one \
                          could not refresh.";
            assert!(says(&sent[2], answer), "{}", sent[2]);
            sent[1].clone()
        } else {
            assert_eq!(sent.len(), 2, "only the answer: {sent:?}");
            assert!(says(&sent[1], "Active agent: Lane Bravo"), "{}", sent[1]);
            assert!(keyboard(&sent[1]).is_empty());
            native.edits().pop().context("the refreshed menu")?
        };
        assert!(says(
            &refreshed,
            "Active agent: Lane Bravo\nChoose an agent:"
        ));
        let refreshed = keyboard(&refreshed);
        assert_eq!(texts(&refreshed), [["Alpha Seat", "✓ Lane Bravo"]]);

        // The refreshed buttons work too.
        native.loopback.requests.lock().unwrap().refuse_edits = false;
        native.press(&channel, &refreshed, "Alpha Seat").await?;
        assert_eq!(native.target(&channel).await?, json!(current));
        native.rig.activation.runtime().stop().await;
    }
    Ok(())
}

#[tokio::test]
async fn an_agent_attached_to_another_chat_is_not_taken() -> Result<()> {
    let native = Native::new().await?;
    let current = native.named_seat("alpha-seat").await?;
    let lane = native.named_seat("lane-bravo").await?;
    let targets = json!({"dm:4200": current, "topic:4200:7": lane});
    let channel = native.saved_targets("menu-taken", targets.clone()).await?;
    native.start(&channel).await?;
    let menu = native.opened(&channel).await?;
    native.press(&channel, &menu, "Lane Bravo").await?;
    let sent = native.sends();
    let answer = sent.last().context("an answer")?;
    assert!(
        says(answer, "This agent is attached to another chat."),
        "{answer}"
    );
    let config = native.rig.config(&channel).await?;
    assert_eq!(config["telegram_agent_targets"], targets);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// `*` may open a chat, but only a named sender may see or choose agents.
#[tokio::test]
async fn a_wildcard_sender_gets_neither_menu_nor_labels() -> Result<()> {
    let native = Native::new().await?;
    native.named_seat("alpha-seat").await?;
    for operator in [false, true] {
        let name = format!("menu-wildcard-{operator}");
        let mut channel = telegram_channel(&name, native.project);
        if !operator {
            let removed = channel.config_json.remove("operator_project_id");
            removed.context("the fixture's operator project")?;
        }
        channel
            .config_json
            .insert("allow_from".into(), json!(["*"]));
        native.rig.seed_channel(&channel).await?;
        native.start(&channel).await?;
        let before = native.sends().len();
        native.typed(&channel, 901, "/agent").await?;
        let sent = native.sends().split_off(before);
        assert_eq!(sent.len(), 1, "operator channel {operator}: {sent:?}");
        assert!(says(&sent[0], NOT_AUTHORIZED), "{}", sent[0]);
        assert!(!says(&sent[0], "Alpha Seat"));
        assert!(keyboard(&sent[0]).is_empty());
    }
    native.rig.activation.runtime().stop().await;
    Ok(())
}

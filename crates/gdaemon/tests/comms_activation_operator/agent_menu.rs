//! The operator's agent menu: the typed `/agent`, its pages, and what a choice answers.
//! Python: `TelegramActionController._send_agent_menu` and `_handle_agent_target_callback`.

use anyhow::{Context, Result};
use gobby_comms::model::ChannelConfig;
use gobby_comms::store::{self, MessageQuery, StoreError};
use gobby_comms::telegram_decisions::{ChunkRecorder, StoredEdit};
use gobby_core::route_family::BoxFut;
use gobby_daemon::comms_activation::outbound::SendEnd;
use serde_json::{Value, json};
use tokio::time::{Duration, Instant};
use uuid::Uuid;

use super::native_actions::Native;
use super::{
    WAIT, agent_menu_press, agent_menu_press_in, backend_pid, deliver_telegram_update,
    telegram_channel, wait_until_blocks,
};

const NOT_AUTHORIZED: &str = "Agent controls require an authorized private chat.";

/// A keyboard as its rows of (text, callback data).
pub(super) type Keyboard = Vec<Vec<(String, String)>>;

pub(super) fn keyboard(body: &Value) -> Keyboard {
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

pub(super) fn says(body: &Value, text: &str) -> bool {
    body["text"]
        .as_str()
        .is_some_and(|sent| sent.contains(text))
}

pub(super) fn typed_update(chat: &Value, id: i64, text: &str) -> Value {
    json!({
        "update_id": id,
        "message": {"message_id": id, "chat": chat, "from": {"id": 4200}, "text": text},
    })
}

impl Native {
    /// A live top-level seat that runs the definition `name`.
    async fn named_seat(&self, name: &str) -> Result<Uuid> {
        self.named_seat_in(self.project, name).await
    }

    async fn named_seat_in(&self, project: Uuid, name: &str) -> Result<Uuid> {
        let seat = self.rig.session(project, "active", "codex", None).await?;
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
        let chat = json!({"id": 4200, "type": "private"});
        self.typed_in(channel, &chat, id, text).await
    }

    async fn typed_in(
        &self,
        channel: &ChannelConfig,
        chat: &Value,
        id: i64,
        text: &str,
    ) -> Result<()> {
        let update = typed_update(chat, id, text);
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
        let update = self.press_update(channel, keyboard, text).await?;
        deliver_telegram_update(&self.rig, channel, &update).await
    }

    async fn press_update(
        &self,
        channel: &ChannelConfig,
        keyboard: &Keyboard,
        text: &str,
    ) -> Result<Value> {
        let (_, data) = keyboard
            .iter()
            .flatten()
            .find(|(label, _)| label == text)
            .with_context(|| format!("no button {text}"))?;
        let menu = self.menu_ids(channel).await?;
        let menu: i64 = menu.last().context("a stored menu")?.parse()?;
        let id = 20_000 + i64::try_from(self.loopback.requests.lock().unwrap().calls.len())?;
        Ok(json!({
            "update_id": id,
            "callback_query": {
                "id": format!("press-{id}"),
                "from": {"id": 4200},
                "message": {"message_id": menu, "chat": {"id": 4200, "type": "private"}},
                "data": data,
            },
        }))
    }

    /// A page press on a menu that `issuer` sent, undelivered.
    async fn page_press(&self, issuer: &ChannelConfig, page: Value) -> Result<Value> {
        let payload = json!({"op": "page", "channel_id": issuer.id, "page": page});
        let action = Some("agent_target");
        agent_menu_press(&self.rig, issuer, &self.loopback, action, payload).await
    }

    async fn stored_inbound(&self, channel: &ChannelConfig) -> Result<i64> {
        let client = self.rig.pool.get().await?;
        let row = client
            .query_one(
                "SELECT count(*) FROM comms_messages \
                 WHERE channel_id = $1 AND direction = 'inbound'",
                &[&channel.id],
            )
            .await?;
        Ok(row.get(0))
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

    pub(super) fn sends(&self) -> Vec<Value> {
        self.loopback.calls("sendMessage")
    }

    pub(super) fn edits(&self) -> Vec<Value> {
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

/// The seats of every project, as in Python.
#[tokio::test]
async fn a_typed_agent_command_lists_the_live_seats_and_marks_the_current_one() -> Result<()> {
    let native = Native::new().await?;
    let lane = native.named_seat("lane-bravo").await?;
    let current = native.named_seat("alpha-seat").await?;
    let ended = native.named_seat("ended-seat").await?;
    native.rig.set_status(ended, "ended").await?;
    let elsewhere = native.rig.project().await?;
    let foreign = native.named_seat_in(elsewhere, "zulu-seat").await?;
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
        assert_eq!(
            texts(&keyboard(menu)),
            [vec!["✓ Alpha Seat", "Lane Bravo"], vec!["Zulu Seat"]]
        );
    }
    assert_eq!(native.target(&channel).await?, json!(current));
    assert!(
        native.mailbox().await?.is_empty(),
        "a command is no message"
    );
    assert!(native.rig.pending(&channel).await?.is_empty());

    for seat in [lane, current, foreign] {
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

struct NoChunks;

impl ChunkRecorder for NoChunks {
    fn record(&self, _: Vec<String>) -> BoxFut<'_, Result<(), StoreError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Neither the menu nor a question rewrites a message once the end of the lease has begun.
#[tokio::test]
async fn no_edit_reaches_the_platform_after_the_end_of_a_lease_began() -> Result<()> {
    let native = Native::new().await?;
    let current = native.named_seat("alpha-seat").await?;
    native.named_seat("lane-bravo").await?;
    let channel = native.saved_channel("menu-ended", current).await?;
    native.start(&channel).await?;
    let menu = native.opened(&channel).await?;
    let stored = store::list_messages(&native.rig.pool, &MessageQuery::default()).await?;
    let source = stored
        .iter()
        .find(|row| row.metadata_json["callback_action"] == "agent_target")
        .context("the stored menu")?;

    let activation = &native.rig.activation;
    let cut = Instant::now();
    let record = cut + Duration::from_millis(500);
    activation
        .sender()
        .close(SendEnd::Drain { cut, record })
        .await;
    // How the press ends is not the point: its answer cannot be sent either.
    let _ = native.press(&channel, &menu, "Lane Bravo").await;
    let by_menu = native.edits().len();
    let publisher = activation.decision_publisher().context("question edits")?;
    let edited = publisher
        .edit_stored_message(StoredEdit {
            source,
            content: "synthetic edit",
            chat_id: "4200",
            sender_label: None,
            inline_keyboard: None,
            callback_generation: 0,
            record_chunk_ids: &NoChunks,
        })
        .await;
    let by_question = native.edits().len() - by_menu;
    assert_eq!((by_menu, by_question), (0, 0), "{edited:?}");
    assert!(edited.is_err());
    activation.runtime().stop().await;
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

/// The operator's own choice of another project's seat holds: the chat's next message is its.
#[tokio::test]
async fn a_seat_of_another_project_can_be_chosen_and_keeps_the_chat() -> Result<()> {
    let native = Native::new().await?;
    let current = native.named_seat("alpha-seat").await?;
    let elsewhere = native.rig.project().await?;
    let foreign = native.named_seat_in(elsewhere, "zulu-seat").await?;
    let channel = native.saved_channel("menu-foreign", current).await?;
    native.start(&channel).await?;
    let menu = native.opened(&channel).await?;
    native.press(&channel, &menu, "Zulu Seat").await?;
    let sent = native.sends();
    let answer = sent.last().context("an answer")?;
    assert!(says(answer, "Active agent: Zulu Seat"), "{answer}");

    native.empty_poll(&channel).await?;
    assert_eq!(native.target(&channel).await?, json!(foreign));
    native.typed(&channel, 950, "for the new agent").await?;
    let mailbox = native.mailbox().await?;
    let received: Vec<_> = mailbox.iter().map(|row| (row.2, row.3.as_str())).collect();
    assert_eq!(received, [(foreign, "for the new agent")]);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// Being named in `allow_from` is enough, in a private chat or one of its topics.
#[tokio::test]
async fn a_named_sender_controls_agents_in_any_private_chat() -> Result<()> {
    for case in [
        "two named senders",
        "no operator project",
        "a private topic",
    ] {
        let native = Native::new().await?;
        let lane = native.named_seat("lane-bravo").await?;
        let mut channel = telegram_channel("menu-named", native.project);
        match case {
            "two named senders" => {
                let named = json!(["4200", "4999"]);
                channel.config_json.insert("allow_from".into(), named);
            }
            "no operator project" => {
                let removed = channel.config_json.remove("operator_project_id");
                removed.context("the fixture's operator project")?;
            }
            _ => {}
        }
        native.rig.seed_channel(&channel).await?;
        native.start(&channel).await?;
        let topic = case == "a private topic";
        let in_place = |message: &mut Value| {
            if topic {
                message["message_thread_id"] = json!(7);
                message["is_topic_message"] = json!(true);
            }
        };

        let chat = json!({"id": 4200, "type": "private"});
        let mut command = typed_update(&chat, 901, "/agent");
        in_place(&mut command["message"]);
        deliver_telegram_update(&native.rig, &channel, &command).await?;
        let sent = native.sends();
        assert_eq!(sent.len(), 1, "{case}: {sent:?}");
        let menu = keyboard(&sent[0]);
        assert_eq!(texts(&menu), [["Lane Bravo"]], "{case}: {}", sent[0]);
        let thread = if topic { json!(7) } else { Value::Null };
        assert_eq!(sent[0]["message_thread_id"], thread, "{case}");

        let mut choice = native.press_update(&channel, &menu, "Lane Bravo").await?;
        in_place(&mut choice["callback_query"]["message"]);
        deliver_telegram_update(&native.rig, &channel, &choice).await?;
        let place = if topic { "topic:4200:7" } else { "dm:4200" };
        let targets = &native.rig.config(&channel).await?["telegram_agent_targets"];
        assert_eq!(targets, &json!({place: lane}), "{case}");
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

/// The work is held at one of its own reads while the lease changes hands: the command at the
/// seats' names, since storing its row already waits for `sessions`, and the choice at its
/// seat. A poll's drain reads `sessions` too, so the channel's drains are held out meanwhile.
#[tokio::test]
async fn a_command_or_choice_from_a_lost_lease_does_nothing() -> Result<()> {
    for lost in [false, true] {
        let native = Native::new().await?;
        let current = native.named_seat("alpha-seat").await?;
        let lane = native.named_seat("lane-bravo").await?;
        let targets = json!({"topic:4200:7": current});
        let channel = native.saved_targets("menu-fence", targets.clone()).await?;
        native.lease(1).await?;
        native.start(&channel).await?;
        let menu = native.opened(&channel).await?;

        let command = typed_update(&json!({"id": 4200, "type": "private"}), 902, "/agent");
        let choice = native.press_update(&channel, &menu, "Lane Bravo").await?;
        let steps = [(command, "session_variables"), (choice, "sessions")];
        for (epoch, (update, read)) in (2_i64..).zip(steps) {
            let inbound = native.rig.activation.inbound();
            let drains = inbound.binding_lock(channel.id).await;
            let mut locker = native.rig.pool.get().await?;
            let holder = backend_pid(&locker).await?;
            let tx = locker.transaction().await?;
            tx.batch_execute(&format!("LOCK TABLE {read} IN ACCESS EXCLUSIVE MODE"))
                .await?;
            let handover = async {
                wait_until_blocks(&native.rig, holder).await?;
                if lost {
                    native.lease(epoch).await?;
                }
                tx.commit().await?;
                drop(drains);
                Ok::<_, anyhow::Error>(())
            };
            let held = deliver_telegram_update(&native.rig, &channel, &update);
            let (delivered, handed_over) =
                tokio::time::timeout(WAIT, async { tokio::join!(held, handover) }).await?;
            handed_over?;
            // A refused batch may fail: Telegram then delivers it again.
            if !lost {
                delivered?;
            }
        }
        native.rig.activation.runtime().stop().await;

        let config = native.rig.config(&channel).await?;
        if lost {
            assert_eq!(native.sends().len(), 1, "{:?}", native.sends());
            assert!(native.edits().is_empty(), "{:?}", native.edits());
            assert_eq!(config["telegram_agent_targets"], targets);
        } else {
            assert_eq!(native.sends().len(), 3, "{:?}", native.sends());
            assert_eq!(config["telegram_agent_targets"]["dm:4200"], json!(lane));
        }
        assert!(native.mailbox().await?.is_empty());
    }
    Ok(())
}

/// A page press is held at the seats' names, its last read before the edit, while the stored
/// channel or the lease changes. The active adapter stays the same throughout.
#[tokio::test]
async fn a_menu_is_rewritten_only_on_its_stored_channel_and_lease() -> Result<()> {
    for case in [
        "unchanged",
        "removed",
        "disabled",
        "another id",
        "superseded",
        "revoked",
        "marked",
    ] {
        let native = Native::new().await?;
        let current = native.named_seat("alpha-seat").await?;
        let channel = native.saved_channel("menu-binding", current).await?;
        native.lease(1).await?;
        native.start(&channel).await?;
        let update = native.page_press(&channel, json!(0)).await?;
        let sent = native.sends().len();

        let id = channel.id;
        let change = match case {
            "removed" => format!("DELETE FROM comms_channels WHERE id = '{id}'"),
            "disabled" => format!("UPDATE comms_channels SET enabled = false WHERE id = '{id}'"),
            "another id" => format!(
                "UPDATE comms_channels SET name = 'menu-binding-retired' WHERE id = '{id}'; \
                 INSERT INTO comms_channels (id, channel_type, name, enabled, config_json) \
                 SELECT '{}', channel_type, 'menu-binding', true, config_json \
                 FROM comms_channels WHERE id = '{id}'",
                Uuid::new_v4()
            ),
            _ => String::new(),
        };
        let pool = &native.rig.pool;
        let inbound = native.rig.activation.inbound();
        let drains = inbound.binding_lock(id).await;
        let mut locker = pool.get().await?;
        let holder = backend_pid(&locker).await?;
        let tx = locker.transaction().await?;
        tx.batch_execute("LOCK TABLE session_variables IN ACCESS EXCLUSIVE MODE")
            .await?;
        let changing = async {
            wait_until_blocks(&native.rig, holder).await?;
            tx.batch_execute(&change).await?;
            match case {
                "superseded" => native.lease(2).await?,
                "revoked" => pool.revoke_fence(),
                "marked" => pool.capture_fence().write_fence_for(pool)?.mark_lost(),
                _ => {}
            }
            tx.commit().await?;
            drop(drains);
            Ok::<_, anyhow::Error>(())
        };
        let held = deliver_telegram_update(&native.rig, &channel, &update);
        let (delivered, changed) =
            tokio::time::timeout(WAIT, async { tokio::join!(held, changing) })
                .await
                .with_context(|| case.to_owned())?;
        changed.with_context(|| case.to_owned())?;

        let edits = native.edits();
        if case == "unchanged" {
            delivered?;
            assert_eq!(edits.len(), 1, "{edits:?}");
        } else {
            // The press may fail once its channel or lease is gone.
            assert!(edits.is_empty(), "{case}: {edits:?}");
        }
        assert_eq!(native.sends().len(), sent, "{case}: {:?}", native.sends());
        native.rig.activation.runtime().stop().await;
    }
    Ok(())
}

#[tokio::test]
async fn a_group_gets_neither_menu_nor_labels() -> Result<()> {
    let native = Native::new().await?;
    let current = native.named_seat("alpha-seat").await?;
    let mut channel = telegram_channel("menu-group", native.project);
    channel.config_json.extend([
        ("telegram_agent_targets".into(), json!({"dm:4200": current})),
        ("groups".into(), json!({"-1004200": {}})),
    ]);
    native.rig.seed_channel(&channel).await?;
    native.start(&channel).await?;
    let group = json!({"id": -1_004_200, "type": "supergroup"});
    native
        .typed_in(&channel, &group, 901, "/agent@fixture_bot")
        .await?;
    let sent = native.sends();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(says(&sent[0], NOT_AUTHORIZED), "{}", sent[0]);
    assert!(!says(&sent[0], "Alpha Seat"));
    assert!(keyboard(&sent[0]).is_empty());
    assert!(native.mailbox().await?.is_empty());
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// The sender and the stored menu are checked for a page as for a choice.
#[tokio::test]
async fn a_page_press_without_the_menus_authority_lists_nothing() -> Result<()> {
    let native = Native::new().await?;
    let current = native.named_seat("alpha-seat").await?;
    let named = native.saved_channel("menu-page-named", current).await?;
    native.start(&named).await?;
    let mut wildcard = telegram_channel("menu-page-wildcard", native.project);
    wildcard
        .config_json
        .insert("allow_from".into(), json!(["*"]));
    native.rig.seed_channel(&wildcard).await?;
    native.start(&wildcard).await?;

    for (case, channel, stored) in [
        ("an unnamed sender", &wildcard, json!({})),
        (
            "another chat",
            &named,
            json!({"platform_destination": "4999"}),
        ),
        (
            "another channel",
            &named,
            json!({"agent_channel_id": wildcard.id}),
        ),
    ] {
        let update = native.page_press(channel, json!(0)).await?;
        let menu = update["callback_query"]["message"]["message_id"].to_string();
        let changed = native
            .rig
            .pool
            .get()
            .await?
            .execute(
                "UPDATE comms_messages SET metadata_json = metadata_json || $3 \
                 WHERE channel_id = $1 AND platform_message_id = $2",
                &[&channel.id, &menu, &stored],
            )
            .await?;
        assert_eq!(changed, 1, "{case}: one stored menu");
        let before = native.sends().len();
        let target = native.target(channel).await?;
        deliver_telegram_update(&native.rig, channel, &update).await?;
        assert!(native.edits().is_empty(), "{case}: {:?}", native.edits());
        for answer in native.sends().split_off(before) {
            assert!(!says(&answer, "Alpha Seat"), "{case}: {answer}");
            assert!(keyboard(&answer).is_empty(), "{case}: {answer}");
        }
        assert_eq!(native.target(channel).await?, target, "{case}");
    }
    native.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn an_odd_page_value_is_bounded_or_refused() -> Result<()> {
    let native = Native::new().await?;
    let mut seats = Vec::new();
    for number in 10..26 {
        seats.push(native.named_seat(&format!("seat-{number}")).await?);
    }
    let channel = native.saved_channel("menu-odd-pages", seats[0]).await?;
    native.start(&channel).await?;
    for (page, first) in [
        (json!(-1), "✓ Seat 10"),
        (json!(i64::MIN), "✓ Seat 10"),
        (json!(99), "Seat 24"),
        (json!(u64::MAX), "Seat 24"),
    ] {
        let update = native.page_press(&channel, page.clone()).await?;
        deliver_telegram_update(&native.rig, &channel, &update).await?;
        let edit = native.edits().pop().with_context(|| format!("{page}"))?;
        assert_eq!(texts(&keyboard(&edit))[0][0], first, "{page}");
    }
    let edits = native.edits().len();
    for page in [json!("1"), json!(1.5), json!(null), json!([1])] {
        let update = native.page_press(&channel, page.clone()).await?;
        deliver_telegram_update(&native.rig, &channel, &update).await?;
        assert_eq!(native.edits().len(), edits, "{page}");
        let sent = native.sends();
        let answer = sent.last().context("an answer")?;
        assert!(says(answer, "This agent choice is invalid."), "{answer}");
    }
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// Telegram renders the text as HTML, but a button's label as it is.
#[tokio::test]
async fn markup_in_a_name_is_shown_as_it_is() -> Result<()> {
    let native = Native::new().await?;
    let current = native.named_seat("<b>&*x*").await?;
    let lane = native.named_seat("[z](https://e.test) `c` \\").await?;
    let channel = native.saved_channel("menu-markup", current).await?;
    native.start(&channel).await?;
    let menu = native.opened(&channel).await?;
    let shown = ["✓ <B>&*X*", "[Z](Https://E.Test) `C` \\"];
    assert_eq!(texts(&menu), [shown]);
    let sent = native.sends();
    let text = "Active agent: &lt;B&gt;&amp;*X*\nChoose an agent:";
    assert!(says(&sent[0], text), "{}", sent[0]);

    native.press(&channel, &menu, shown[1]).await?;
    assert_eq!(native.target(&channel).await?, json!(lane));
    let sent = native.sends();
    let answer = sent.last().context("an answer")?;
    let text = "Active agent: [Z](Https://E.Test) `C` \\";
    assert!(says(answer, text), "{answer}");
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// A press by a sender that only `*` admits is stored and refused in words. A press by a sender
/// that a named list leaves out, such as one removed from it, is dropped, as in Python's
/// `admit_inbound_message`.
#[tokio::test]
async fn a_refused_press_is_answered_only_when_the_channel_admits_its_sender() -> Result<()> {
    let native = Native::new().await?;
    let seat = native.named_seat("alpha-seat").await?;
    for (case, listed, expected) in [("wildcard", "*", 1), ("unlisted", "4999", 0)] {
        let mut channel = telegram_channel(&format!("menu-refused-{case}"), native.project);
        channel
            .config_json
            .insert("allow_from".into(), json!([listed]));
        native.rig.seed_channel(&channel).await?;
        native.start(&channel).await?;
        let target = native.target(&channel).await?;
        for (press, payload) in [
            (
                "page",
                json!({"op": "page", "channel_id": channel.id, "page": 0}),
            ),
            (
                "choice",
                json!({"op": "set", "channel_id": channel.id, "session_id": seat, "page": 0}),
            ),
        ] {
            let action = Some("agent_target");
            let update =
                agent_menu_press(&native.rig, &channel, &native.loopback, action, payload).await?;
            let sent_before = native.sends().len();
            let stored_before = native.stored_inbound(&channel).await?;
            deliver_telegram_update(&native.rig, &channel, &update).await?;
            let answers = native.sends().split_off(sent_before);
            assert_eq!(answers.len(), expected, "{case} {press}: {answers:?}");
            for answer in &answers {
                assert_eq!(answer["text"], NOT_AUTHORIZED, "{case} {press}");
                assert!(keyboard(answer).is_empty(), "{case} {press}: {answer}");
            }
            let stored = native.stored_inbound(&channel).await? - stored_before;
            assert_eq!(stored, i64::try_from(expected)?, "{case} {press}: rows");
            assert!(native.edits().is_empty(), "{case} {press}");
            assert_eq!(native.target(&channel).await?, target, "{case} {press}");
        }
    }
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// In a group even a sender the channel names is refused in words. One the group leaves out gets
/// no answer.
#[tokio::test]
async fn a_group_press_is_refused_and_changes_no_target() -> Result<()> {
    let native = Native::new().await?;
    let seat = native.named_seat("alpha-seat").await?;
    let group = json!({"id": -1_004_200, "type": "supergroup"});
    for (case, listed, expected) in [("admitted", "4200", 1), ("left-out", "4999", 0)] {
        let mut channel = telegram_channel(&format!("menu-group-{case}"), native.project);
        channel.config_json.extend([
            ("allow_from".into(), json!(["4200"])),
            (
                "groups".into(),
                json!({"-1004200": {"allow_from": [listed]}}),
            ),
        ]);
        native.rig.seed_channel(&channel).await?;
        native.start(&channel).await?;
        let config = native.rig.config(&channel).await?;
        for payload in [
            json!({"op": "page", "channel_id": channel.id, "page": 0}),
            json!({"op": "set", "channel_id": channel.id, "session_id": seat, "page": 0}),
        ] {
            let (rig, loopback) = (&native.rig, &native.loopback);
            let action = Some("agent_target");
            let update =
                agent_menu_press_in(rig, &channel, loopback, &group, action, payload).await?;
            let sent_before = native.sends().len();
            let stored_before = native.stored_inbound(&channel).await?;
            deliver_telegram_update(rig, &channel, &update).await?;
            let answers = native.sends().split_off(sent_before);
            assert_eq!(answers.len(), expected, "{case}: {answers:?}");
            for answer in &answers {
                assert_eq!(answer["text"], NOT_AUTHORIZED, "{case}");
                assert_eq!(answer["chat_id"], "-1004200", "{case}: {answer}");
                assert!(keyboard(answer).is_empty(), "{case}: {answer}");
            }
            let stored = native.stored_inbound(&channel).await? - stored_before;
            assert_eq!(stored, i64::try_from(expected)?, "{case}: rows");
            assert!(native.edits().is_empty(), "{case}");
            assert_eq!(native.rig.config(&channel).await?, config, "{case}");
        }
    }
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

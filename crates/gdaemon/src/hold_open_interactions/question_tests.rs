//! Hub rows for a terminal session's question: what admits its row, what is sent for it, and what
//! settles it. Python: `ask_terminal_question` in `hook_hold_open.py` and
//! `TelegramQuestionController`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use gobby_comms::adapter::AdapterError;
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::store::StoreError;
use gobby_comms::telegram_questions::{QuestionComms, TelegramQuestionController};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_ingress::adapter_execution::InteractionAuthority;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::time::timeout;
use uuid::Uuid;

use super::binding_tests::{pending_id, stored};
use super::db_tests::{Fixture, SESSION};
use super::tests::{Bindings, Connections, TurnCall};
use super::{IngressAuthority, NativeInteractions, PendingToolFrames};
use crate::front_door::hook_execution::lanes::{HoldAdmission, Interactions};
use crate::front_door::hook_runtime::hold_open::Hook;

const BOUND: Duration = Duration::from_secs(5);
const CHANNEL: Uuid = Uuid::from_u128(0x4444_4444_4444_4444_8444_4444_4444_4444);
const CALL: &str = "call-1";

/// One attached private chat that records what is sent and edited.
#[derive(Default)]
struct Chat {
    sent: Mutex<Vec<Map<String, Value>>>,
    edits: Mutex<Vec<(String, Option<Value>)>>,
    asked: Notify,
    refuse: AtomicBool,
}

fn channel() -> ChannelConfig {
    ChannelConfig {
        id: CHANNEL,
        name: "questions".into(),
        channel_type: "telegram".into(),
        enabled: true,
        config_json: Map::new(),
        webhook_secret: None,
    }
}

fn message(direction: Direction, content_type: &str, metadata: Value) -> CommsMessage {
    CommsMessage {
        id: Uuid::new_v4(),
        channel_id: CHANNEL,
        direction,
        content: String::new(),
        content_type: content_type.into(),
        created_at: Utc::now(),
        identity_id: None,
        platform_message_id: Some("5001".into()),
        platform_thread_id: None,
        session_id: Some(SESSION),
        status: "sent".into(),
        error: None,
        metadata_json: metadata,
    }
}

impl QuestionComms for Chat {
    fn list_channels(&self) -> BoxFut<'_, Result<Vec<ChannelConfig>, StoreError>> {
        Box::pin(async { Ok(vec![channel()]) })
    }

    fn channel_by_name<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async move { Ok(Some(channel()).filter(|channel| channel.name == name)) })
    }

    fn attached_destination(
        &self,
        _: Uuid,
        session: Uuid,
    ) -> BoxFut<'_, Result<Option<String>, StoreError>> {
        Box::pin(async move { Ok((session == SESSION).then(|| "dm:4200".into())) })
    }

    fn attached_session<'a>(
        &'a self,
        _: Uuid,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<Uuid>, StoreError>> {
        Box::pin(async { Ok(Some(SESSION)) })
    }

    fn message_by_platform_id<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn send_message<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: Option<Uuid>,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<CommsMessage, AdapterError>> {
        Box::pin(async move {
            self.sent.lock().unwrap().push(metadata);
            self.asked.notify_one();
            if self.refuse.load(Ordering::SeqCst) {
                return Err(AdapterError::Platform("synthetic refusal".into()));
            }
            Ok(message(Direction::Outbound, "text", json!({})))
        })
    }

    fn send_question_feedback<'a>(
        &'a self,
        _: &'a str,
        _: Uuid,
        _: &'a str,
        _: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        Box::pin(async { Ok(()) })
    }

    fn edit_keyboard_message<'a>(
        &'a self,
        _: &'a str,
        _: Uuid,
        content: &'a str,
        _: &'a str,
        keyboard: Option<Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            self.edits.lock().unwrap().push((content.into(), keyboard));
            Ok(())
        })
    }
}

/// A choice pressed on the last question `chat` was sent.
async fn press(chat: &Chat, controller: &TelegramQuestionController, index: usize) -> Result<bool> {
    let value = {
        let sent = chat.sent.lock().unwrap();
        let keyboard = &sent.last().context("a question")?["inline_keyboard"];
        keyboard[0][index]["value"].clone()
    };
    let press = message(
        Direction::Inbound,
        "callback",
        json!({
            "callback_action": "ask_user_question",
            "callback_status": "ok",
            "callback_value": value,
            "chat_id": "4200",
        }),
    );
    Ok(controller.handle("questions", &press).await?)
}

/// One attached chat for lanes that another module composes.
pub(crate) struct AttachedChat {
    chat: Arc<Chat>,
    pub(crate) controller: Arc<TelegramQuestionController>,
}

impl AttachedChat {
    pub(crate) const SESSION: Uuid = SESSION;

    pub(crate) fn new() -> Self {
        let chat = Arc::new(Chat::default());
        let controller = Arc::new(TelegramQuestionController::new(chat.clone()));
        Self { chat, controller }
    }

    /// Asks a terminal question through `lane` and presses "Right" if the chat is sent it.
    /// Gives the number of questions sent and what the hook gets back.
    pub(crate) async fn ask(
        &self,
        lane: &dyn Interactions,
        pool: &Pool,
    ) -> Result<(usize, Option<Value>)> {
        let input = input();
        let proof = InteractionAuthority::new(IngressAuthority::Native(pool.capture_fence()));
        let admission = HoldAdmission {
            authority: Some(&proof),
            deadline: tokio::time::Instant::now() + BOUND,
            write_timeout: BOUND,
        };
        let asked = lane.terminal_question(SESSION, Hook::Permission, CALL, &input, admission);
        tokio::pin!(asked);
        let answer = tokio::select! {
            answer = &mut asked => answer?,
            () = self.chat.asked.notified() => {
                ensure!(press(&self.chat, &self.controller, 1).await?, "the press is taken");
                timeout(BOUND, asked).await.context("the question still waits")??
            }
        };
        Ok((self.chat.sent.lock().unwrap().len(), answer))
    }
}

/// The store's schema with a lease the pool is bound to, and the controller over [`Chat`].
struct Rig {
    db: Fixture,
    chat: Arc<Chat>,
    controller: Arc<TelegramQuestionController>,
    interactions: NativeInteractions,
    fence: WriteFence,
}

fn input() -> Map<String, Value> {
    let input = json!({"questions": [{
        "question": "Which path?",
        "options": [{"label": "Left"}, {"label": "Right"}],
    }]});
    input.as_object().cloned().unwrap_or_default()
}

impl Rig {
    async fn new() -> Result<Self> {
        let db = Fixture::new().await?;
        let deployment = format!("question-{}", Uuid::new_v4().simple());
        db.admin
            .batch_execute(&format!(
                "CREATE TABLE deployment_runtime \
                   (deployment_token text PRIMARY KEY, fencing_epoch bigint NOT NULL); \
                 GRANT SELECT ON deployment_runtime TO gobby_daemon_runtime; \
                 INSERT INTO deployment_runtime VALUES ('{deployment}', 1)"
            ))
            .await?;
        let fence = WriteFence::new(&deployment, 1);
        db.pool.rebind_fence(fence.clone());
        let chat = Arc::new(Chat::default());
        let controller = Arc::new(TelegramQuestionController::new(chat.clone()));
        let interactions = NativeInteractions::new(
            Arc::clone(&db.store),
            PendingToolFrames::new(Connections::new(false), Some(Bindings::new())),
        )
        .with_questions(controller.clone());
        Ok(Self {
            db,
            chat,
            controller,
            interactions,
            fence,
        })
    }

    /// The proof that a delivery admitted now would carry.
    fn proof(&self) -> InteractionAuthority {
        InteractionAuthority::new(IngressAuthority::Native(self.db.pool.capture_fence()))
    }

    async fn question(
        &self,
        session: Uuid,
        hook: Hook,
        call: &str,
        authority: Option<&InteractionAuthority>,
    ) -> Result<Option<Value>> {
        let asked = self.unbounded(session, hook, call, authority);
        timeout(BOUND + BOUND, asked)
            .await
            .context("the question still waits")?
    }

    /// The same without a time limit of the test's own, for a row that moves the clock.
    async fn unbounded(
        &self,
        session: Uuid,
        hook: Hook,
        call: &str,
        authority: Option<&InteractionAuthority>,
    ) -> Result<Option<Value>> {
        let admission = HoldAdmission {
            authority,
            deadline: tokio::time::Instant::now() + BOUND,
            write_timeout: BOUND,
        };
        self.interactions
            .terminal_question(session, hook, call, &input(), admission)
            .await
    }

    async fn ask(&self, authority: Option<&InteractionAuthority>) -> Result<Option<Value>> {
        self.question(SESSION, Hook::Permission, CALL, authority)
            .await
    }

    fn sent(&self) -> usize {
        self.chat.sent.lock().unwrap().len()
    }

    /// How many rows were ever stored.
    async fn rows(&self) -> Result<i64> {
        let count = "SELECT count(*) FROM pending_interactions";
        Ok(self.db.admin.query_one(count, &[]).await?.try_get(0)?)
    }

    /// The operator pressing the button of option `index`.
    async fn press(&self, index: usize) -> Result<bool> {
        press(&self.chat, &self.controller, index).await
    }
}

/// Runs `then` while `ask` waits for the sent question's answer, and gives what `ask` returned.
async fn while_asked<T>(
    rig: &Rig,
    ask: impl Future<Output = Result<Option<Value>>>,
    then: impl Future<Output = Result<T>>,
) -> Result<(Result<Option<Value>>, T)> {
    tokio::pin!(ask);
    tokio::select! {
        answer = &mut ask => bail!("the question was not asked: {answer:?}"),
        () = rig.chat.asked.notified() => {}
    }
    tokio::pin!(then);
    let then = tokio::select! {
        biased;
        then = &mut then => then?,
        answer = &mut ask => bail!("the question ended early: {answer:?}"),
    };
    Ok((ask.await, then))
}

/// N4 ends here: with the proof of its delivery the question is stored, sent once and answered.
#[tokio::test]
async fn serial_db_an_admitted_question_is_asked_once_and_answered() -> Result<()> {
    let rig = Rig::new().await?;
    let proof = rig.proof();
    let (answer, id) = while_asked(&rig, rig.ask(Some(&proof)), async {
        let id = pending_id(&rig.db).await?;
        assert_eq!(
            stored(&rig.db, id).await?,
            (
                "ask_user".into(),
                "claude".into(),
                Some("AskUserQuestion".into()),
                Value::Object(input()),
                110
            )
        );
        assert!(rig.press(1).await?);
        Ok(id)
    })
    .await?;
    let answers = json!({"Which path?": "Right"});
    let mut updated = input();
    updated.insert("answers".into(), answers.clone());
    let decision = json!({"behavior": "allow", "updatedInput": updated});
    assert_eq!(
        answer?,
        Some(json!({"hookSpecificOutput": {
            "hookEventName": "PermissionRequest", "decision": decision,
        }}))
    );
    let response = json!({"source": "telegram", "answers": answers});
    assert_eq!(
        rig.db.row(id).await?,
        (
            "resolved".into(),
            Some("answer".into()),
            Some(response),
            true
        )
    );
    assert_eq!(rig.sent(), 1);
    Ok(())
}

/// Gate 2: a delivery without a proof asks nobody, and the terminal keeps its own prompt.
#[tokio::test]
async fn serial_db_a_question_without_a_proof_is_not_asked() -> Result<()> {
    let rig = Rig::new().await?;
    assert_eq!(rig.ask(None).await?, None);
    let foreign = InteractionAuthority::new("not a proof");
    assert_eq!(rig.ask(Some(&foreign)).await?, None);
    assert_eq!((rig.rows().await?, rig.sent()), (0, 0));
    Ok(())
}

/// How the lease a question was admitted under ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Loss {
    /// The pool is bound to the next lifetime.
    Replaced,
    /// The pool is bound to none.
    Revoked,
    /// Only the fence is marked: the epoch is still its own and the pool still bound to it.
    Marked,
}

const LOSSES: [Loss; 3] = [Loss::Replaced, Loss::Revoked, Loss::Marked];

fn end_lease(pool: &Pool, fence: &WriteFence, loss: Loss) {
    match loss {
        Loss::Replaced => pool.rebind_fence(fence.clone()),
        Loss::Revoked => pool.revoke_fence(),
        Loss::Marked => fence.mark_lost(),
    }
}

#[tokio::test]
async fn serial_db_a_lease_lost_before_the_question_asks_nobody() -> Result<()> {
    for loss in LOSSES {
        let rig = Rig::new().await?;
        let proof = rig.proof();
        end_lease(&rig.db.pool, &rig.fence, loss);
        let answer = rig.ask(Some(&proof)).await;
        assert!(!matches!(answer, Ok(Some(_))), "{loss:?}: {answer:?}");
        assert_eq!((rig.rows().await?, rig.sent()), (0, 0), "{loss:?}");
    }
    Ok(())
}

/// The turn wait is entered after the row's commit, so the lease ends between the row and its
/// message. Without a valid lease nothing may be written, so the next lease's startup closes the
/// row.
#[tokio::test]
async fn serial_db_a_lease_lost_after_the_row_expires_it_unsent() -> Result<()> {
    for loss in LOSSES {
        let rig = Rig::new().await?;
        let proof = rig.proof();
        let (pool, fence) = (Arc::clone(&rig.db.pool), rig.fence.clone());
        rig.db.turns.observe(move |call| {
            if matches!(call, TurnCall::Enter { .. }) {
                end_lease(&pool, &fence, loss);
            }
        });
        let answer = rig.ask(Some(&proof)).await;
        assert!(!matches!(answer, Ok(Some(_))), "{loss:?}: {answer:?}");
        assert_eq!(rig.sent(), 0, "{loss:?}");
        assert_eq!(rig.rows().await?, 1, "{loss:?}: the row was stored first");
        if loss != Loss::Replaced {
            let next = WriteFence::new(rig.fence.token(), 1);
            rig.db.pool.rebind_fence(next);
            rig.db.store.expire_all_pending().await?;
        }
        let open = rig.db.store.count_pending(SESSION).await?;
        assert_eq!(open, 0, "{loss:?}: the row is expired");
    }
    Ok(())
}

/// A press admitted under an earlier lease writes nothing, through the controller or straight at
/// the store; the same press under the current lease answers.
#[tokio::test]
async fn serial_db_a_press_from_a_lost_lease_answers_nothing() -> Result<()> {
    let rig = Rig::new().await?;
    let proof = rig.proof();
    let (answer, id) = while_asked(&rig, rig.ask(Some(&proof)), async {
        let id = pending_id(&rig.db).await?;
        let lost = rig.db.pool.capture_fence();
        rig.db
            .admin
            .batch_execute("UPDATE deployment_runtime SET fencing_epoch = 2")
            .await?;
        rig.db
            .pool
            .rebind_fence(WriteFence::new(rig.fence.token(), 2));

        let resolve = rig.db.store.resolve(id, "answer", None);
        assert!(lost.clone().scope(resolve).await.is_err());
        assert_eq!(rig.db.row(id).await?.0, "pending");
        assert!(lost.scope(rig.press(1)).await.is_err());
        assert_eq!(rig.db.row(id).await?.0, "pending");

        assert!(rig.press(1).await?);
        Ok(id)
    })
    .await?;
    assert!(answer?.is_some());
    let (status, decision, response, _) = rig.db.row(id).await?;
    assert_eq!(
        (status.as_str(), decision.as_deref()),
        ("resolved", Some("answer"))
    );
    let answers = json!({"Which path?": "Right"});
    assert_eq!(
        response,
        Some(json!({"source": "telegram", "answers": answers}))
    );
    Ok(())
}

/// The clock stands still only while it is moved, so no timer of the real hub fires with it.
async fn advance(seconds: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(seconds)).await;
    tokio::time::resume();
}

/// Nobody answers: the window closes after 110 seconds and the terminal keeps its prompt.
#[tokio::test]
async fn serial_db_an_unanswered_question_closes_after_110_seconds() -> Result<()> {
    let rig = Rig::new().await?;
    let proof = rig.proof();
    let asked = rig.unbounded(SESSION, Hook::Permission, CALL, Some(&proof));
    let (answer, id) = while_asked(&rig, asked, async {
        let id = pending_id(&rig.db).await?;
        advance(100).await;
        assert_eq!(rig.db.row(id).await?.0, "pending");
        advance(11).await;
        Ok(id)
    })
    .await?;
    assert_eq!(answer?, None);
    assert_eq!(
        rig.db.row(id).await?,
        ("expired".into(), Some("timeout".into()), None, true)
    );
    let edits = rig.chat.edits.lock().unwrap().clone();
    let (text, keyboard) = edits.last().context("the question is retired")?;
    assert!(text.contains("Telegram answer window closed"), "{text}");
    assert_eq!(*keyboard, None);
    assert_eq!(rig.db.store.waiter_count(), 0);
    Ok(())
}

/// The tool ran, so the question was answered in the terminal. That needs no proof: it can only
/// end a wait.
#[tokio::test]
async fn serial_db_the_finished_tool_settles_only_its_own_question() -> Result<()> {
    let rig = Rig::new().await?;
    let proof = rig.proof();
    let other = Uuid::new_v4();
    let (answer, id) = while_asked(&rig, rig.ask(Some(&proof)), async {
        let id = pending_id(&rig.db).await?;
        for (session, call) in [(SESSION, "call-2"), (other, CALL)] {
            let settled = rig.question(session, Hook::AfterTool, call, None).await?;
            assert_eq!(settled, None);
            assert_eq!(rig.db.row(id).await?.0, "pending", "{session} {call}");
        }
        let settled = rig.question(SESSION, Hook::AfterTool, CALL, None).await?;
        assert_eq!(settled, None);
        Ok(id)
    })
    .await?;
    assert_eq!(answer?, None);
    let response = Some(json!({"source": "terminal"}));
    assert_eq!(
        rig.db.row(id).await?,
        ("resolved".into(), Some("answer".into()), response, true)
    );
    let edits = rig.chat.edits.lock().unwrap().clone();
    let (text, keyboard) = edits.last().context("the question is retired")?;
    assert!(text.contains("resolved in the terminal"), "{text}");
    assert_eq!(*keyboard, None);
    Ok(())
}

/// A failure leaves the terminal's own prompt, and its text names no cause.
#[tokio::test]
async fn serial_db_a_failed_question_never_approves() -> Result<()> {
    let rig = Rig::new().await?;
    let proof = rig.proof();
    rig.chat.refuse.store(true, Ordering::SeqCst);
    let answer = rig.ask(Some(&proof)).await;
    assert!(!matches!(answer, Ok(Some(_))), "{answer:?}");
    assert_eq!((rig.rows().await?, rig.sent()), (1, 1));
    assert_eq!(rig.db.store.count_pending(SESSION).await?, 0);
    assert_eq!(rig.db.store.waiter_count(), 0, "nobody waits any more");

    rig.db
        .admin
        .batch_execute("DROP TABLE pending_interactions CASCADE")
        .await?;
    let answer = rig.ask(Some(&proof)).await;
    ensure!(!matches!(answer, Ok(Some(_))), "{answer:?}");
    if let Err(error) = answer {
        let text = format!("{error:#}");
        assert!(!text.contains("relation"), "{text}");
    }
    assert_eq!(rig.sent(), 1);
    Ok(())
}

//! A web chat's compaction through the in-process route (#27267). Python's chat evaluates the
//! rules at once and runs nothing else (servers/websocket/chat/_lifecycle.py). The hold for a
//! transcript boundary and the seat's effects belong to a terminal's hook.

use std::path::PathBuf;

use gobby_ingress::adapter_execution::{AdapterExecution, LifecycleIdentity};
use gobby_workflows::event::{HookEventType, HookResponse};

use super::*;
use crate::hook_execution::decided;

const CONTEXT: &str = "Synthetic context for the compaction.";
/// The CLI names its trigger; a chat host may not.
const TRIGGERS: [Option<&str>; 3] = [Some("auto"), None, Some("manual")];

/// Answers every pass with [`CONTEXT`] and keeps the events in order.
#[derive(Default)]
struct Heard(Mutex<Vec<HookEventType>>);

impl Heard {
    fn events(&self) -> Vec<HookEventType> {
        self.0.lock().map(|seen| seen.clone()).unwrap_or_default()
    }
}

impl RuleDriver for Heard {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        if let Ok(mut seen) = self.0.lock() {
            seen.push(input.event.event_type);
        }
        Box::pin(async {
            Ok(decided(HookResponse {
                context: Some(CONTEXT.to_owned()),
                ..HookResponse::default()
            }))
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

/// One Claude conversation that both a chat and a terminal can send events for.
struct Conversation {
    hub: Hub,
    door: HookExecution,
    heard: Arc<Heard>,
    transcript: PathBuf,
}

impl Conversation {
    fn new(lanes: Option<Arc<dyn LaneOverrides>>) -> Result<Self> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
        connect_readwrite_without_grant(hub.database.url())?.execute(
            "UPDATE sessions SET status = 'interrupted' WHERE id = $1::text::uuid",
            &[&SESSION],
        )?;
        let folder = hub.home.join(".claude/projects/synthetic-project");
        std::fs::create_dir_all(&folder)?;
        let transcript = folder.join(format!("{EXTERNAL}.jsonl"));
        std::fs::write(&transcript, "")?;
        hub.transcript(SESSION, &transcript)?;
        let heard = Arc::new(Heard::default());
        let parts = Parts {
            lanes,
            ..Parts::with(&heard)
        };
        let door = binding(&hub, parts);
        Ok(Self {
            hub,
            door,
            heard,
            transcript,
        })
    }

    /// The transcript records the compaction, which settles whatever is held.
    fn write_boundary(&self) -> Result<()> {
        Ok(std::fs::write(
            &self.transcript,
            "{\"subtype\":\"compact_boundary\",\"uuid\":\"synthetic-boundary\",\"timestamp\":\"2026-12-26T00:00:00Z\"}\n",
        )?)
    }

    fn input(&self, extra: Value) -> Value {
        let mut input = hub_tool_call(&self.hub.project_dir);
        input["transcript_path"] = json!(self.transcript);
        if let (Some(input), Value::Object(extra)) = (input.as_object_mut(), extra) {
            input.extend(extra);
        }
        input
    }

    /// Runs one chat event in process and returns the answer.
    fn chat(&self, event: HookEventType, extra: Value) -> Result<Map<String, Value>> {
        let delivery =
            Delivery::claude(event.as_str(), EpochScope::Local, self.input(extra)).header(SESSION);
        let trusted = LifecycleIdentity {
            session: uuid(SESSION)?,
            chat_mode: None,
        };
        run(async {
            self.door
                .execute_lifecycle(delivery.admitted(), trusted)
                .await
                .map(|run| run.outcome.response)
                .map_err(|error| anyhow!("the chat's {event:?} was refused: {error:?}"))
        })
    }

    /// Delivers one hook of the terminal's CLI.
    fn terminal(&self, hook: &'static str, extra: Value) -> Result<()> {
        let delivery = Delivery::claude(hook, EpochScope::Local, self.input(extra)).header(SESSION);
        run_door(&self.door, &delivery)?
            .map(drop)
            .map_err(|error| anyhow!("the terminal's {hook} was refused: {error:?}"))
    }
}

fn trigger(name: Option<&str>) -> Value {
    name.map_or_else(|| json!({}), |name| json!({"trigger": name}))
}

/// The rules answer a chat's compaction in the same call, once, whatever its trigger, and the
/// chat's next event replays nothing. RED: an automatic one and one without a trigger are held.
#[test]
fn a_chats_compaction_is_answered_at_once_and_only_once() -> Result<()> {
    let mut seen = Vec::new();
    for name in TRIGGERS {
        let conversation = Conversation::new(None)?;
        let answer = conversation.chat(HookEventType::PreCompact, trigger(name))?;
        let context = answer.get("context").and_then(Value::as_str);
        let answered = context.is_some_and(|context| context.contains(CONTEXT));
        conversation.write_boundary()?;
        conversation.chat(HookEventType::BeforeTool, json!({}))?;
        seen.push((name, answered, conversation.heard.events()));
    }
    let events = vec![HookEventType::PreCompact, HookEventType::BeforeTool];
    assert_eq!(seen, TRIGGERS.map(|name| (name, true, events.clone())));
    Ok(())
}

/// The other two kinds a terminal's door holds also run at once for a chat. RED: both are held.
#[test]
fn a_chats_start_and_end_of_a_compaction_run_at_once() -> Result<()> {
    let kinds = [
        (HookEventType::SessionStart, json!({"source": "compact"})),
        (HookEventType::PostCompact, json!({"trigger": "auto"})),
    ];
    let mut seen = Vec::new();
    for (event, extra) in kinds {
        let conversation = Conversation::new(None)?;
        conversation.chat(event, extra)?;
        let at_once = conversation.heard.events();
        conversation.write_boundary()?;
        conversation.chat(HookEventType::BeforeTool, json!({}))?;
        seen.push((at_once, conversation.heard.events()));
    }
    let expected = [HookEventType::SessionStart, HookEventType::PostCompact]
        .map(|event| (vec![event], vec![event, HookEventType::BeforeTool]));
    assert_eq!(seen, expected);
    Ok(())
}

/// What a terminal left held under the same conversation stays for the terminal: a chat's events
/// neither settle nor replay it. RED: the chat's tool call replays the terminal's compaction.
#[test]
fn a_chat_leaves_a_terminals_held_compaction_alone() -> Result<()> {
    let conversation = Conversation::new(None)?;
    conversation.terminal("pre-compact", json!({"trigger": "auto"}))?;
    assert!(
        conversation.heard.events().is_empty(),
        "control: a terminal's automatic compaction is held"
    );
    conversation.write_boundary()?;

    conversation.chat(HookEventType::BeforeTool, json!({}))?;
    conversation.chat(HookEventType::PreCompact, trigger(Some("auto")))?;
    let chat = [HookEventType::BeforeTool, HookEventType::PreCompact];
    assert_eq!(conversation.heard.events(), chat);

    conversation.terminal("pre-tool-use", json!({}))?;
    let settled = [HookEventType::PreCompact, HookEventType::BeforeTool];
    assert_eq!(conversation.heard.events(), [chat, settled].concat());
    Ok(())
}

/// A chat has no seat to hand off: its compaction publishes no attention, records no submit,
/// leaves the status and asks for no summary. The terminal's own rows above pin all four for a
/// manual compaction. RED: a manual one has all four.
#[test]
fn a_chats_compaction_has_no_terminal_effect() -> Result<()> {
    let mut seen = Vec::new();
    for name in TRIGGERS {
        let calls = Arc::new(Calls::default());
        let seat = Conversation::new(Some(Arc::new(Doubles(Arc::clone(&calls)))))?;
        seat.chat(HookEventType::PreCompact, trigger(name))?;
        let status: String = connect_readwrite_without_grant(seat.hub.database.url())?
            .query_one(
                "SELECT status FROM sessions WHERE id = $1::text::uuid",
                &[&SESSION],
            )?
            .get(0);

        let counting = Counting::default();
        let counted = Conversation::new(Some(Arc::new(counting.clone())))?;
        // This double reads no transcript, so the event names none.
        let mut unread = trigger(name);
        unread["transcript_path"] = Value::Null;
        counted.chat(HookEventType::PreCompact, unread)?;
        seen.push((
            name,
            status,
            calls.submits.load(Ordering::Relaxed),
            counting.0.attention.load(Ordering::Relaxed),
            counting.0.summaries.load(Ordering::Relaxed),
        ));
    }
    let expected = TRIGGERS.map(|name| (name, "interrupted".to_owned(), 0, 0, 0));
    assert_eq!(seen, expected);
    Ok(())
}

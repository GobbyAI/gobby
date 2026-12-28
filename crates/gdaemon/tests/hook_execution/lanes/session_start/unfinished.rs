//! Rows for a start that ran out of time (#27483). The session's next hook of any kind runs that
//! start once, ahead of its own rule pass; Python never runs it. Every delivery gets a door of its
//! own, so nothing a door keeps in memory can carry the unfinished start to the next hook, as
//! after a daemon restart. The receipts are the hub's own.

use super::super::tool::denied;
use super::admission::{Cli, start, start_hub};
use super::*;
use crate::hook_execution::Logs;

/// The live ids of the calls after the first.
const SECOND: &str = "33333333-4444-4555-8666-777777777702";
const THIRD: &str = "33333333-4444-4555-8666-777777777703";
/// The fixed reason of the one error for a start that gets no further try.
const GIVEN_UP: &str = "session start did not finish on its repeat";

/// A door over the bound pass `passes` and the hub's own receipt store.
fn opened(door: &Door, passes: &Arc<Passes>) -> HookExecution {
    let parts = Parts {
        receipts: Some(Arc::new(HubReceiptPreparation::new(
            Arc::clone(&door.hub.pool),
            Arc::new(chrono::Utc::now),
        ))),
        lanes: Some(Arc::new(door.hooks.clone())),
        ..Parts::with(passes)
    };
    binding(&door.hub, parts)
}

/// `FRESH`'s live tool call under the live id `live`.
fn call(hub: &Hub, live: &str) -> Delivery {
    let mut delivery = fresh_tool(hub, Instant::now() + HOOK).live(live);
    delivery.input["source_event_id"] = json!(format!("live-{live}"));
    delivery
}

/// Whether the door answered and let the hook through. A refused tool call carries its refusal in
/// `permissionDecision`, which [`answered`] does not read.
fn let_through(outcome: &Outcome) -> bool {
    answered(outcome)
        && outcome
            .as_ref()
            .is_ok_and(|answer| !denied(&answer.response))
}

/// Delivers `delivery` while the start's pass answers, and returns the passes that ran.
fn passes_of(door: &Door, delivery: &Delivery) -> Result<Vec<HookEventType>> {
    let passes = Passes::new(marking, OnStart::Answers);
    let outcome = run(&opened(door, &passes), delivery)?;
    assert!(let_through(&outcome), "{outcome:?}");
    Ok(passes.events())
}

/// Delivers `delivery` while a start's pass runs until the delivery's budget ends, and returns the
/// passes that ran and the door's answer. The budget ends ahead of the delivery's deadline, and
/// the next hook may take the start only after that deadline, so this returns past it.
fn expiring(door: &Door, delivery: Delivery) -> Result<(Vec<HookEventType>, Outcome)> {
    let passes = Passes::new(marking, OnStart::Expires);
    let end = Instant::now() + EXTENSION;
    let outcome = run(&opened(door, &passes), &delivery.deadline(end))?;
    std::thread::sleep(end.saturating_duration_since(Instant::now()));
    Ok((passes.events(), outcome))
}

/// The session's first hook, whose start runs out of time.
fn left_unfinished(door: &Door, delivery: Delivery) -> Result<()> {
    let (events, outcome) = expiring(door, delivery)?;
    assert_eq!(
        events,
        [HookEventType::SessionStart],
        "guard: the start ran and ended the delivery: {outcome:?}"
    );
    assert_eq!(stored_starts(&door.hub)?, 0, "guard: no start is stored");
    Ok(())
}

/// How many stored receipts carry what the start's pass staged.
fn stored_starts(hub: &Hub) -> Result<i64> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT COUNT(*) FROM hook_receipt_effects
         WHERE staged_payload -> 'session_variables' ? 'startup_marker'",
        &[],
    )?;
    Ok(row.get(0))
}

/// RED: a start gets one repeat. When that runs out of time too, one error names the session, and
/// later hooks run their own pass alone.
#[test]
fn a_start_out_of_time_twice_is_given_up() -> Result<()> {
    let door = fresh_door()?;
    left_unfinished(&door, call(&door.hub, LIVE))?;
    let session = registered(&door.hub)?;

    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let (repeat, outcome) =
        tracing::subscriber::with_default(subscriber, || expiring(&door, call(&door.hub, SECOND)))?;
    assert_eq!(
        repeat,
        [HookEventType::SessionStart],
        "the repeat runs the start and no tool pass: {outcome:?}"
    );
    let lines = logs.lines();
    let given_up = lines
        .iter()
        .filter(|line| line.contains("ERROR") && line.contains(GIVEN_UP) && line.contains(&session))
        .count();
    assert_eq!(given_up, 1, "{lines:?}");

    assert_eq!(
        passes_of(&door, &call(&door.hub, THIRD))?,
        [HookEventType::BeforeTool],
        "a start gets no third try"
    );
    assert_eq!(stored_starts(&door.hub)?, 0);
    Ok(())
}

/// RED: the next tool call runs the unfinished start. The call after it runs none, although
/// nobody confirmed the receipt yet.
#[test]
fn the_next_tool_call_runs_an_unfinished_start_once() -> Result<()> {
    let door = fresh_door()?;
    left_unfinished(&door, call(&door.hub, LIVE))?;

    assert_eq!(
        passes_of(&door, &call(&door.hub, SECOND))?,
        [HookEventType::SessionStart, HookEventType::BeforeTool],
        "the start runs ahead of the call's own pass"
    );
    assert_eq!(
        passes_of(&door, &call(&door.hub, THIRD))?,
        [HookEventType::BeforeTool],
        "a finished start does not run again"
    );
    assert_eq!(
        stored_starts(&door.hub)?,
        1,
        "one receipt carries the start"
    );
    Ok(())
}

/// RED: a hook that decides on no tool runs the unfinished start too.
#[test]
fn any_next_hook_runs_an_unfinished_start() -> Result<()> {
    for (kind, name, event) in [
        (
            "user-prompt-submit",
            "UserPromptSubmit",
            HookEventType::BeforeAgent,
        ),
        ("post-tool-use", "PostToolUse", HookEventType::AfterTool),
    ] {
        let door = fresh_door()?;
        left_unfinished(&door, call(&door.hub, LIVE))?;
        let input = json!({
            "session_id": FRESH,
            "cwd": door.hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": name,
            "prompt": "hello",
            "tool_name": "Read",
            "tool_input": {"file_path": "README.md"},
            "tool_response": "synthetic",
        });
        let next = Delivery::claude(kind, EpochScope::Local, input)
            .envelope(ENVELOPE)
            .deadline(Instant::now() + HOOK);
        assert_eq!(
            passes_of(&door, &next)?,
            [HookEventType::SessionStart, event],
            "{kind}"
        );
    }
    Ok(())
}

/// RED: while the first hook may still run its start, a second call runs its own pass alone. The
/// first call after that hook's deadline runs the start.
#[test]
fn a_call_inside_the_first_deadline_leaves_the_start_alone() -> Result<()> {
    let door = fresh_door()?;
    let end = Instant::now() + EXTENSION * 2;
    let starting = Passes::new(marking, OnStart::Expires);
    let own = Passes::new(marking, OnStart::Answers);
    let (early, late) = (opened(&door, &starting), opened(&door, &own));
    let first = call(&door.hub, LIVE).deadline(end);
    let second = call(&door.hub, SECOND);
    let (given_up, (outcome, at)) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::join!(early.execute(first.admitted()), async {
                while starting.events().is_empty() && Instant::now() < end {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                (late.execute(second.admitted()).await, Instant::now())
            })
        });
    assert_eq!(
        starting.events(),
        [HookEventType::SessionStart],
        "guard: the first hook's start ran: {given_up:?}"
    );
    assert!(let_through(&outcome), "{outcome:?}");
    assert!(
        at < end,
        "guard: the second call ended inside the first deadline"
    );
    assert_eq!(own.events(), [HookEventType::BeforeTool]);
    assert_eq!(stored_starts(&door.hub)?, 0);

    std::thread::sleep(end.saturating_duration_since(Instant::now()));
    assert_eq!(
        passes_of(&door, &call(&door.hub, THIRD))?,
        [HookEventType::SessionStart, HookEventType::BeforeTool],
        "the first call after the deadline runs the start"
    );
    assert_eq!(stored_starts(&door.hub)?, 1);
    Ok(())
}

/// RED: the provider's own `SessionStart` that ran out of time is made up the same way. It resumes
/// a thread the hub does not know, because a fresh `startup` runs no pass and leaves the start to
/// the first hook that needs it.
#[test]
fn a_session_start_out_of_time_runs_with_the_next_tool_call() -> Result<()> {
    let door = Door {
        hub: start_hub()?,
        hooks: Hooks::default(),
    };
    let own = start(
        &door.hub,
        Cli::own()?,
        "resume",
        json!({"session_id": FRESH}),
    );
    left_unfinished(&door, own)?;
    registered(&door.hub).context("guard: the start stored its session")?;

    assert_eq!(
        passes_of(&door, &call(&door.hub, SECOND))?,
        [HookEventType::SessionStart, HookEventType::BeforeTool]
    );
    assert_eq!(
        passes_of(&door, &call(&door.hub, THIRD))?,
        [HookEventType::BeforeTool]
    );
    Ok(())
}

/// RED: two tool calls at once run the unfinished start once between them.
#[test]
fn two_calls_at_once_run_an_unfinished_start_once() -> Result<()> {
    let door = fresh_door()?;
    left_unfinished(&door, call(&door.hub, LIVE))?;

    let passes = Passes::new(marking, OnStart::Answers);
    let execution = opened(&door, &passes);
    let (second, third) = (call(&door.hub, SECOND), call(&door.hub, THIRD));
    let (one, other) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::join!(
                execution.execute(second.admitted()),
                execution.execute(third.admitted()),
            )
        });
    assert!(
        let_through(&one) && let_through(&other),
        "{one:?} {other:?}"
    );
    let events = passes.events();
    let count = |kind| events.iter().filter(|event| **event == kind).count();
    assert_eq!(count(HookEventType::BeforeTool), 2, "{events:?}");
    assert_eq!(count(HookEventType::SessionStart), 1, "{events:?}");
    assert_eq!(stored_starts(&door.hub)?, 1);
    Ok(())
}

/// Control, green on the unchanged code: a start that finished runs once.
#[test]
fn a_finished_start_does_not_run_again() -> Result<()> {
    let door = fresh_door()?;
    assert_eq!(
        passes_of(&door, &call(&door.hub, LIVE))?,
        [HookEventType::SessionStart, HookEventType::BeforeTool]
    );
    assert_eq!(
        passes_of(&door, &call(&door.hub, SECOND))?,
        [HookEventType::BeforeTool]
    );
    assert_eq!(stored_starts(&door.hub)?, 1);
    Ok(())
}

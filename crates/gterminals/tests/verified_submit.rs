use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_terminals::leases::Registry;
use gobby_terminals::repository::{State, Terminal};
use gobby_terminals::write::verified_submit::{
    ComposerProbe, ComposerState, VerifiedSubmitOutcome, VerifiedSubmitRequest,
};
use gobby_terminals::write::{
    BoxFuture, Coordinator, Delivery, Kind, Runtime, Runtimes, Step, WriteFailure,
};
use serde_json::json;
use uuid::Uuid;

use super::common::{Hub, terminal};

#[derive(Debug)]
enum Event {
    Probe,
    Write(Step, Instant),
}

struct Script {
    terminal_id: Uuid,
    initial_frame: ComposerState,
    final_frame: ComposerState,
    events: Mutex<Vec<Event>>,
}

impl Runtime for Script {
    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            assert_eq!(terminal.id, self.terminal_id);
            self.events
                .lock()
                .unwrap()
                .push(Event::Write(step.clone(), Instant::now()));
            Ok(Delivery::Delivered)
        })
    }
}

impl ComposerProbe for Script {
    fn read<'a>(&'a self, terminal: &'a Terminal) -> BoxFuture<'a, ComposerState> {
        Box::pin(async move {
            assert_eq!(terminal.id, self.terminal_id);
            let mut events = self.events.lock().unwrap();
            let entered = events
                .iter()
                .any(|event| matches!(event, Event::Write(step, _) if step.kind == Kind::Key));
            // The first frame after Enter can still be the pre-write empty frame.
            let frame = if !entered {
                &self.initial_frame
            } else if matches!(events.last(), Some(Event::Probe)) {
                &self.final_frame
            } else {
                &ComposerState::Empty
            };
            events.push(Event::Probe);
            match frame {
                ComposerState::Empty => ComposerState::Empty,
                ComposerState::Draft(text) => ComposerState::Draft(text.clone()),
                ComposerState::Unreadable => ComposerState::Unreadable,
            }
        })
    }
}

async fn run_submit(
    initial_frame: ComposerState,
    final_frame: ComposerState,
) -> anyhow::Result<(VerifiedSubmitOutcome, Arc<Script>)> {
    let hub = Hub::new().await?;
    let mut row = terminal();
    row.state = State::Live;
    let epoch = "verified-submit-fixture";
    row.host_epoch = Some(epoch.into());
    row.locator = Some(json!({"host_terminal_id": row.id.to_string()}));
    row.locator_key = Some(format!("native:{epoch}:{}", row.id));
    row.unresolved_writes = json!({});
    row.automatic_write_quarantined_at = None;
    row.automatic_write_quarantine_action_key = None;
    hub.insert(&row).await?;
    let (leases, _events) = Registry::new(16);
    let script = Arc::new(Script {
        terminal_id: row.id,
        initial_frame,
        final_frame,
        events: Mutex::new(Vec::new()),
    });
    let coordinator = Coordinator::new(
        hub.coordinator_pool()?,
        Arc::new(leases),
        Runtimes {
            native: Some(script.clone()),
        },
    );
    let result = coordinator
        .submit_verified(
            VerifiedSubmitRequest {
                terminal_id: row.id,
                action_key: "workspace-pane-send:test:attempt".into(),
                idempotency_key: "attempt".into(),
                text: "fixture prompt".into(),
            },
            &*script,
        )
        .await?;
    Ok((result, script))
}

async fn submit(final_frame: ComposerState, expected: VerifiedSubmitOutcome) -> anyhow::Result<()> {
    let (result, script) = run_submit(ComposerState::Empty, final_frame).await?;
    assert_eq!(result, expected);

    let events = script.events.lock().unwrap();
    let [
        Event::Probe,
        Event::Write(text, typed_at),
        Event::Write(enter, entered_at),
        rest @ ..,
    ] = events.as_slice()
    else {
        panic!("expected composer read, text write and separate Enter: {events:?}");
    };
    assert_eq!(text.kind, Kind::Text);
    assert_eq!(text.payload, "fixture prompt\n");
    assert!(!text.submit);
    assert_eq!(enter.kind, Kind::Key);
    assert_eq!(enter.payload, "enter");
    assert!(!enter.submit);
    assert!(entered_at.duration_since(*typed_at) >= Duration::from_millis(1_500));
    assert!(!rest.is_empty());
    assert!(rest.iter().all(|event| matches!(event, Event::Probe)));
    Ok(())
}

#[tokio::test]
async fn empty_composer_after_separate_enter_verifies_submission() -> anyhow::Result<()> {
    submit(ComposerState::Empty, VerifiedSubmitOutcome::Verified).await
}

#[tokio::test]
async fn changed_composer_after_enter_stays_unverified() -> anyhow::Result<()> {
    submit(
        ComposerState::Draft("different draft".into()),
        VerifiedSubmitOutcome::Unverified,
    )
    .await
}

#[tokio::test]
async fn unreadable_composer_after_enter_stays_unverified() -> anyhow::Result<()> {
    submit(ComposerState::Unreadable, VerifiedSubmitOutcome::Unverified).await
}

async fn assert_refused(
    initial_frame: ComposerState,
    expected: VerifiedSubmitOutcome,
) -> anyhow::Result<()> {
    let (result, script) = run_submit(initial_frame, ComposerState::Empty).await?;
    assert_eq!(result, expected);
    let events = script.events.lock().unwrap();
    assert!(matches!(events.as_slice(), [Event::Probe]), "{events:?}");
    Ok(())
}

#[tokio::test]
async fn occupied_composer_refuses_fresh_submit_without_writing() -> anyhow::Result<()> {
    assert_refused(
        ComposerState::Draft("operator draft".into()),
        VerifiedSubmitOutcome::ComposerOccupied,
    )
    .await
}

#[tokio::test]
async fn unreadable_composer_refuses_fresh_submit_without_writing() -> anyhow::Result<()> {
    assert_refused(
        ComposerState::Unreadable,
        VerifiedSubmitOutcome::ComposerUnknown,
    )
    .await
}

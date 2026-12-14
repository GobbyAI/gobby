use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use uuid::Uuid;

use crate::leases::Registry;
use crate::repository::Terminal;
use crate::workspace::pane_io::{
    PaneCapture, PaneCaptureError, PaneIoError, PaneSnapshot, WorkspacePaneIo,
};
use crate::write::verified_submit::{ComposerProbe, ComposerState, VerifiedSubmitOutcome};
use crate::write::{BoxFuture, Coordinator, Delivery, Kind, Runtime, Runtimes, Step, WriteFailure};

use super::{FIRST, LOCAL_MACHINE, PROJECT, fixture::Fixture};

const TERMINAL: &str = "a3110000-0000-4000-8000-000000000016";
const TEXT: &str = "fixture prompt";
const KEY: &str = "workspace-submit-retry";

struct Script {
    probes: Mutex<VecDeque<ComposerState>>,
    deliveries: Mutex<VecDeque<Delivery>>,
    writes: Mutex<Vec<(Step, Delivery)>>,
}

impl Script {
    fn new(
        probes: impl IntoIterator<Item = ComposerState>,
        deliveries: impl IntoIterator<Item = Delivery>,
    ) -> Self {
        Self {
            probes: Mutex::new(probes.into_iter().collect()),
            deliveries: Mutex::new(deliveries.into_iter().collect()),
            writes: Mutex::new(Vec::new()),
        }
    }

    fn assert_steps(&self, expected: &[Step]) {
        let writes = self.writes.lock().unwrap();
        let steps: Vec<&Step> = writes.iter().map(|(step, _)| step).collect();
        assert_eq!(steps, expected.iter().collect::<Vec<_>>());
    }
}

impl PaneCapture for Script {
    async fn capture(
        &self,
        _terminal: Uuid,
        _lines: i64,
    ) -> Result<PaneSnapshot, PaneCaptureError> {
        panic!("verified submission must use the composer probe")
    }
}

impl ComposerProbe for Script {
    fn read<'a>(&'a self, terminal: &'a Terminal) -> BoxFuture<'a, ComposerState> {
        Box::pin(async move {
            assert_eq!(terminal.id.to_string(), TERMINAL);
            if let Some(frame) = self.probes.lock().unwrap().pop_front() {
                return frame;
            }
            assert_eq!(
                self.writes.lock().unwrap().last(),
                Some(&(enter(), Delivery::Delivered)),
                "a composer read before acknowledged Enter must be scripted"
            );
            ComposerState::Empty
        })
    }
}

impl Runtime for Script {
    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            assert_eq!(terminal.id.to_string(), TERMINAL);
            let delivery = self
                .deliveries
                .lock()
                .unwrap()
                .pop_front()
                .expect("host write was scripted");
            self.writes
                .lock()
                .unwrap()
                .push((step.clone(), delivery.clone()));
            Ok(delivery)
        })
    }
}

async fn prepared(script: &Arc<Script>) -> anyhow::Result<(Fixture, Coordinator)> {
    let fixture = Fixture::new().await?;
    fixture
        .seed(
            "UPDATE terminals SET state = 'live', host_epoch = 'workspace-submit-fixture',
                 locator = jsonb_build_object('host_terminal_id', id::text),
                 locator_key = 'native:workspace-submit-fixture:' || id::text
             WHERE id = 'a3110000-0000-4000-8000-000000000016'::uuid",
        )
        .await?;
    let (leases, _events) = Registry::new(16);
    let coordinator = Coordinator::new(
        Arc::clone(&fixture.pool),
        Arc::new(leases),
        Runtimes {
            native: Some(script.clone()),
        },
    );
    Ok((fixture, coordinator))
}

async fn submit(
    fixture: &Fixture,
    coordinator: &Coordinator,
    script: &Script,
    project: &str,
    text: &str,
) -> Result<VerifiedSubmitOutcome, PaneIoError> {
    WorkspacePaneIo {
        pool: &fixture.pool,
        local_machine: Uuid::parse_str(LOCAL_MACHINE).unwrap(),
        capture: script,
    }
    .submit_text(
        FIRST,
        text,
        KEY,
        coordinator,
        script,
        async |terminal: &Terminal| terminal.project_id.to_string() == project,
    )
    .await
}

fn enter() -> Step {
    Step {
        kind: Kind::Key,
        payload: "enter".into(),
        submit: false,
    }
}

fn text() -> Step {
    Step {
        kind: Kind::Text,
        payload: format!("{TEXT}\n"),
        submit: false,
    }
}

#[tokio::test]
async fn workspace_submit_verifies_fresh_text_with_separate_enter() -> anyhow::Result<()> {
    let script = Arc::new(Script::new(
        [ComposerState::Empty],
        [Delivery::Delivered, Delivery::Delivered],
    ));
    let (fixture, coordinator) = prepared(&script).await?;
    assert_eq!(
        submit(&fixture, &coordinator, &script, PROJECT, TEXT).await,
        Ok(VerifiedSubmitOutcome::Verified)
    );
    script.assert_steps(&[text(), enter()]);
    assert!(script.probes.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn workspace_submit_resumes_exact_held_text_without_retyping() -> anyhow::Result<()> {
    let script = Arc::new(Script::new(
        [ComposerState::Empty, ComposerState::Draft(TEXT.into())],
        [
            Delivery::Delivered,
            Delivery::Uncertain {
                detail: "private-host-sentinel".into(),
            },
            Delivery::Delivered,
        ],
    ));
    let (fixture, coordinator) = prepared(&script).await?;
    assert_eq!(
        submit(&fixture, &coordinator, &script, PROJECT, TEXT).await,
        Ok(VerifiedSubmitOutcome::Unverified)
    );
    let id = Uuid::parse_str(TERMINAL)?;
    let action = format!("workspace-pane-send:{FIRST}:{KEY}");
    assert!(
        coordinator
            .require(id)
            .await?
            .unresolved_writes
            .get(&action)
            .is_some()
    );
    assert_eq!(
        submit(
            &fixture,
            &coordinator,
            &script,
            PROJECT,
            "different payload"
        )
        .await
        .unwrap_err()
        .code,
        "invalid_op"
    );
    assert_eq!(
        submit(&fixture, &coordinator, &script, PROJECT, TEXT).await,
        Ok(VerifiedSubmitOutcome::Verified)
    );
    assert!(
        coordinator
            .require(id)
            .await?
            .unresolved_writes
            .get(&action)
            .is_none()
    );
    script.assert_steps(&[text(), enter(), enter()]);
    assert!(script.probes.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn workspace_submit_refuses_an_occupied_composer_before_writing() -> anyhow::Result<()> {
    let script = Arc::new(Script::new(
        [ComposerState::Draft("existing draft".into())],
        [],
    ));
    let (fixture, coordinator) = prepared(&script).await?;
    assert_eq!(
        submit(&fixture, &coordinator, &script, PROJECT, TEXT).await,
        Ok(VerifiedSubmitOutcome::ComposerOccupied)
    );
    assert!(script.writes.lock().unwrap().is_empty());
    assert!(script.probes.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn workspace_submit_rejects_foreign_terminal_before_host_access() -> anyhow::Result<()> {
    let script = Arc::new(Script::new([], []));
    let (fixture, coordinator) = prepared(&script).await?;
    let error = submit(&fixture, &coordinator, &script, "another-project", TEXT)
        .await
        .unwrap_err();
    assert_eq!(error.code, "forbidden");
    assert!(script.writes.lock().unwrap().is_empty());
    Ok(())
}

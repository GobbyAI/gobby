use std::path::PathBuf;
use std::sync::OnceLock;

use gobby_sessions::handoff_dispatch::DeliveryClaim;
use gobby_sessions::transcript_service::HubTranscripts;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_terminals::control::{ControlError, Inventory, Snapshot};
use gobby_terminals::write_api::{Route, TokenSlot};
use tokio::sync::watch;

use super::*;
use crate::hook_handlers::compact_continuation::{CLAUDE_COMPACT, DROID_COMPRESS};
use crate::hook_handlers::continuation_delivery::compact_composer::NativeCompactComposer;
use crate::hook_handoff_delivery::command::{
    CompactComposer, InterruptFailure, Submission, submit_compact_command,
};
use crate::run_terminal::{RunHost, RunHostControl};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    TranscriptThenInterrupted,
    SettledWithoutTranscript,
    CodexFullWindow,
    GenerationChanged,
    UncertainEscape,
    DroidActive,
    DroidFreshModal,
    DroidStaleModal,
    DroidOrdinaryOutput,
}

struct Pane {
    scenario: Scenario,
    pool: Arc<Pool>,
    transcript: PathBuf,
    ledger: Arc<AsyncMutex<ComposerLedger>>,
    draft: Mutex<Option<String>>,
    writes: Mutex<Vec<String>>,
    retry_screen: AtomicBool,
    submit_seen: AtomicBool,
    settle: Mutex<Option<tokio::task::JoinHandle<Result<(), TransactionError>>>>,
}

async fn set_status(pool: &Pool, status: &str) -> Result<(), TransactionError> {
    pool.transaction(None, async |tx| {
        tx.execute(
            "UPDATE sessions SET status = $2 WHERE id = $1",
            &[&SESSION, &status],
        )
        .await?;
        Ok(())
    })
    .await
}

impl Runtime for Pane {
    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFut<'a, Result<WriteDelivery, WriteFailure>> {
        Box::pin(async move {
            assert_eq!(terminal.id, NATIVE_ID);
            if step.kind == Kind::Key
                && matches!(
                    step.payload.as_str(),
                    "insert" | "delete" | "ctrl_k" | "backspace" | "ctrl_u"
                )
            {
                assert!(self.draft.lock().unwrap().is_none());
                return Ok(WriteDelivery::Delivered);
            }
            self.writes.lock().unwrap().push(step.payload.clone());
            match step.kind {
                Kind::Text => *self.draft.lock().unwrap() = Some(step.payload.clone()),
                Kind::Key if step.payload == "enter" => {
                    if !self.submit_seen.swap(true, Ordering::SeqCst) {
                        assert!(self.draft.lock().unwrap().take().is_some());
                        if matches!(
                            self.scenario,
                            Scenario::DroidFreshModal | Scenario::DroidOrdinaryOutput
                        ) {
                            set_status(&self.pool, "active").await.unwrap();
                        }
                    }
                }
                Kind::Key if step.payload == "escape" => match self.scenario {
                    Scenario::TranscriptThenInterrupted => {
                        let event = json!({"type":"user","message":{"role":"user",
                            "content":"[Request interrupted by user]"}});
                        std::fs::write(&self.transcript, format!("{event}\n")).unwrap();
                        let pool = self.pool.clone();
                        *self.settle.lock().unwrap() = Some(tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            set_status(&pool, "interrupted").await
                        }));
                    }
                    Scenario::SettledWithoutTranscript => {
                        set_status(&self.pool, "idle").await.unwrap();
                    }
                    Scenario::CodexFullWindow => {
                        let pool = self.pool.clone();
                        *self.settle.lock().unwrap() = Some(tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(14)).await;
                            set_status(&pool, "idle").await
                        }));
                    }
                    Scenario::GenerationChanged => {
                        write_attention(
                            &self.pool,
                            json!({"turn_lifecycle": {
                                "generation": 1, "outstanding_wait_tokens": []
                            }}),
                        )
                        .await
                        .unwrap();
                    }
                    Scenario::UncertainEscape => {
                        return Ok(WriteDelivery::Uncertain {
                            detail: "fixture lost key acknowledgement".into(),
                        });
                    }
                    _ => panic!("unexpected interrupt in fixture"),
                },
                other => panic!("unexpected write {other:?} {}", step.payload),
            }
            self.ledger.lock().await.observe_write(
                &NATIVE_ID.to_string(),
                Origin::Daemon,
                step,
                true,
                0.0,
            );
            Ok(WriteDelivery::Delivered)
        })
    }
}

impl ComposerProbe for Pane {
    fn read<'a>(&'a self, _: &'a Terminal) -> BoxFut<'a, ComposerState> {
        Box::pin(async {
            self.draft
                .lock()
                .unwrap()
                .clone()
                .map_or(ComposerState::Empty, ComposerState::Draft)
        })
    }
}

impl VerifiedLocalPane for Pane {
    fn terminal_id(&self) -> Uuid {
        NATIVE_ID
    }

    fn still_current<'a>(&'a self, terminal: &'a Terminal) -> BoxFut<'a, bool> {
        Box::pin(async {
            terminal.id == NATIVE_ID && terminal.host_epoch.as_deref() == Some(NATIVE_EPOCH)
        })
    }
}

impl RunHost for Arc<Pane> {
    fn open(&self) -> BoxFut<'_, Result<Box<dyn RunHostControl>, ControlError>> {
        Box::pin(async { Ok(Box::new(self.clone()) as Box<dyn RunHostControl>) })
    }

    fn pid(&self) -> Option<u32> {
        None
    }
}

impl RunHostControl for Arc<Pane> {
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>> {
        Box::pin(async { panic!("compact must not list panes") })
    }

    fn snapshot<'a>(
        &'a mut self,
        slot: &'a str,
        _: &'a str,
        _: usize,
        _: usize,
    ) -> BoxFut<'a, Result<Snapshot, ControlError>> {
        Box::pin(async move {
            assert_eq!(slot, NATIVE_ID.to_string());
            let submitted = self.submit_seen.load(Ordering::SeqCst);
            if self.scenario == Scenario::DroidFreshModal
                && submitted
                && !self.retry_screen.swap(true, Ordering::SeqCst)
            {
                return Err(ControlError::Closed);
            }
            let text = if submitted && self.scenario == Scenario::DroidOrdinaryOutput {
                "Waiting for Confirm /compress in another pane"
            } else if self.scenario == Scenario::DroidStaleModal || submitted {
                "╭─ Confirm /compress ─╮\nEnter to confirm"
            } else {
                "> "
            };
            Ok(Snapshot {
                text: text.into(),
                ..Snapshot::default()
            })
        })
    }

    fn kill_reporting<'a>(
        &'a mut self,
        _: &'a str,
        _: u64,
    ) -> BoxFut<'a, Result<bool, ControlError>> {
        Box::pin(async { panic!("compact must not stop a pane") })
    }
}

fn run_compact(
    source: SessionSource,
    scenario: Scenario,
) -> anyhow::Result<(Submission, Vec<String>)> {
    with_native(async move |pool| {
        let mut target = target();
        target.source = source;
        let home = tempfile::tempdir()?;
        let folder = match source {
            SessionSource::Claude => ".claude/projects",
            SessionSource::Codex => ".codex/sessions",
            SessionSource::Droid => ".factory/sessions",
            _ => unreachable!(),
        };
        let transcript = home.path().join(folder).join("fixture.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap())?;
        std::fs::write(&transcript, "")?;
        let claim = Arc::new(DeliveryClaim {
            session_id: SESSION,
            handoff_id: Uuid::new_v4(),
            attempt_id: "fixture-compact".into(),
            dispatch_owner: Uuid::new_v4(),
            dispatch_started_at: chrono::Utc::now(),
            reclaimed_dispatch_started_at: None,
        });
        let status = match scenario {
            Scenario::DroidFreshModal
            | Scenario::DroidStaleModal
            | Scenario::DroidOrdinaryOutput => "idle",
            _ => "active",
        };
        let markers = json!({"set_handoff_pending": {
            "attempt_id": claim.attempt_id,
            "clear_session": false,
            "handoff_record_id": claim.handoff_id,
            "dispatch_owner": claim.dispatch_owner,
            "dispatch_started_at": claim.dispatch_started_at,
        }});
        pool.transaction(None, async |tx| {
            tx.execute("UPDATE sessions SET status = $2, source = $3 WHERE id = $1",
                &[&SESSION, &status, &source.as_str()]).await?;
            tx.execute("INSERT INTO session_variables (session_id, variables, updated_at) VALUES ($1,$2,now())",
                &[&SESSION, &markers]).await?;
            Ok::<_, TransactionError>(())
        }).await?;
        let command = match source {
            SessionSource::Claude => CLAUDE_COMPACT,
            SessionSource::Codex => "/compact",
            SessionSource::Droid => DROID_COMPRESS,
            _ => unreachable!(),
        };
        let mut ledger = ComposerLedger::default();
        ledger.record_spawn(&NATIVE_ID.to_string(), NATIVE_EPOCH);
        let ledger = Arc::new(AsyncMutex::new(ledger));
        let pane = Arc::new(Pane {
            scenario,
            pool: pool.clone(),
            transcript: transcript.clone(),
            ledger: ledger.clone(),
            draft: Mutex::new(None),
            writes: Mutex::new(Vec::new()),
            retry_screen: AtomicBool::new(false),
            submit_seen: AtomicBool::new(false),
            settle: Mutex::new(None),
        });
        let (registry, _events) = Registry::new(16);
        let writer = Arc::new(Coordinator::new(
            pool.clone(),
            Arc::new(registry),
            Runtimes {
                native: Some(pane.clone()),
            },
        ));
        let token = TokenSlot::default();
        let _installed = token.install("compact-control-fixture".into());
        let route = Arc::new(Route::new(writer, token.clone()));
        let hold = route
            .acquire_action_hold(NATIVE_ID, None, &token.current().unwrap())
            .await?;
        let (_stop, shutdown) = watch::channel(false);
        let composer = NativeCompactComposer {
            pool,
            route,
            hold,
            ledger,
            probe: pane.clone(),
            pane: pane.clone(),
            receipts: Arc::default(),
            request: VerifiedSubmitRequest {
                terminal_id: NATIVE_ID,
                action_key: claim.attempt_id.clone(),
                idempotency_key: claim.attempt_id.clone(),
                text: command.into(),
            },
            baseline: OnceLock::new(),
            claim: OnceLock::new(),
            preparation_failure: OnceLock::new(),
            transcript: Some((
                HubTranscripts {
                    hub: target.scope.machine_id,
                    folders: TranscriptFolders::new(home.path(), None),
                },
                transcript,
            )),
            target,
            shutdown,
            screen: Arc::new(pane.clone()),
            compact_cursor: Arc::default(),
        };
        composer.bind_claim(claim);
        let outcome = submit_compact_command(composer, command, || async { true }).await;
        let settle = pane.settle.lock().unwrap().take();
        if let Some(settle) = settle {
            settle.await??;
        }
        let writes = pane.writes.lock().unwrap().clone();
        Ok((outcome, writes))
    })
}

#[test]
fn observed_claude_interrupt_then_reducer_settlement_submits_compact() -> anyhow::Result<()> {
    let (outcome, writes) =
        run_compact(SessionSource::Claude, Scenario::TranscriptThenInterrupted)?;
    assert_eq!(outcome, Submission::Submitted);
    assert_eq!(writes, ["escape", CLAUDE_COMPACT, "enter"]);
    Ok(())
}

#[test]
fn silent_codex_settlement_gets_the_full_single_press_window() -> anyhow::Result<()> {
    let (outcome, writes) = run_compact(SessionSource::Codex, Scenario::CodexFullWindow)?;
    assert_eq!(outcome, Submission::Submitted);
    assert_eq!(writes, ["escape", "/compact", "enter"]);
    Ok(())
}

#[test]
fn silent_claude_settlement_submits_without_another_press() -> anyhow::Result<()> {
    let (outcome, writes) = run_compact(SessionSource::Claude, Scenario::SettledWithoutTranscript)?;
    assert_eq!(outcome, Submission::Submitted);
    assert_eq!(writes, ["escape", CLAUDE_COMPACT, "enter"]);
    Ok(())
}

#[test]
fn rotated_turn_or_uncertain_escape_never_receives_another_key() -> anyhow::Result<()> {
    for scenario in [Scenario::GenerationChanged, Scenario::UncertainEscape] {
        let (outcome, writes) = run_compact(SessionSource::Claude, scenario)?;
        assert_eq!(
            outcome,
            Submission::PreparationRefused(InterruptFailure::Unconfirmed)
        );
        assert_eq!(writes, ["escape"]);
    }
    Ok(())
}

#[test]
fn active_droid_without_interrupt_observer_receives_no_key() -> anyhow::Result<()> {
    let (outcome, writes) = run_compact(SessionSource::Droid, Scenario::DroidActive)?;
    assert_eq!(
        outcome,
        Submission::PreparationRefused(InterruptFailure::ObservationUnavailable)
    );
    assert!(writes.is_empty());
    Ok(())
}

#[test]
fn droid_confirms_the_fresh_modal_once_after_a_failed_capture() -> anyhow::Result<()> {
    let (outcome, writes) = run_compact(SessionSource::Droid, Scenario::DroidFreshModal)?;
    assert_eq!(outcome, Submission::Submitted);
    assert_eq!(writes, [DROID_COMPRESS, "enter", "enter"]);
    Ok(())
}

#[test]
fn droid_never_submits_into_an_existing_modal() -> anyhow::Result<()> {
    let (outcome, writes) = run_compact(SessionSource::Droid, Scenario::DroidStaleModal)?;
    assert_eq!(outcome, Submission::Refused);
    assert!(writes.is_empty());
    Ok(())
}

#[test]
fn droid_does_not_confirm_ordinary_output_mentioning_the_modal() -> anyhow::Result<()> {
    let (outcome, writes) = run_compact(SessionSource::Droid, Scenario::DroidOrdinaryOutput)?;
    assert_eq!(outcome, Submission::Submitted);
    assert_eq!(writes, [DROID_COMPRESS, "enter"]);
    Ok(())
}

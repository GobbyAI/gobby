use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::Result;
use gobby_terminals::composer_ledger::saver::ComposerSaver;
use gobby_terminals::composer_ledger::{
    BlockReason, ComposerLedger, ComposerRead, HostEvent, HostResume,
};
use gobby_terminals::write::BatchRuntime;

use super::*;

const GAP: ComposerRead = ComposerRead::Blocked(BlockReason::Gap);

struct SaverFixture {
    saver: Arc<ComposerSaver>,
    periodic: tokio::task::JoinHandle<()>,
}

impl SaverFixture {
    async fn stop(mut self) -> Result<()> {
        self.saver.close();
        self.periodic.abort();
        let joined = (&mut self.periodic).await;
        self.saver.drained().await;
        match joined {
            Err(error) if !error.is_cancelled() => Err(error.into()),
            _ => Ok(()),
        }
    }
}

impl Drop for SaverFixture {
    fn drop(&mut self) {
        self.saver.close();
        self.periodic.abort();
    }
}

struct SnapshotFixture {
    home: TempDir,
    path: PathBuf,
    ledger: Arc<tokio::sync::Mutex<ComposerLedger>>,
}

impl SnapshotFixture {
    fn new(terminals: &[&Terminal]) -> Result<Self> {
        let home = tempfile::tempdir()?;
        let runtime = home.path().join("runtime");
        std::fs::create_dir(&runtime)?;
        let path = runtime.join("composer_ledger.json");
        let mut ledger = ComposerLedger::default();
        for terminal in terminals {
            ledger.record_spawn(&terminal.id.to_string(), EPOCH);
        }
        ledger.save(&path)?;
        Ok(Self {
            home,
            path,
            ledger: Arc::new(tokio::sync::Mutex::new(ledger)),
        })
    }

    async fn writer(&self, host: &FakeHost) -> Result<(NativeWrite, SaverFixture)> {
        let saver = ComposerSaver::acquire(self.home.path(), Arc::clone(&self.ledger)).await?;
        let worker = Arc::clone(&saver);
        let periodic = tokio::spawn(async move {
            worker.run_periodic(Duration::from_millis(100)).await;
        });
        let writer = NativeWrite::new(HostOptions {
            gobby_home: Some(self.home.path().to_owned()),
            ..host.options()
        })
        .with_composer_saver(Arc::clone(&saver));
        Ok((writer, SaverFixture { saver, periodic }))
    }

    fn read(&self, terminal: &Terminal) -> Result<ComposerRead> {
        read_snapshot(&self.path, terminal.id)
    }

    fn obstruct(&self) -> Result<PathBuf> {
        let backup = self.path.with_extension("before");
        std::fs::rename(&self.path, &backup)?;
        std::fs::create_dir(&self.path)?;
        Ok(backup)
    }

    fn restore(&self, backup: &Path) -> Result<()> {
        std::fs::remove_dir(&self.path)?;
        std::fs::rename(backup, &self.path)?;
        Ok(())
    }
}

fn read_snapshot(path: &Path, terminal: Uuid) -> Result<ComposerRead> {
    Ok(ComposerLedger::load(path)?.read(&terminal.to_string()))
}

#[tokio::test]
async fn composer_guard_next_save_persists_after_the_snapshot_path_recovers() -> Result<()> {
    let terminal = row(Some("retry-save"), Some(EPOCH));
    let fixture = SnapshotFixture::new(&[&terminal])?;
    let host = FakeHost::new(|_| ok());
    let (writer, _owner) = fixture.writer(&host).await?;
    let backup = fixture.obstruct()?;

    let input = step(Kind::Input, "fixture", false);
    let first = writer.write(&terminal, &input).await;
    fixture.restore(&backup)?;
    let second = writer.write(&terminal, &input).await;

    assert_eq!(second, Ok(Delivery::Delivered));
    assert_eq!(fixture.read(&terminal)?, GAP, "the next save is durable");
    assert_eq!(first.expect_err("obstructed save").stage, Stage::None);
    assert_eq!(host.writes_to("retry-save").len(), 1);
    Ok(())
}

#[tokio::test]
async fn composer_guard_save_failure_sends_no_frame_and_next_save_recovers() -> Result<()> {
    let terminal = row(Some("save-failed"), Some(EPOCH));
    let fixture = SnapshotFixture::new(&[&terminal])?;
    let host = FakeHost::new(|_| ok());
    let (writer, _owner) = fixture.writer(&host).await?;
    let backup = fixture.obstruct()?;

    let input = step(Kind::Input, "fixture", false);
    let failed = writer.write(&terminal, &input).await;
    assert!(
        host.logged("write").is_empty(),
        "the host recorded an input frame after the guard save failed"
    );
    let failure = failed.expect_err("failed guard save must refuse the write");
    assert_eq!(failure.stage, Stage::None);
    assert_eq!(failure.code, "composer_guard_unavailable");
    assert!(failure.detail.contains("nothing was typed"));

    fixture.restore(&backup)?;
    assert_eq!(
        writer.write(&terminal, &input).await,
        Ok(Delivery::Delivered)
    );
    assert_eq!(host.logged("write").len(), 1);
    assert_eq!(fixture.read(&terminal)?, GAP);
    assert_eq!(
        std::fs::metadata(&fixture.path)?.permissions().mode() & 0o777,
        0o600
    );
    Ok(())
}

#[tokio::test]
async fn composer_guard_confirmed_write_without_event_survives_reload() -> Result<()> {
    let terminal = row(Some("confirmed"), Some(EPOCH));
    let fixture = SnapshotFixture::new(&[&terminal])?;
    let host = FakeHost::new(|_| ok());
    let (writer, _owner) = fixture.writer(&host).await?;
    let result = writer
        .write(&terminal, &step(Kind::Input, "fixture", false))
        .await;

    assert_eq!(result, Ok(Delivery::Delivered));
    assert_eq!(host.writes_to("confirmed").len(), 1);
    assert_eq!(
        fixture.read(&terminal)?,
        GAP,
        "ACK without a matching event"
    );
    Ok(())
}

#[tokio::test]
async fn composer_guard_uncertain_write_without_event_survives_reload() -> Result<()> {
    let terminal = row(Some("uncertain"), Some(EPOCH));
    let fixture = SnapshotFixture::new(&[&terminal])?;
    let host = FakeHost::new(|_| Answer::Hangup);
    let (writer, _owner) = fixture.writer(&host).await?;
    let result = writer
        .write(&terminal, &step(Kind::Input, "fixture", false))
        .await;

    assert!(matches!(result, Ok(Delivery::Uncertain { .. })));
    assert_eq!(host.writes_to("uncertain").len(), 1, "never resend input");
    assert_eq!(
        fixture.read(&terminal)?,
        GAP,
        "lost ACK without a host event"
    );
    Ok(())
}

#[tokio::test]
async fn composer_guard_enter_refusal_keeps_the_delivered_text_blocked() -> Result<()> {
    let terminal = row(Some("enter-gone"), Some(EPOCH));
    let fixture = SnapshotFixture::new(&[&terminal])?;
    let host = FakeHost::new(by_terminal);
    let (writer, _owner) = fixture.writer(&host).await?;
    let result = writer
        .write(&terminal, &step(Kind::Text, "fixture", true))
        .await;

    assert_eq!(refusal(result), (Stage::Partial, "terminal_gone".into()));
    let writes = host.writes_to("enter-gone");
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0].request["kind"], "paste");
    assert_eq!(writes[1].request["kind"], "key");
    assert_eq!(fixture.read(&terminal)?, GAP, "partial submit");
    Ok(())
}

#[tokio::test]
async fn composer_guard_batch_persists_all_targets_before_dispatch() -> Result<()> {
    let delivered = row(Some("delivered"), Some(EPOCH));
    let refused = row(Some("refused"), Some(EPOCH));
    let fixture = SnapshotFixture::new(&[&delivered, &refused])?;
    let path = fixture.path.clone();
    let before_reply = Arc::new(Mutex::new(None));
    let recorded = Arc::clone(&before_reply);
    let ids = [delivered.id, refused.id];
    let host = FakeHost::new(move |request| {
        *recorded.lock().unwrap() = Some(ids.map(|id| read_snapshot(&path, id).ok()));
        let Answer::Reply(mut reply) = batch_ok(request) else {
            unreachable!()
        };
        let result = &mut reply["results"][1];
        result["ok"] = json!(false);
        result["written"] = json!(false);
        result["error"] = json!("terminal_gone");
        result["stage"] = json!("none");
        Answer::Reply(reply)
    });
    let (writer, _owner) = fixture.writer(&host).await?;

    let outcome = writer
        .write_batch(vec![
            target("a", delivered.clone(), &[(Kind::Input, "a", 0)]),
            target("b", refused.clone(), &[(Kind::Input, "b", 0)]),
        ])
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(outcome[0].outcome, Ok(Delivery::Delivered));
    assert_eq!(
        refusal(outcome[1].outcome.clone()),
        (Stage::None, "terminal_gone".into())
    );
    assert_eq!(
        *before_reply.lock().unwrap(),
        Some([Some(GAP), Some(GAP)]),
        "all targeted guards must be saved before the batch reaches the host"
    );
    assert_eq!(fixture.read(&delivered)?, GAP);
    tokio::time::timeout(Duration::from_secs(8), async {
        while fixture.read(&refused)? != ComposerRead::Empty {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .expect("the definite refusal clears only its own guard")?;
    Ok(())
}

#[tokio::test]
async fn composer_guard_incomplete_batch_reply_keeps_every_guard() -> Result<()> {
    let first = row(Some("first"), Some(EPOCH));
    let second = row(Some("second"), Some(EPOCH));
    let fixture = SnapshotFixture::new(&[&first, &second])?;
    let host = FakeHost::new(|request| {
        Answer::Reply(json!({
            "ok": true,
            "results": [{
                "recipient_id": request["targets"][0]["recipient_id"],
                "host_terminal_id": request["targets"][0]["host_terminal_id"],
                "ok": false,
                "written": false,
                "error": "terminal_gone",
                "stage": "none"
            }]
        }))
    });
    let (writer, _owner) = fixture.writer(&host).await?;
    let outcomes = writer
        .write_batch(vec![
            target("a", first.clone(), &[(Kind::Input, "a", 0)]),
            target("b", second.clone(), &[(Kind::Input, "b", 0)]),
        ])
        .await
        .map_err(anyhow::Error::msg)?;

    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes
            .iter()
            .all(|result| matches!(&result.outcome, Ok(Delivery::Uncertain { .. })))
    );
    assert_eq!(fixture.read(&first)?, GAP, "uncorrelated refusal");
    assert_eq!(fixture.read(&second)?, GAP, "missing outcome");
    Ok(())
}

#[tokio::test]
async fn composer_guard_late_event_preserves_existing_release_semantics() -> Result<()> {
    for batch in [false, true] {
        let terminal = row(Some("late-event"), Some(EPOCH));
        let fixture = SnapshotFixture::new(&[&terminal])?;
        let host = FakeHost::new(move |request| if batch { batch_ok(request) } else { ok() });
        let (writer, _owner) = fixture.writer(&host).await?;
        let wire_method = if batch { "write_batch" } else { "write" };
        let result = if batch {
            writer
                .write_batch(vec![target(
                    "late",
                    terminal.clone(),
                    &[(Kind::Input, "fixture", 0)],
                )])
                .await
                .map_err(anyhow::Error::msg)?
                .remove(0)
                .outcome
        } else {
            writer
                .write(&terminal, &step(Kind::Input, "fixture", false))
                .await
        };
        assert_eq!(result, Ok(Delivery::Delivered));
        assert_eq!(fixture.read(&terminal)?, GAP, "event is still withheld");

        let terminal_id = terminal.id.to_string();
        let writer_id = format!("fixture:{}", host.logged(wire_method)[0].connection);
        ComposerLedger::observe_received_event(
            &fixture.ledger,
            EPOCH,
            1,
            HostEvent::ControlWrite {
                terminal_id: &terminal_id,
                connection_id: &writer_id,
            },
            0.0,
        )
        .await;
        {
            let mut ledger = fixture.ledger.lock().await;
            assert_eq!(
                ledger.read(&terminal_id),
                GAP,
                "existing ordinary write state"
            );
            ledger.release(&terminal_id);
        }
        let released = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let recovered = ComposerLedger::load(&fixture.path)?;
                if recovered.host_cursor() == Some((EPOCH, 1))
                    && recovered.read(&terminal_id) == ComposerRead::Empty
                {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
        released.expect("late event settled its guard and release survived reload")?;
    }
    Ok(())
}

#[tokio::test]
async fn composer_guard_verified_write_settles_on_its_ordered_receipt() -> Result<()> {
    let terminal = row(Some("verified"), Some(EPOCH));
    let fixture = SnapshotFixture::new(&[&terminal])?;
    let path = fixture.path.clone();
    let terminal_id = terminal.id;
    let at_dispatch = Arc::new(Mutex::new(None));
    let observed = Arc::clone(&at_dispatch);
    let host = FakeHost::new(move |_| {
        *observed.lock().unwrap() = read_snapshot(&path, terminal_id).ok();
        ok()
    });
    let (writer, _owner) = fixture.writer(&host).await?;
    fixture.ledger.lock().await.resume_host(HostResume {
        epoch: EPOCH,
        seq: 0,
        since: Some(0),
        gap: false,
        composer_floor: Some(0),
        composer_gap: None,
    });
    let id = terminal.id.to_string();
    let text = "fixture draft";
    let cases = [
        (
            1,
            step(Kind::Text, text, false),
            ComposerRead::Held {
                text: Some(text.into()),
                unsubmitted: true,
            },
        ),
        (2, step(Kind::Key, "enter", false), ComposerRead::Empty),
    ];
    for (index, (seq, input, settled)) in cases.into_iter().enumerate() {
        let emit_event = async {
            host.wait_for_request(|| host.writes_to("verified").len() > index)
                .await;
            let writer_id = format!("fixture:{}", host.writes_to("verified")[index].connection);
            ComposerLedger::observe_received_event(
                &fixture.ledger,
                EPOCH,
                seq,
                HostEvent::ControlWrite {
                    terminal_id: &id,
                    connection_id: &writer_id,
                },
                0.0,
            )
            .await;
        };
        let (result, ()) = tokio::join!(
            writer.write_with_composer(&terminal, &input, Some(Arc::clone(&fixture.ledger))),
            emit_event
        );
        assert_eq!(result, Ok(Delivery::Delivered));
        assert_eq!(at_dispatch.lock().unwrap().take(), Some(GAP));
        assert_eq!(fixture.ledger.lock().await.read_for_delivery(&id), settled);
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let saved = ComposerLedger::load(&fixture.path)?;
                if saved.host_cursor() == Some((EPOCH, seq)) && saved.read(&id) == settled {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("ordered receipt settlement persisted")?;
    }
    let kinds: Vec<_> = host
        .writes_to("verified")
        .iter()
        .map(|write| write.request["kind"].clone())
        .collect();
    assert_eq!(kinds, ["paste", "key"], "verified text is one paste");
    Ok(())
}

#[tokio::test]
async fn composer_guard_invalid_snapshot_stays_blocked_and_unmodified() -> Result<()> {
    for invalid in [
        b"{not json".as_slice(),
        br#"{"version":999,"seq":0,"host":null,"terminals":{}}"#,
    ] {
        let terminal = row(Some("invalid-state"), Some(EPOCH));
        let fixture = SnapshotFixture::new(&[&terminal])?;
        std::fs::write(&fixture.path, invalid)?;
        let host = FakeHost::new(|_| ok());
        let (writer, _owner) = fixture.writer(&host).await?;
        let result = writer
            .write(&terminal, &step(Kind::Input, "fixture", false))
            .await;

        assert!(
            host.logged("write").is_empty(),
            "invalid state blocks admission"
        );
        assert_eq!(result.expect_err("guard admission").stage, Stage::None);
        assert_eq!(std::fs::read(&fixture.path)?, invalid);
    }
    Ok(())
}

#[tokio::test]
async fn composer_guard_operator_can_move_unreadable_snapshot_aside() -> Result<()> {
    let terminal = row(Some("recovered"), Some(EPOCH));
    let fixture = SnapshotFixture::new(&[&terminal])?;
    let invalid = b"{not json";
    std::fs::write(&fixture.path, invalid)?;
    let host = FakeHost::new(|_| ok());
    let (writer, owner) = fixture.writer(&host).await?;
    let input = step(Kind::Input, "fixture", false);
    assert_eq!(
        refusal(writer.write(&terminal, &input).await),
        (Stage::None, "composer_guard_unavailable".into())
    );
    assert!(host.writes_to("recovered").is_empty());
    owner.stop().await?;
    let preserved = fixture.path.with_extension("unreadable");
    std::fs::rename(&fixture.path, &preserved)?;
    let (writer, _owner) = fixture.writer(&host).await?;
    assert_eq!(
        writer.write(&terminal, &input).await,
        Ok(Delivery::Delivered)
    );
    assert_eq!(host.writes_to("recovered").len(), 1);
    assert_eq!(std::fs::read(&preserved)?, invalid);
    assert_eq!(fixture.read(&terminal)?, GAP);
    Ok(())
}

#[tokio::test]
#[ignore = "subprocess entry point for composer_guard_killed_writer"]
async fn composer_guard_child_entry() -> Result<()> {
    let mut terminal = row(Some("killed"), Some(EPOCH));
    terminal.id = std::env::var("TEST_COMPOSER_TERMINAL_ID")?.parse()?;
    let home = PathBuf::from(std::env::var("TEST_COMPOSER_HOME")?);
    let ledger = Arc::new(tokio::sync::Mutex::new(ComposerLedger::default()));
    let saver = ComposerSaver::acquire(&home, ledger).await?;
    let writer = NativeWrite::new(HostOptions {
        gobby_home: Some(home),
        socket_dir: std::env::var("TEST_COMPOSER_SOCKET_DIR")?.into(),
        machine_id: MACHINE.into(),
        write_ack_timeout: Duration::from_secs(60),
        ..HostOptions::default()
    })
    .with_composer_saver(saver);
    let result = writer
        .write(&terminal, &step(Kind::Input, "fixture", false))
        .await;
    anyhow::bail!("host reply was withheld and the writer should be killed: {result:?}")
}

#[tokio::test]
async fn composer_guard_killed_writer_reloads_gap_with_cursor_past_missing_event() -> Result<()> {
    let terminal = row(Some("killed"), Some(EPOCH));
    let fixture = SnapshotFixture::new(&[&terminal])?;
    // An ordered subscriber may no longer be able to replay the missing write
    // event. Reload must recover the safety state from the snapshot itself.
    let mut ledger = ComposerLedger::load(&fixture.path)?;
    ledger.observe_host_event(EPOCH, 43, HostEvent::Control, None, 0.0);
    ledger.save(&fixture.path)?;
    let host = FakeHost::new(|_| Answer::Withhold);
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .args([
            "write_runtimes::composer_persistence::composer_guard_child_entry",
            "--exact",
            "--ignored",
        ])
        .env("TEST_COMPOSER_HOME", fixture.home.path())
        .env("TEST_COMPOSER_SOCKET_DIR", host.options().socket_dir)
        .env("TEST_COMPOSER_TERMINAL_ID", terminal.id.to_string())
        .kill_on_drop(true)
        .spawn()?;

    tokio::select! {
        status = child.wait() => anyhow::bail!("writer stopped before dispatch: {}", status?),
        () = host.wait_for_request(|| !host.writes_to("killed").is_empty()) => {},
    }
    child.kill().await?;

    assert_eq!(host.writes_to("killed").len(), 1);
    let recovered = ComposerLedger::load(&fixture.path)?;
    assert_eq!(recovered.host_cursor(), Some((EPOCH, 43)));
    assert_eq!(
        recovered.read(&terminal.id.to_string()),
        GAP,
        "killed after dispatch with no replayable write event"
    );
    Ok(())
}

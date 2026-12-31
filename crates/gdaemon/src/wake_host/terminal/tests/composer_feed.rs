use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_terminals::composer_ledger::{BlockReason, ComposerLedger, ComposerRead, HostEvent};
use gobby_terminals::control::{ControlClient, PROTOCOL_VERSION};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, duplex};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use super::{EPOCH, Rig};
use crate::wake_host::settle::HostForward;
use crate::wake_host::subscription::{ComposerFeed, follow, run};

pub(super) struct FixtureFeed {
    host: JoinHandle<Result<()>>,
    reader: JoinHandle<Result<()>>,
}

impl Drop for FixtureFeed {
    fn drop(&mut self) {
        self.host.abort();
        self.reader.abort();
    }
}

async fn write_line(stream: &mut BufReader<DuplexStream>, value: &Value) -> Result<()> {
    stream
        .get_mut()
        .write_all(format!("{value}\n").as_bytes())
        .await?;
    Ok(())
}

async fn request(stream: &mut BufReader<DuplexStream>, method: &str) -> Result<Value> {
    let mut line = String::new();
    ensure!(
        stream.read_line(&mut line).await? > 0,
        "fixture connection closed"
    );
    let value: Value = serde_json::from_str(&line)?;
    ensure!(value["method"] == method, "expected request {method}");
    Ok(value)
}

pub(super) async fn connection(
    mut ack: Value,
    since: Option<u64>,
    events: Vec<Value>,
) -> Result<(ControlClient<DuplexStream>, JoinHandle<Result<()>>)> {
    let (near, far) = duplex(8192);
    let host = tokio::spawn(async move {
        let mut stream = BufReader::new(far);
        let hello = request(&mut stream, "hello").await?;
        write_line(
            &mut stream,
            &json!({
                "id": hello["id"], "ok": true, "host_epoch": ack["epoch"],
                "version": "fixture", "protocol_version": PROTOCOL_VERSION,
            }),
        )
        .await?;
        let subscribe = request(&mut stream, "subscribe_events").await?;
        ensure!(subscribe["since"].as_u64() == since, "wrong resume cursor");
        ack["id"] = subscribe["id"].clone();
        ack["ok"] = json!(true);
        ack["subscribed"] = json!(true);
        write_line(&mut stream, &ack).await?;
        for event in events {
            write_line(&mut stream, &event).await?;
        }
        let mut line = String::new();
        ensure!(
            stream.read_line(&mut line).await? == 0,
            "unexpected post-subscription request"
        );
        Ok(())
    });
    let mut client = ControlClient::new(near);
    tokio::time::timeout(Duration::from_secs(2), client.hello("fixture")).await??;
    Ok((client, host))
}

pub(super) fn control_event(epoch: &str, seq: u64, terminal: &str) -> Value {
    json!({
        "event": "input_activity", "epoch": epoch, "seq": seq,
        "terminal_id": terminal, "host_terminal_id": "slot", "attachment_id": "fixture",
        "kind": "input", "bytes": 1, "interrupt": null, "submit": false,
        "effect": "control", "edits": null,
    })
}

pub(super) async fn wait_cursor(
    ledger: &Mutex<ComposerLedger>,
    epoch: &str,
    seq: u64,
) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if ledger.lock().await.host_cursor() == Some((epoch, seq)) {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("receiver did not reach the advertised cursor")
}

pub(super) async fn follow_fixture(
    ledger: Arc<Mutex<ComposerLedger>>,
    ack: Value,
    since: Option<u64>,
    events: Vec<Value>,
) -> Result<FixtureFeed> {
    let epoch = ack["epoch"].as_str().context("fixture epoch")?.to_owned();
    let seq = events.last().unwrap_or(&ack)["seq"]
        .as_u64()
        .context("fixture cursor")?;
    let (mut client, host) = connection(ack, since, events).await?;
    let received = Arc::clone(&ledger);
    let reader =
        tokio::spawn(
            async move { follow(&received, &mut HostForward::default(), &mut client).await },
        );
    let feed = FixtureFeed { host, reader };
    wait_cursor(&ledger, &epoch, seq).await?;
    Ok(feed)
}

pub(super) fn ledger() -> ComposerLedger {
    let mut ledger = ComposerLedger::default();
    ledger.record_spawn("terminal", EPOCH);
    ledger.record_spawn("other", EPOCH);
    ledger.observe_host_event(EPOCH, 20, HostEvent::Control, None, 0.0);
    ledger
}

#[tokio::test]
async fn startup_shares_the_loaded_ledger_with_the_probe_handles_and_receiver() -> Result<()> {
    let home = tempfile::tempdir()?;
    let runtime = home.path().join("runtime");
    std::fs::create_dir(&runtime)?;
    let snapshot = runtime.join("composer_ledger.json");
    ledger().save(&snapshot)?;
    let saved_bytes = std::fs::read(&snapshot)?;
    let saved_mtime = std::fs::metadata(&snapshot)?.modified()?;
    let (mut client, _host) = connection(
        json!({"epoch": EPOCH, "seq": 21, "gap": false, "composer_floor": 0}),
        Some(20),
        vec![control_event(EPOCH, 21, "terminal")],
    )
    .await?;
    let (_feed, ledger, probe) = ComposerFeed::attach(home.path(), |shared| {
        Some(tokio::spawn(async move {
            let _ = follow(&shared, &mut HostForward::default(), &mut client).await;
        }))
    });
    let rig = Rig::published_shared(ledger).await?;
    let handles = rig.host().terminal.as_ref().context("terminal handles")?;
    assert!(Arc::ptr_eq(&handles.ledger, &probe.0));
    wait_cursor(&probe.0, EPOCH, 21).await?;
    assert_eq!(
        handles.ledger.lock().await.read_for_delivery("terminal"),
        ComposerRead::Empty
    );
    assert_eq!(std::fs::read(&snapshot)?, saved_bytes);
    assert_eq!(std::fs::metadata(&snapshot)?.modified()?, saved_mtime);
    Ok(())
}

#[tokio::test]
async fn complete_floor_and_gap_proof_preserve_only_unchanged_composers() -> Result<()> {
    let ledger = Arc::new(Mutex::new(ledger()));
    let _feed = follow_fixture(
        Arc::clone(&ledger),
        json!({"epoch": EPOCH, "seq": 22, "gap": true, "composer_floor": 1,
            "composer_gap": {"since": 20, "through": 22, "changed": ["other"]}}),
        Some(20),
        vec![],
    )
    .await?;
    let ledger = ledger.lock().await;
    assert_eq!(ledger.read_for_delivery("terminal"), ComposerRead::Empty);
    assert_eq!(
        ledger.read_for_delivery("other"),
        ComposerRead::Blocked(BlockReason::Gap)
    );
    Ok(())
}

#[tokio::test]
async fn new_epoch_clears_inherited_composers() -> Result<()> {
    let ledger = Arc::new(Mutex::new(ledger()));
    let _feed = follow_fixture(
        Arc::clone(&ledger),
        json!({"epoch": "replacement", "seq": 1, "gap": false, "composer_floor": 0}),
        None,
        vec![],
    )
    .await?;
    assert_eq!(
        ledger.lock().await.read_for_delivery("terminal"),
        ComposerRead::Blocked(BlockReason::Untracked)
    );
    Ok(())
}

#[tokio::test]
async fn missing_proof_or_floor_above_saved_cursor_blocks() -> Result<()> {
    for (ack, events) in [
        (
            json!({"epoch": EPOCH, "seq": 21, "gap": true, "composer_floor": 0}),
            vec![],
        ),
        (
            json!({"epoch": EPOCH, "seq": 21, "gap": false, "composer_floor": 21}),
            vec![control_event(EPOCH, 21, "other")],
        ),
    ] {
        let ledger = Arc::new(Mutex::new(ledger()));
        let _feed = follow_fixture(Arc::clone(&ledger), ack, Some(20), events).await?;
        assert_eq!(
            ledger.lock().await.read_for_delivery("terminal"),
            ComposerRead::Blocked(BlockReason::Gap)
        );
    }
    Ok(())
}

#[tokio::test]
async fn reconnect_resubscribes_from_last_observed_cursor() -> Result<()> {
    let ledger = Arc::new(Mutex::new(ledger()));
    let (first, host_before) = connection(
        json!({"epoch": EPOCH, "seq": 21, "gap": false, "composer_floor": 0}),
        Some(20),
        vec![control_event(EPOCH, 21, "terminal")],
    )
    .await?;
    let (second, host_after) = connection(
        json!({"epoch": EPOCH, "seq": 22, "gap": false, "composer_floor": 0}),
        Some(21),
        vec![control_event(EPOCH, 22, "terminal")],
    )
    .await?;
    let mut clients = [first, second].into_iter();
    let shared = Arc::clone(&ledger);
    let reader = tokio::spawn(async move {
        run(&shared, &mut HostForward::default(), || {
            std::future::ready(clients.next().context("fixture exhausted"))
        })
        .await;
        Ok(())
    });
    let _feed = FixtureFeed {
        host: host_after,
        reader,
    };
    let initial = wait_cursor(&ledger, EPOCH, 21).await;
    host_before.abort();
    initial?;
    wait_cursor(&ledger, EPOCH, 22).await?;
    assert_eq!(
        ledger.lock().await.read_for_delivery("terminal"),
        ComposerRead::Empty
    );
    Ok(())
}

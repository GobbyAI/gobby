use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, duplex};

use super::*;
use crate::composer_ledger::{ComposerRead, HostEvent};
use crate::control::PROTOCOL_VERSION;

async fn read_request(stream: &mut BufReader<DuplexStream>, method: &str) -> Result<Value> {
    let mut line = String::new();
    ensure!(stream.read_line(&mut line).await? != 0, "unexpected EOF");
    let value: Value = serde_json::from_str(&line)?;
    ensure!(value["method"] == method, "expected request {method}");
    Ok(value)
}

async fn reply(stream: &mut BufReader<DuplexStream>, value: Value) -> Result<()> {
    stream
        .get_mut()
        .write_all(format!("{value}\n").as_bytes())
        .await?;
    Ok(())
}

#[tokio::test]
async fn retry_refuses_operator_input_after_the_outer_admission() -> Result<()> {
    let mut state = ComposerLedger::default();
    state.record_spawn("terminal", "epoch");
    let revision = state
        .input_revision("terminal", "epoch")
        .expect("live input proof");
    let ledger = Mutex::new(state);
    let (client, host) = duplex(4096);
    let server = async {
        let mut stream = BufReader::new(host);
        let hello = read_request(&mut stream, "hello").await?;
        ledger.lock().await.observe_write(
            "terminal",
            crate::write::Origin::Operator,
            &Step {
                kind: Kind::Key,
                payload: "left".into(),
                submit: false,
            },
            true,
            1.0,
        );
        reply(
            &mut stream,
            json!({"id": hello["id"], "ok": true, "host_epoch": "epoch",
                "version": "fixture", "protocol_version": PROTOCOL_VERSION,
                "connection_id": "retry"}),
        )
        .await?;
        let mut line = String::new();
        assert_eq!(
            stream.read_line(&mut line).await?,
            0,
            "host received retry bytes"
        );
        Ok::<_, anyhow::Error>(())
    };
    let writer = async {
        let mut client = ControlClient::new(client);
        client.hello("fixture").await?;
        let step = Step {
            kind: Kind::Key,
            payload: "insert".into(),
            submit: false,
        };
        let request = write_request("slot", &step).expect("valid fixture key");
        let result = NativeWrite::exchange_receipted(
            client,
            "epoch",
            "terminal".into(),
            &step,
            request,
            ComposerAdmission {
                ledger: &ledger,
                input_revision: Some(revision),
            },
            WriteLimits {
                admission: Instant::now() + Duration::from_secs(2),
                acknowledgement: Duration::from_millis(250),
            },
        )
        .await;
        let failure = result.expect_err("stale revision must refuse the retry");
        assert_eq!(failure.stage, Stage::None);
        assert_eq!(failure.code, "composer_input_changed");
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(writer, server)?;
    Ok(())
}

async fn exchange(
    ledger: &Mutex<ComposerLedger>,
    step: &Step,
    writer: &str,
    seq: Option<u64>,
) -> Result<Delivery> {
    let (client, host) = duplex(4096);
    let server = async {
        let mut stream = BufReader::new(host);
        let hello = read_request(&mut stream, "hello").await?;
        reply(
            &mut stream,
            json!({"id": hello["id"], "ok": true, "host_epoch": "epoch",
            "version": "fixture", "protocol_version": PROTOCOL_VERSION, "connection_id": writer}),
        )
        .await?;
        let write = read_request(&mut stream, "write").await?;
        let kind = match step.kind {
            Kind::Text => "paste",
            kind => kind.as_str(),
        };
        assert_eq!(write["kind"], kind);
        assert_eq!(write["host_terminal_id"], "slot");
        let bytes = STANDARD.decode(write["data"].as_str().expect("host write data"))?;
        assert_eq!(bytes, step.payload.as_bytes());
        if let Some(seq) = seq {
            let event = ComposerLedger::observe_received_event(
                ledger,
                "epoch",
                seq,
                HostEvent::ControlWrite {
                    terminal_id: "terminal",
                    connection_id: writer,
                },
                0.0,
            );
            // The host can publish the event before the request's receipt is read.
            let respond = reply(
                &mut stream,
                json!({"id": write["id"], "ok": true, "written": true}),
            );
            let ((), result) = tokio::join!(event, respond);
            result?;
        }
        let mut extra = String::new();
        assert_eq!(
            stream.read_line(&mut extra).await?,
            0,
            "one operation per writer connection"
        );
        Ok::<_, anyhow::Error>(())
    };
    let writer = async {
        let mut client = ControlClient::new(client);
        client.hello("fixture").await?;
        let request = write_request("slot", step)
            .map_err(|error| anyhow::anyhow!("{}: {}", error.code, error.detail))?;
        NativeWrite::exchange_receipted(
            client,
            "epoch",
            "terminal".into(),
            step,
            request,
            ComposerAdmission {
                ledger,
                input_revision: None,
            },
            WriteLimits {
                admission: Instant::now() + Duration::from_secs(2),
                acknowledgement: Duration::from_millis(250),
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("{}: {}", error.code, error.detail))
    };
    let (output, ()) = tokio::try_join!(writer, server)?;
    Ok(output)
}

#[tokio::test]
async fn native_writer_joins_one_text_and_one_enter_to_ordered_events() -> Result<()> {
    let mut ledger = ComposerLedger::default();
    ledger.record_spawn("terminal", "epoch");
    let ledger = Mutex::new(ledger);
    let text = Step {
        kind: Kind::Text,
        payload: "fixture prompt".into(),
        submit: false,
    };
    let enter = Step {
        kind: Kind::Key,
        payload: "enter".into(),
        submit: false,
    };
    assert_eq!(
        exchange(&ledger, &text, "epoch:2:1", Some(1)).await?,
        Delivery::Delivered
    );
    assert_eq!(
        ledger.lock().await.read_for_delivery("terminal"),
        ComposerRead::Held {
            text: Some(text.payload),
            unsubmitted: true
        }
    );
    assert_eq!(
        exchange(&ledger, &enter, "epoch:2:2", Some(2)).await?,
        Delivery::Delivered
    );
    assert_eq!(
        ledger.lock().await.read_for_delivery("terminal"),
        ComposerRead::Empty
    );

    for (seq, writer) in [(3, "foreign"), (4, "epoch:2:4")] {
        ledger.lock().await.release("terminal");
        let _unreceipted = if seq == 4 {
            let (receipt, applied) = ledger
                .lock()
                .await
                .expect_verified_write("epoch", "terminal", writer)
                .expect("current fixture subscription");
            drop(receipt);
            Some(applied)
        } else {
            None
        };
        ComposerLedger::observe_received_event(
            &ledger,
            "epoch",
            seq,
            HostEvent::ControlWrite {
                terminal_id: "terminal",
                connection_id: writer,
            },
            0.0,
        )
        .await;
        assert_eq!(
            ledger.lock().await.read_for_delivery("terminal"),
            ComposerRead::Blocked(BlockReason::Gap)
        );
    }
    Ok(())
}

#[tokio::test]
async fn native_writer_missing_ack_marks_current_composer_gap() -> Result<()> {
    let mut ledger = ComposerLedger::default();
    ledger.record_spawn("terminal", "epoch");
    let ledger = Mutex::new(ledger);
    let text = Step {
        kind: Kind::Text,
        payload: "fixture prompt".into(),
        submit: false,
    };
    let output = tokio::time::timeout(
        Duration::from_secs(8),
        exchange(&ledger, &text, "epoch:2:1", None),
    )
    .await??;
    assert!(matches!(output, Delivery::Uncertain { .. }));
    assert_eq!(
        ledger.lock().await.read_for_delivery("terminal"),
        ComposerRead::Blocked(BlockReason::Gap)
    );
    Ok(())
}

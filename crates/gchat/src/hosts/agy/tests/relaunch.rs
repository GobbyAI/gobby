use super::{Fixture, Frames, record, request, run_turn};
use crate::ws_heartbeat::ChatRuntime;
use crate::ws_turn::{TurnEnd, TurnHost, TurnRequest};
use anyhow::{Context, Result};
use gobby_core::child::fake::Record;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const FIRST_TURN: &str = concat!(
    "launch 1\n",
    "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"first prompt\"}}\n",
    "stdout {\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"provider-id\"}}\n",
);
const STALE_RESULT: &str = concat!(
    "stdout {\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"stale-id\",\"response\":\"stale response\"}}\n",
    "write stale-ready yes\n",
);
const REPLACEMENT_TURN: &str = concat!(
    "read-stdin\nexit 0\n",
    "launch 2\n",
    "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"replacement prompt\"}}\n",
    "stdout {\"event\":\"step_update\",\"step_update\":{\"conversation_id\":\"provider-id\",\"step_index\":1,\"state\":\"ACTIVE\",\"step_type\":\"agent_response\",\"text_delta\":\"fresh response\"}}\n",
    "stdout {\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"provider-id\",\"response\":\"fresh response\"}}\n",
    "sleep 60000\nexit 0\n",
);

#[tokio::test]
async fn agy_relaunches_within_the_turn_when_prepare_finds_stale_stdout() -> Result<()> {
    let fixture = Fixture::new(&[FIRST_TURN, STALE_RESULT, REPLACEMENT_TURN].concat())?;
    observe_replacement_order(&fixture)?;
    assert_relaunch(&fixture, Some(&fixture.cwd.join("stale-ready")), None).await?;

    assert_original_retired(&fixture).await?;
    let replacement = record(&fixture.records, 2).await?;
    assert!(has_arg(&replacement, "--conversation", "provider-id"));
    assert!(Record::read(&fixture.records, 3).is_none());
    Ok(())
}

#[tokio::test]
async fn agy_relaunches_with_the_registry_model_and_confirmed_conversation() -> Result<()> {
    let fixture = Fixture::new(&[FIRST_TURN, REPLACEMENT_TURN].concat())?;
    observe_replacement_order(&fixture)?;
    assert_relaunch(&fixture, None, Some("replacement-model")).await?;

    assert_original_retired(&fixture).await?;
    let original = record(&fixture.records, 1).await?;
    let replacement = record(&fixture.records, 2).await?;
    assert!(has_arg(&original, "--model", "original-model"));
    assert!(has_arg(&replacement, "--model", "replacement-model"));
    assert!(has_arg(&replacement, "--conversation", "provider-id"));
    assert!(Record::read(&fixture.records, 3).is_none());
    Ok(())
}

fn has_arg(record: &Record, flag: &str, value: &str) -> bool {
    record.argv.windows(2).any(|args| args == [flag, value])
}

fn observe_replacement_order(fixture: &Fixture) -> Result<()> {
    fs::copy(&fixture.executable, fixture.records.join("driver"))?;
    fs::write(
        &fixture.executable,
        concat!(
            "#!/bin/sh\n",
            "if [ -f original-pid ]; then\n",
            "  IFS= read -r prior < original-pid || exit 125\n",
            "  if kill -0 \"$prior\" 2>/dev/null; then exit 125; fi\n",
            "  printf yes > original-exited-before-replacement\n",
            "else\n",
            "  printf '%s\\n' \"$$\" > original-pid\n",
            "fi\n",
            "exec \"${0%/*}/driver\" \"$@\"\n",
        ),
    )?;
    Ok(())
}

async fn assert_original_retired(fixture: &Fixture) -> Result<()> {
    let original = record(&fixture.records, 1).await?;
    assert_eq!(
        original.stdin.as_deref(),
        Some(b"".as_slice()),
        "the old child received a second prompt"
    );
    assert_eq!(
        fs::read(fixture.cwd.join("original-exited-before-replacement"))?,
        b"yes"
    );
    Ok(())
}

async fn assert_relaunch(
    fixture: &Fixture,
    stale_ready: Option<&Path>,
    replacement_model: Option<&str>,
) -> Result<()> {
    let mut first = request();
    first.content = "first prompt".into();
    first.model = replacement_model.map(|_| "original-model".into());
    let target = first.target.clone();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&target)?);
    let mut replacement = fixture.launch();
    replacement.agy_hook_proof = Some(fixture.proof(&target)?);
    let ports = fixture.ports(&target, [launch, replacement]);
    let registry = fixture.registry(ports.clone());
    let hosts: Arc<dyn TurnHost> = registry.clone();
    let runtime = ChatRuntime::default().with_turn_host(hosts.clone());
    let original_output = Arc::new(Frames::default());
    run_turn(&runtime, &hosts, first, original_output.clone()).await?;
    let confirmed = original_output
        .values
        .lock()
        .unwrap()
        .iter()
        .find(|frame| frame["type"] == "chat_stream" && frame["done"] == true)
        .and_then(|frame| frame["sdk_session_id"].as_str().map(str::to_owned));
    assert_eq!(confirmed.as_deref(), Some("provider-id"));
    *ports.confirmed.lock().unwrap() = confirmed;

    if let Some(marker) = stale_ready {
        wait_for_marker(marker).await?;
    }
    if let Some(model) = replacement_model {
        registry
            .switch_model(&target, model)
            .await
            .map_err(anyhow::Error::msg)?;
    }

    let second = TurnRequest {
        request_id: "replacement".into(),
        content: "replacement prompt".into(),
        ..request()
    };
    let output = Arc::new(Frames::default());
    run_turn(&runtime, &hosts, second, output.clone()).await?;
    {
        let frames = output.values.lock().unwrap();
        let streamed = frames
            .iter()
            .filter(|frame| frame["type"] == "chat_stream")
            .collect::<Vec<_>>();
        assert_eq!(streamed.len(), 2, "one fresh delta and one terminal result");
        assert_eq!(streamed[0]["content"], "fresh response");
        assert_eq!(streamed[1]["done"], true);
        assert_eq!(streamed[1]["request_id"], "replacement");
        assert_eq!(streamed[1]["sdk_session_id"], "provider-id");
    }
    hosts
        .end(&target, TurnEnd::Stop)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

pub(super) async fn wait_for_marker(marker: &Path) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut interval = tokio::time::interval(Duration::from_millis(10));
        while !marker.is_file() {
            interval.tick().await;
        }
    })
    .await
    .with_context(|| format!("AGY fixture marker missing: {}", marker.display()))
}

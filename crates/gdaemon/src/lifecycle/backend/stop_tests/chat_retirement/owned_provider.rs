use std::path::PathBuf;
use tokio::time::Instant;

use gobby_chat::hosts::launch::{LaunchHistory, ProviderLaunch, SandboxPolicy, SandboxSnapshot};
use gobby_chat::hosts::{AcpProviderConfig, ConfiguredAcpHost};
use gobby_chat::ws_config::ChatMode;
use gobby_core::acp::SupervisorCommand;
use gobby_core::process_identity::table::is_alive;

use super::*;

const PEER: &str = r#"
set -eu
trap '' TERM
sleep 60 </dev/null >/dev/null 2>&1 &
printf '%s %s\n' "$$" "$!" > peer-pids
while IFS= read -r frame; do
    id=$(printf '%s\n' "$frame" | sed -n 's/.*"id":[[:space:]]*\([0-9][0-9]*\).*/\1/p')
    case "$frame" in
        *'"method":"initialize"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n' "$id" ;;
        *'"method":"session/new"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"local-acp"}}\n' "$id" ;;
    esac
done
wait
"#;

async fn launch(home: &Path) -> Result<(Arc<ConfiguredAcpHost>, TurnIdentity)> {
    let script = home.join("peer.sh");
    std::fs::write(&script, PEER)?;
    let supervisor =
        std::env::var_os("GOBBY_TEST_ACP_SUPERVISOR").context("nextest ACP supervisor fixture")?;
    let host = Arc::new(
        ConfiguredAcpHost::new(AcpProviderConfig {
            name: "grok".into(),
            display_name: "local retirement peer".into(),
            executable: PathBuf::from("/bin/sh"),
            args: vec![script.into_os_string(), "acp".into()],
            environment: [("PATH".into(), "/bin:/usr/bin".into())].into(),
            supervisor: SupervisorCommand {
                executable: supervisor.into(),
                dispatch_arg: "--acp-supervisor".into(),
            },
            sandbox_prepare: None,
            supports_cached_auth: false,
        })
        .map_err(anyhow::Error::msg)?,
    );
    let target = TurnIdentity {
        conversation_id: CONVERSATION.into(),
        project_id: PROJECT.into(),
        session_id: SESSION.into(),
    };
    let request = TurnRequest {
        target: target.clone(),
        request_id: "owned-provider".into(),
        message_id: None,
        provider: Some("grok".into()),
        model: Some("fixture".into()),
        content: "owned provider test".into(),
        content_blocks: Vec::new(),
        pending: None,
        live_config: None,
        injected_context: None,
    };
    host.start(
        &request,
        ProviderLaunch {
            cwd: home.canonicalize()?,
            workspace_generation: 0,
            model: request.model.clone(),
            reasoning_effort: None,
            permission_mode: ChatMode::Normal,
            sandbox: SandboxSnapshot {
                policy_hash: String::new(),
                policy: SandboxPolicy::Disabled,
            },
            daemon_port: 0,
            websocket_port: 0,
            provider_resume_id: None,
            session_ref: None,
            source_session_id: None,
            history: LaunchHistory::None,
            system_prompt_override: None,
            agy_hook_proof: None,
        },
    )
    .await
    .map_err(anyhow::Error::msg)?;
    Ok((host, target))
}

#[tokio::test]
async fn committed_stop_reaps_the_unresponsive_provider_group() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (host, target) = launch(home.path()).await?;
    let result = run_stop(home.path(), host.clone()).await;
    // On RED the serving owner leaves the provider running. Reap through its owner.
    host.stop(&target).await.map_err(anyhow::Error::msg)?;
    result
}

fn peer_group(home: &Path) -> Result<(libc::pid_t, [libc::pid_t; 2])> {
    let pids = std::fs::read_to_string(home.join("peer-pids"))?
        .split_whitespace()
        .map(str::parse::<libc::pid_t>)
        .collect::<Result<Vec<_>, _>>()?;
    let [leader, descendant] = pids[..] else {
        anyhow::bail!("expected the ACP peer and descendant PIDs")
    };
    ensure!(leader > 1 && descendant > 1 && leader != descendant);
    // SAFETY: these are the running fixture's positive PIDs. getpgid only observes them.
    let (group, descendant_group) = unsafe { (libc::getpgid(leader), libc::getpgid(descendant)) };
    ensure!(
        group > 1 && group == descendant_group,
        "expected one owned group"
    );
    Ok((group, [leader, descendant]))
}

fn assert_group_gone(group: libc::pid_t, pids: [libc::pid_t; 2]) -> Result<()> {
    for pid in pids {
        // SAFETY: getpgid only checks the recorded fixture PID and never signals it.
        let current_group = unsafe { libc::getpgid(pid) };
        ensure!(
            current_group != group || !is_alive(u32::try_from(pid)?),
            "provider group member {pid} survived serving retirement"
        );
    }
    Ok(())
}

async fn run_stop(home: &Path, host: Arc<ConfiguredAcpHost>) -> Result<()> {
    let (group, pids) = peer_group(home)?;

    let supervisor = BackendSupervisor::with_runner(
        None,
        claim(home),
        BackendConfig::from_command_json(home, None)?,
        RunnerMode::Rust,
    )
    .without_child();
    let mut status = supervisor.subscribe();
    let control = supervisor.stop_control();
    let probe = Arc::new(ChatProbe {
        provider: Some(host),
        ..ChatProbe::probe(control.clone())
    });
    let (_shutdown, stopped) = watch::channel(false);
    let serving = serve(supervisor, home, probe.runtime(), stopped);
    let operator = async {
        status
            .wait_for(|status| matches!(status, BackendStatus::Stopped))
            .await?;
        commit(&control, http_stop());
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(WAIT, async { tokio::try_join!(serving, operator) }).await??;
    assert_group_gone(group, pids)?;
    probe.assert_committed_end();
    Ok(())
}

#[tokio::test]
async fn serving_cutoff_blocks_chat_readmission_until_the_owned_group_is_confirmed() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (host, target) = launch(home.path()).await?;
    let (group, pids) = peer_group(home.path())?;
    let mut supervisor = BackendSupervisor::with_runner(
        None,
        claim(home.path()),
        BackendConfig::from_command_json(home.path(), None)?,
        RunnerMode::Rust,
    )
    .without_child();
    let ready = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let probe = Arc::new(ChatProbe {
        provider: Some(host.clone()),
        acp_receipt_gate: Some((ready.clone(), release.clone())),
        ..ChatProbe::probe(supervisor.stop_control())
    });
    let runtime = probe.runtime();
    supervisor.bind_chat(runtime.clone(), None);
    supervisor.start_serving_chat();
    let now = Instant::now();
    let budget = StopBudget {
        teardown: now + crate::lifecycle::stop::budget::TEARDOWN + Duration::from_millis(150),
        ..StopBudget::starting(now)
    };
    let outcome = async {
        tokio::time::timeout(
            Duration::from_secs(3),
            supervisor.retire_serving_chat(Some(budget), false),
        )
        .await
        .context("serving shutdown waited past its deadline for a provider receipt")?;
        supervisor.finish_serving_chat().await;
        supervisor.start_serving_chat();
        ensure!(
            runtime.intake_is_closed(),
            "Chat reopened without a receipt"
        );
        tokio::time::timeout(WAIT, ready.notified()).await?;
        assert_group_gone(group, pids)?;
        release.notify_one();
        tokio::time::timeout(WAIT, async {
            while runtime.intake_is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .context("Chat stayed closed after the owned group was confirmed")?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    drop(supervisor);
    host.stop(&target).await.map_err(anyhow::Error::msg)?;
    outcome
}

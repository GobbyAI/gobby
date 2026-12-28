use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gobby_core::acp::{
    AcpCallbacks, AcpClient, AcpEvent, AcpLaunchOptions, PreToolCallback, PromptInput,
    SupervisorCommand,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::permission_reply;
use crate::turn_hooks::ToolInput;

mod stop;

const PEER: &str = include_str!("permission_peer.sh");
const TIMEOUT: Duration = Duration::from_secs(10);

pub(in crate::hosts) struct Scratch(pub(in crate::hosts) PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn hook_approved_identical_input_selects_one_permission() {
    let outcome = permission_outcome(false).await;
    assert_eq!(outcome, json!({"outcome":"selected", "optionId":"once"}));
}

#[tokio::test]
async fn hook_replaced_input_is_refused_over_acp() {
    let outcome = permission_outcome(true).await;
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}

async fn permission_outcome(replace: bool) -> Value {
    let calls = Arc::new(AtomicUsize::new(0));
    let recorded = calls.clone();
    let callback: PreToolCallback = Arc::new(move |request| {
        assert_eq!(request.tool_use_id.as_deref(), Some("read-1"));
        assert_eq!(request.tool_input, json!({"path":"original.txt"}));
        assert!(request.permission.is_some());
        recorded.fetch_add(1, Ordering::Relaxed);
        let input = if replace {
            ToolInput::Replaced(json!({"path":"changed.txt"}))
        } else {
            ToolInput::Unchanged(request.tool_input)
        };
        Box::pin(async move { Ok(Some(permission_reply(input))) })
    });
    let outcome = permission_exchange(callback, true, TIMEOUT).await;
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    outcome
}

pub(in crate::hosts) async fn permission_exchange(
    callback: PreToolCallback,
    offer_once: bool,
    prompt_timeout: Duration,
) -> Value {
    permission_exchanges(callback, offer_once, prompt_timeout, 1, async {})
        .await
        .pop()
        .expect("one permission outcome")
}

pub(in crate::hosts) async fn permission_exchanges(
    callback: PreToolCallback,
    offer_once: bool,
    prompt_timeout: Duration,
    prompt_count: usize,
    after_first: impl Future<Output = ()>,
) -> Vec<Value> {
    let fixture = Scratch(std::env::temp_dir().join(format!("gchat-acp-{}", Uuid::new_v4())));
    fs::create_dir(&fixture.0).expect("create isolated ACP fixture");
    let cwd = fixture.0.canonicalize().expect("canonical fixture root");
    let peer = cwd.join("peer.sh");
    let response = cwd.join("permission.json");
    fs::write(&peer, PEER).expect("write fake provider script");
    let options = peer_options(
        cwd,
        vec![
            peer.into_os_string(),
            response.clone().into_os_string(),
            if offer_once { "once" } else { "always" }.into(),
        ],
        prompt_timeout,
    );
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .expect("initialize local ACP peer");
    prompt(&mut client, callback.clone()).await;
    after_first.await;
    for _ in 1..prompt_count {
        prompt(&mut client, callback.clone()).await;
    }
    client
        .create_session(None)
        .await
        .expect("flush all permission responses through the peer");
    client.stop().await;
    let replies = fs::read_to_string(response).expect("captured permission replies");
    let replies: Vec<Value> = replies
        .lines()
        .map(|reply| serde_json::from_str(reply).expect("valid ACP permission JSON"))
        .collect();
    assert_eq!(replies.len(), prompt_count, "one wire response per prompt");
    replies
        .into_iter()
        .enumerate()
        .map(|(index, reply)| {
            assert_eq!(reply["id"], 401 + index);
            reply["result"]["outcome"].clone()
        })
        .collect()
}

fn peer_options(cwd: PathBuf, args: Vec<OsString>, prompt_timeout: Duration) -> AcpLaunchOptions {
    let supervisor = std::env::var_os("GOBBY_TEST_ACP_SUPERVISOR")
        .expect("nextest gcore-child-fixtures must provide the ACP supervisor");
    AcpLaunchOptions {
        cli_name: "grok".into(),
        display_name: "Grok fixture".into(),
        cli_path: Some(PathBuf::from("/bin/sh")),
        base_args: args,
        extra_args: Vec::new(),
        base_env: [
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
            (OsString::from("HOME"), cwd.clone().into_os_string()),
        ]
        .into(),
        env_overrides: Default::default(),
        required_env: Default::default(),
        cwd: cwd.clone(),
        roots: vec![cwd],
        additional_directories: Vec::new(),
        session_id: None,
        request_timeout: TIMEOUT,
        prompt_timeout: Some(prompt_timeout),
        protocol_version: 1,
        auto_session: true,
        supports_cached_auth: false,
        model: None,
        reasoning_effort: None,
        purpose: "host-permission-test".into(),
        sandbox: None,
        supervisor: SupervisorCommand {
            executable: PathBuf::from(supervisor),
            dispatch_arg: "--acp-supervisor".into(),
        },
    }
}

async fn prompt(client: &mut AcpClient, callback: PreToolCallback) {
    let mut prompt = client
        .send_with_scoped_permissions(PromptInput::Text("read".into()), callback)
        .await
        .expect("send local prompt");
    tokio::time::timeout(TIMEOUT, async {
        while let Some(event) = prompt.next().await {
            if matches!(
                event.expect("read ACP fixture event"),
                AcpEvent::Result { .. }
            ) {
                return;
            }
        }
        panic!("the local peer ended before prompt completion");
    })
    .await
    .expect("prompt should complete after the permission response");
}

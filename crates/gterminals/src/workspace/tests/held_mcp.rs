use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use gobby_core::admission::Caller;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use uuid::Uuid;

use crate::leases::Registry;
use crate::repository::Terminal;
use crate::workspace::mcp::{WorkspaceMcp, WorkspaceMcpActor, WorkspaceMcpScope};
use crate::workspace::pane_io::{PaneCapture, PaneCaptureError, PaneSnapshot};
use crate::workspace::ws::{
    WorkspaceOpError, WorkspaceOpService, WorkspaceOperation, WorkspaceOps,
};
use crate::write::verified_submit::{ComposerProbe, ComposerState};
use crate::write::{Coordinator, Delivery, Kind, Runtime, Runtimes, Step, WriteFailure};

use super::{FIRST, LOCAL_MACHINE, PROJECT, fixture::Fixture};

const SESSION: &str = "fixture-session";
const TERMINAL: &str = "a3110000-0000-4000-8000-000000000016";
const TEXT: &str = "fixture command";

struct NoRows;

impl WorkspaceOpService for NoRows {
    fn execute<'a>(
        &'a self,
        _caller: &'a Caller,
        _operation: WorkspaceOperation,
    ) -> BoxFut<'a, Result<Value, WorkspaceOpError>> {
        Box::pin(async { Err(WorkspaceOpError::unavailable()) })
    }
}

#[derive(Default)]
struct Host {
    capture_pause: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,

    deliveries: Mutex<VecDeque<Delivery>>,
    writes: Mutex<Vec<Step>>,
    probes: Mutex<Vec<(Uuid, usize)>>,
    captures: Mutex<Vec<(Uuid, i64)>>,
}

impl Runtime for Host {
    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFut<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            assert_eq!(terminal.id.to_string(), TERMINAL);
            self.writes.lock().unwrap().push(step.clone());
            Ok(self
                .deliveries
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Delivery::Delivered))
        })
    }
}

impl ComposerProbe for Host {
    fn read<'a>(&'a self, terminal: &'a Terminal) -> BoxFut<'a, ComposerState> {
        Box::pin(async move {
            let writes = self.writes.lock().unwrap().len();
            self.probes.lock().unwrap().push((terminal.id, writes));
            ComposerState::Empty
        })
    }
}

impl PaneCapture for Host {
    async fn capture(&self, terminal: Uuid, lines: i64) -> Result<PaneSnapshot, PaneCaptureError> {
        self.captures.lock().unwrap().push((terminal, lines));
        let pause = self.capture_pause.lock().unwrap().take();
        if let Some((started, resume)) = pause {
            started.send(()).unwrap();
            resume.await.unwrap();
        }

        Ok(PaneSnapshot {
            text: "fixture ready".into(),
            truncated: false,
            dropped_bytes: None,
            total_bytes: None,
        })
    }
}

fn admits<'a>(scope: &'a WorkspaceMcpScope, terminal: &'a Terminal) -> BoxFut<'a, bool> {
    Box::pin(async move {
        matches!(&scope.actor, WorkspaceMcpActor::Session(id) if id == SESSION)
            && terminal.project_id.to_string() == PROJECT
    })
}

fn registry(ops: WorkspaceOps) -> ToolRegistry {
    ToolRegistry::new(vec![Box::new(WorkspaceMcp::new(Some(Arc::new(ops))))]).unwrap()
}

async fn bound() -> anyhow::Result<(Fixture, Arc<Host>, ToolRegistry)> {
    let fixture = Fixture::new().await?;
    fixture
        .seed(
            "UPDATE terminals SET state = 'live', host_epoch = 'workspace-held-fixture',
                 locator = jsonb_build_object('host_terminal_id', id::text),
                 locator_key = 'native:workspace-held-fixture:' || id::text
             WHERE id = 'a3110000-0000-4000-8000-000000000016'::uuid",
        )
        .await?;
    let host = Arc::new(Host::default());
    let (leases, _events) = Registry::new(16);
    let coordinator = Arc::new(Coordinator::new(
        Arc::clone(&fixture.pool),
        Arc::new(leases),
        Runtimes {
            native: Some(host.clone()),
        },
    ));
    let ops = WorkspaceOps::new(Arc::new(NoRows)).with_pane_io(
        Arc::clone(&fixture.pool),
        LOCAL_MACHINE.parse()?,
        host.clone(),
        coordinator,
        host.clone(),
        admits,
    );
    Ok((fixture, host, registry(ops)))
}

fn session(id: &str) -> ToolContext {
    ToolContext {
        caller: Some(ToolCaller::Session {
            session_id: id.into(),
            user_id: Some("fixture-user".into()),
            project_id: PROJECT.into(),
        }),
        session_id: Some(id.into()),
        ..ToolContext::default()
    }
}

async fn call(tools: &ToolRegistry, tool: &str, caller: ToolContext, args: Value) -> Value {
    tools
        .call("gobby-workspaces", tool, caller, args)
        .await
        .unwrap()
}

fn step(kind: Kind, payload: &str, submit: bool) -> Step {
    Step {
        kind,
        payload: payload.into(),
        submit,
    }
}

#[tokio::test]
async fn held_mcp_routes_admitted_pane_effects() -> anyhow::Result<()> {
    let (_fixture, host, tools) = bound().await?;
    let reply = call(
        &tools,
        "send_text",
        session(SESSION),
        json!({"pane":FIRST,"text":TEXT,"submit":true,"idempotency_key":"verified"}),
    )
    .await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["idempotency_key"], "verified");
    assert_eq!(reply["indeterminate"], false);
    assert_eq!(
        *host.writes.lock().unwrap(),
        [
            step(Kind::Text, &format!("{TEXT}\n"), false),
            step(Kind::Key, "enter", false)
        ]
    );
    let terminal = TERMINAL.parse::<Uuid>()?;
    let probes = host.probes.lock().unwrap();
    let (before, after_enter) = probes.split_first().expect("probe before staging text");
    assert_eq!(*before, (terminal, 0));
    assert!(!after_enter.is_empty(), "probe after Enter");
    assert!(after_enter.iter().all(|check| *check == (terminal, 2)));

    Ok(())
}

#[tokio::test]
async fn held_mcp_keys_keep_literal_named_and_retry_semantics() -> anyhow::Result<()> {
    let (_fixture, host, tools) = bound().await?;
    host.deliveries
        .lock()
        .unwrap()
        .push_back(Delivery::Uncertain {
            detail: "private host detail".into(),
        });
    let literal = json!({"pane":FIRST,"keys":"fixture command\n\n","idempotency_key":"retry"});
    for _ in 0..2 {
        let reply = call(&tools, "send_pane_keys", session(SESSION), literal.clone()).await;
        assert_eq!(reply["success"], true, "{reply}");
        assert_eq!(reply["indeterminate"], true);
        assert_eq!(reply["idempotency_key"], "retry");
        assert!(!reply.to_string().contains("private host detail"));
    }
    let conflict = call(
        &tools,
        "send_text",
        session(SESSION),
        json!({"pane":FIRST,"text":"different text","idempotency_key":"retry"}),
    )
    .await;
    assert_eq!(conflict["code"], "invalid_op", "{conflict}");
    let unsupported = call(
        &tools,
        "send_pane_keys",
        session(SESSION),
        json!({"pane":FIRST,"keys":"unsupported","literal":false}),
    )
    .await;
    assert_eq!(
        unsupported,
        json!({"success":false,"code":"invalid_op","error":"Unsupported named key for managed terminal: unsupported"})
    );

    let named = call(
        &tools,
        "send_pane_keys",
        session(SESSION),
        json!({"pane":FIRST,"keys":"CTRL_C","literal":false,"idempotency_key":""}),
    )
    .await;
    assert_eq!(named["success"], true, "{named}");
    assert_eq!(named["indeterminate"], false);
    let key = named["idempotency_key"].as_str().unwrap();
    assert_eq!(key.len(), 32);
    assert!(key.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(
        *host.writes.lock().unwrap(),
        [
            step(Kind::Text, TEXT, true),
            step(Kind::Key, "ctrl_c", false)
        ]
    );
    assert!(host.probes.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn held_mcp_wait_returns_capture_or_immediate_timeout() -> anyhow::Result<()> {
    let (_fixture, host, tools) = bound().await?;
    for (pattern, reason) in [("ready$", "matched"), ("absent$", "timeout")] {
        let reply = call(
            &tools,
            "wait_for_pane_output",
            session(SESSION),
            json!({"pane":FIRST,"node":LOCAL_MACHINE,"pattern":pattern,"timeout_seconds":-1.0}),
        )
        .await;
        assert_eq!(reply["success"], true, "{reply}");
        assert_eq!(reply["reason"], reason);
        assert_eq!(reply["matched"], reason == "matched");
        assert_eq!(reply["snapshot"]["text"], "fixture ready");
    }
    let terminal = TERMINAL.parse::<Uuid>()?;
    assert_eq!(*host.captures.lock().unwrap(), [(terminal, 200); 2]);
    assert!(host.writes.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn held_mcp_refuses_unbound_and_unverified_callers() -> anyhow::Result<()> {
    let (_fixture, host, bound) = bound().await?;
    let unbound = registry(WorkspaceOps::new(Arc::new(NoRows)));
    let mut mismatched = session(SESSION);
    mismatched.session_id = Some("other-session".into());
    let agent = ToolContext {
        caller: Some(ToolCaller::Agent {
            session_id: SESSION.into(),
            user_id: Some("fixture-user".into()),
            project_id: PROJECT.into(),
            agent_run_id: None,
        }),
        session_id: Some(SESSION.into()),
        ..ToolContext::default()
    };
    for (tool, args) in [
        ("send_text", json!({"pane":FIRST,"text":TEXT})),
        (
            "send_pane_keys",
            json!({"pane":FIRST,"keys":"enter","literal":false}),
        ),
        (
            "wait_for_pane_output",
            json!({"pane":FIRST,"pattern":"ready"}),
        ),
    ] {
        let unavailable = call(&unbound, tool, session(SESSION), args.clone()).await;
        assert_eq!(
            unavailable,
            json!({"success":false,"code":"terminal_failed","error":"Workspace ops are not configured"})
        );
        for caller in [ToolContext::default(), mismatched.clone(), agent.clone()] {
            let denied = call(&bound, tool, caller, args.clone()).await;
            assert_eq!(denied["code"], "forbidden", "{tool}: {denied}");
        }
    }
    assert!(host.captures.lock().unwrap().is_empty());
    assert!(host.probes.lock().unwrap().is_empty());
    assert!(host.writes.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn held_mcp_checks_terminal_admission_before_host_io() -> anyhow::Result<()> {
    let (_fixture, host, tools) = bound().await?;
    let reply = call(
        &tools,
        "send_text",
        session("other-session"),
        json!({"pane":FIRST,"text":TEXT,"submit":true}),
    )
    .await;
    assert_eq!(reply["code"], "forbidden", "{reply}");
    let unknown_node = call(
        &tools,
        "send_text",
        session(SESSION),
        json!({"pane":FIRST,"node":"unknown-fixture-node","text":TEXT,"submit":true}),
    )
    .await;
    assert_eq!(unknown_node["code"], "not_found", "{unknown_node}");

    assert!(host.writes.lock().unwrap().is_empty());
    assert!(host.probes.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn held_mcp_discards_matching_output_after_binding_changes() -> anyhow::Result<()> {
    let (fixture, host, tools) = bound().await?;
    let (started, capture_started) = oneshot::channel();
    let (resume, capture_resume) = oneshot::channel();
    *host.capture_pause.lock().unwrap() = Some((started, capture_resume));
    let change_binding = async {
        tokio::time::timeout(std::time::Duration::from_secs(5), capture_started).await??;
        fixture
            .seed(
                "UPDATE terminals SET attempt_generation = attempt_generation + 1
             WHERE id = 'a3110000-0000-4000-8000-000000000016'::uuid",
            )
            .await?;
        resume
            .send(())
            .map_err(|()| anyhow::anyhow!("capture ended before resuming"))
    };
    let (reply, changed) = tokio::join!(
        call(
            &tools,
            "wait_for_pane_output",
            session(SESSION),
            json!({
                "pane": FIRST, "pattern": "ready$", "timeout_seconds": 0.0,
            })
        ),
        change_binding,
    );
    changed?;
    assert_eq!(
        reply,
        json!({"success":true,"matched":false,"reason":"pane_lost","snapshot":null})
    );
    assert_eq!(
        *host.captures.lock().unwrap(),
        [(TERMINAL.parse::<Uuid>()?, 200)]
    );
    Ok(())
}

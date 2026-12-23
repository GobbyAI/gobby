//! Where completion records a gateway step completion: only when the after phase answered
//! before the reply was prepared.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::admission::Caller;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_ingress::pending_tool_context::{ContextScope, PendingToolContexts};
use gobby_workflows::event::SessionSource;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use super::*;
use crate::lifecycle::worker_exchange::{ExchangeDriver, Retire};
use crate::lifecycle::worker_handshake::{ChannelError, WorkerSession};
use crate::mcp::authority::{DaemonOwnedAuthority, EffectAuthority};
use crate::mcp::dispatch::DirectCompletionTarget;
use crate::mcp::request_budget::RequestBudget;

const SESSION: &str = "11111111-2222-4333-8444-555555555501";
const PROJECT: &str = "11111111-2222-4333-8444-555555555502";
const CALL_ID: &str = "11111111-2222-4333-8444-555555555503";

/// A worker that answers every after phase with a recorded step completion, `delay` after
/// the request, and counts the requests.
struct LateWorker {
    delay: Duration,
    requests: mpsc::UnboundedSender<()>,
}

impl WorkerChannel for LateWorker {
    async fn exchange(&mut self, request: &[u8], _limit: usize) -> Result<Vec<u8>, ChannelError> {
        let frame: Value = serde_json::from_slice(request).map_err(|_| ChannelError)?;
        let _ = self.requests.send(());
        tokio::time::sleep(self.delay).await;
        serde_json::to_vec(&json!({
            "protocol_version": frame["protocol_version"],
            "generation": frame["generation"],
            "operation_id": frame["operation_id"],
            "result": {"after_ran": true, "tracked": false, "direct_completion": true},
        }))
        .map_err(|_| ChannelError)
    }
}

fn scope() -> ContextScope {
    ContextScope {
        machine: Uuid::from_u128(1),
        project: Uuid::parse_str(PROJECT).expect("the fixture project"),
        session: Uuid::parse_str(SESSION).expect("the fixture session"),
        source: SessionSource::Claude,
    }
}

fn call() -> CanonicalCall {
    CanonicalCall {
        server: "fixture".into(),
        tool: "note".into(),
        arguments: Map::from_iter([("label".into(), json!("after"))]),
    }
}

/// The caller's call as its provider after-tool reports it.
fn provider_data() -> Map<String, Value> {
    let call = call();
    Map::from_iter([
        ("tool_name".into(), json!("mcp__gobby__call_tool")),
        (
            "tool_input".into(),
            json!({"server_name": call.server, "tool_name": call.tool, "arguments": call.arguments}),
        ),
    ])
}

/// Completes one enforced call whose after phase answers `delay` after it starts, with a
/// request budget when `budget` is set. Answers how many after phases reached the worker.
async fn complete(store: &Arc<PendingToolContexts>, delay: Duration, budget: bool) -> usize {
    let (requests, mut seen) = mpsc::unbounded_channel();
    let (retire, _retired) = mpsc::unbounded_channel::<Retire>();
    let session = WorkerSession::new(7).expect("a nonzero generation");
    let (_driver, client) = ExchangeDriver::spawn(LateWorker { delay, requests }, session, retire);
    let (_current, worker) = watch::channel(Some(client));
    let pool = Pool::build(
        "postgresql://unused@127.0.0.1:1/unused",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-completion-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("an unconnected pool");
    let completion = Completion::new(WorkerHandle::new(worker), Arc::new(pool));

    let mut context = CallContext::new(SESSION, Some(PROJECT.to_owned()));
    if budget {
        let started = RequestBudget::new(CALL_ID, tokio::time::Instant::now(), true, "f", "t")
            .expect("an ordinary budget");
        context.request_budget = Some(Arc::new(started));
    }
    context.offer_direct_completion(DirectCompletionTarget::new(
        Arc::clone(store),
        scope(),
        provider_data(),
    ));
    let authority = EffectAuthority::daemon_owned(
        DaemonOwnedAuthority::from_caller(&Caller::daemon_owned(None, None, None))
            .expect("a daemon-owned caller has authority"),
    );
    let scope = AuthorizedScope::new(
        authority,
        Some(SESSION.into()),
        Some(PROJECT.into()),
        Some(PROJECT.into()),
    );
    let call = call();
    let result = completion
        .complete(CompletionInput {
            served: Served::Mcp,
            context: &context,
            caller: &call,
            fin: &call,
            scope: &scope,
            dispatched_pair: DispatchedPair {
                session_id: Some(SESSION),
                project_id: Some(PROJECT),
            },
            dispatched: true,
            enforce: true,
            offload: false,
            cli_internal: false,
            intent: None,
            result: json!({"ok": true}),
            form: ResultForm::Plain,
        })
        .await;
    assert_eq!(result, json!({"ok": true}), "the result stands");
    let mut count = 0;
    while seen.try_recv().is_ok() {
        count += 1;
    }
    count
}

/// W1: with no request budget the after phase answers first, and its completion is recorded
/// before the reply.
#[tokio::test(start_paused = true)]
async fn a_completion_before_the_reply_marks_the_call() {
    let store = Arc::new(PendingToolContexts::default());
    assert_eq!(complete(&store, Duration::ZERO, false).await, 1);
    assert!(
        store.consume_direct_completion(scope(), &provider_data()),
        "the provider after-tool is the duplicate"
    );
}

/// r-budget (P4): the reply is prepared at the budget's deadline, before the after phase
/// answers; its late completion is never recorded, so the provider after-tool and a later
/// identical one complete the step.
#[tokio::test(start_paused = true)]
async fn a_completion_after_the_reply_is_prepared_marks_nothing() {
    let store = Arc::new(PendingToolContexts::default());
    assert_eq!(complete(&store, Duration::from_secs(26), true).await, 1);
    assert!(
        !store.consume_direct_completion(scope(), &provider_data()),
        "no mark follows a reply that left first"
    );
    assert_eq!(complete(&store, Duration::from_secs(26), true).await, 1);
    assert!(!store.consume_direct_completion(scope(), &provider_data()));
}

/// The same budget with an after phase that answers before the reply is prepared records the
/// completion, so the deadline row above fails only on ordering.
#[tokio::test(start_paused = true)]
async fn a_budgeted_completion_that_answers_in_time_marks_the_call() {
    let store = Arc::new(PendingToolContexts::default());
    assert_eq!(complete(&store, Duration::from_secs(1), true).await, 1);
    assert!(store.consume_direct_completion(scope(), &provider_data()));
}

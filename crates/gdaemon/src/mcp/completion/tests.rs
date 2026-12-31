//! Where completion records a gateway step completion: only when the after phase answered
//! before the reply was prepared.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use gobby_core::admission::Caller;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_ingress::pending_tool_context::{ContextScope, PendingToolContexts};
use gobby_workflows::event::SessionSource;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use uuid::Uuid;

use super::native_after::{AfterOrigin, NativeAfter};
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
async fn complete(
    store: &Arc<PendingToolContexts>,
    delay: Duration,
    started_at: Option<Instant>,
    native_after: Option<ArmedNativeAfter>,
) -> usize {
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
    if let Some(started_at) = started_at {
        let started =
            RequestBudget::new(CALL_ID, started_at, true, "f", "t").expect("an ordinary budget");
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
            native_after,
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
    assert_eq!(complete(&store, Duration::ZERO, None, None).await, 1);
    assert!(
        store.consume_direct_completion(scope(), &provider_data()),
        "the provider after-tool is the duplicate"
    );
}

#[derive(Default)]
struct RecordingNativeArm(AtomicUsize);

impl NativeAfter for RecordingNativeArm {
    fn authorize<'a>(
        &'a self,
        _context: &'a CallContext,
        _scope: &'a AuthorizedScope,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<Option<AfterOrigin>, NativeAfterFailure>> {
        Box::pin(async {
            self.0.fetch_add(1, Ordering::Relaxed);
            let scope = scope();
            Ok(Some(AfterOrigin {
                machine: scope.machine,
                project: scope.project,
                session: scope.session,
                created_at: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
                agent_run_id: None,
                agent_matches: false,
            }))
        })
    }

    fn evaluate<'a>(
        &'a self,
        _origin: AfterOrigin,
        _input: &'a CompletionInput<'_>,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<NativeAfterOutcome, NativeAfterFailure>> {
        unreachable!("the fixture only arms the native call")
    }
}

#[tokio::test]
async fn native_mcp_arms_only_the_call_whose_arguments_were_approved() {
    // This records only Gobby's MCP admission. No provider or tool handler runs.
    let approved = call();
    let authority = EffectAuthority::daemon_owned(
        DaemonOwnedAuthority::from_caller(&Caller::daemon_owned(None, None, None))
            .expect("a daemon-owned caller has authority"),
    );
    let context =
        CallContext::new(SESSION, Some(PROJECT.to_owned())).with_authority(authority.clone());
    context
        .authorize_native_rewrite(
            &approved,
            AuthorizedScope::new(
                authority,
                Some(SESSION.into()),
                Some(PROJECT.into()),
                Some(PROJECT.into()),
            ),
        )
        .expect("authorize the fixture call");
    let finish = Finish {
        served: Served::Mcp,
        context: &context,
        caller: &approved,
        fin: &approved,
        dispatched_pair: DispatchedPair {
            session_id: Some(SESSION),
            project_id: Some(PROJECT),
        },
        enforce: true,
        offload: false,
        cli_internal: false,
        intent: None,
        form: ResultForm::Plain,
    };

    let driver = Arc::new(RecordingNativeArm::default());
    assert!(
        ArmedNativeAfter::arm_with(Some(driver.clone()), &finish)
            .await
            .expect("the approved call is admitted")
            .is_some()
    );
    assert_eq!(driver.0.load(Ordering::Relaxed), 1);

    let mut changed = approved.clone();
    changed.arguments.insert("label".into(), json!("different"));
    let altered = Finish {
        fin: &changed,
        ..finish
    };
    let error = ArmedNativeAfter::arm_with(Some(driver.clone()), &altered)
        .await
        .err()
        .expect("the altered call is refused before arming");
    assert_eq!(error["error_code"], DISPATCH_SCOPE_MISMATCH);
    assert_eq!(
        error["error"],
        "the call did not run; dispatch scope mismatch"
    );
    assert_eq!(driver.0.load(Ordering::Relaxed), 1);
}

/// r-budget (P4): the reply is prepared at the budget's deadline, before the after phase
/// answers; its late completion is never recorded, so the provider after-tool and a later
/// identical one complete the step.
#[tokio::test(start_paused = true)]
async fn a_completion_after_the_reply_is_prepared_marks_nothing() {
    let store = Arc::new(PendingToolContexts::default());
    assert_eq!(
        complete(&store, Duration::from_secs(26), Some(Instant::now()), None).await,
        1
    );
    assert!(
        !store.consume_direct_completion(scope(), &provider_data()),
        "no mark follows a reply that left first"
    );
    assert_eq!(
        complete(&store, Duration::from_secs(26), Some(Instant::now()), None).await,
        1
    );
    assert!(!store.consume_direct_completion(scope(), &provider_data()));
}

/// The same budget with an after phase that answers before the reply is prepared records the
/// completion, so the deadline row above fails only on ordering.
#[tokio::test(start_paused = true)]
async fn a_budgeted_completion_that_answers_in_time_marks_the_call() {
    let store = Arc::new(PendingToolContexts::default());
    assert_eq!(
        complete(&store, Duration::from_secs(1), Some(Instant::now()), None).await,
        1
    );
    assert!(store.consume_direct_completion(scope(), &provider_data()));
}

#[derive(Default)]
struct FailingNativeAfter(AtomicUsize);

impl NativeAfter for FailingNativeAfter {
    fn authorize<'a>(
        &'a self,
        _context: &'a CallContext,
        _scope: &'a AuthorizedScope,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<Option<AfterOrigin>, NativeAfterFailure>> {
        unreachable!("the fixture dispatch is already armed")
    }

    fn evaluate<'a>(
        &'a self,
        _origin: AfterOrigin,
        _input: &'a CompletionInput<'_>,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<NativeAfterOutcome, NativeAfterFailure>> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Err(NativeAfterFailure::Evaluation) })
    }
}

#[tokio::test(start_paused = true)]
async fn native_after_deadline_or_error_keeps_the_result_without_a_worker_or_mark() {
    let store = Arc::new(PendingToolContexts::default());
    for (started_at, evaluations) in [
        (Instant::now() - Duration::from_secs(31), 0),
        (Instant::now(), 1),
    ] {
        let driver = Arc::new(FailingNativeAfter::default());
        let scope = scope();
        let armed = ArmedNativeAfter::fixture(
            driver.clone(),
            AfterOrigin {
                session: scope.session,
                project: scope.project,
                machine: scope.machine,
                created_at: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
                agent_run_id: None,
                agent_matches: false,
            },
        );
        assert_eq!(
            complete(&store, Duration::ZERO, Some(started_at), Some(armed)).await,
            0
        );
        assert_eq!(driver.0.load(Ordering::Relaxed), evaluations);
        assert_eq!(store.direct_completion_count(scope), 0);
    }
}

/// A driver whose authorization refuses every scope as another caller's.
struct RefusingNativeAfter;

impl NativeAfter for RefusingNativeAfter {
    fn authorize<'a>(
        &'a self,
        _context: &'a CallContext,
        _scope: &'a AuthorizedScope,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<Option<AfterOrigin>, NativeAfterFailure>> {
        Box::pin(async { Err(NativeAfterFailure::Authority) })
    }

    fn evaluate<'a>(
        &'a self,
        _origin: AfterOrigin,
        _input: &'a CompletionInput<'_>,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<NativeAfterOutcome, NativeAfterFailure>> {
        unreachable!("a refused arm evaluates nothing")
    }
}

/// What arming the after phase answers for `call`, dispatched with `pair`, in a context that
/// carries a scope for [`SESSION`] and [`PROJECT`] when `scoped` is set.
async fn arm_refusal(scoped: bool, pair: DispatchedPair<'_>) -> Value {
    let call = call();
    let authority = EffectAuthority::daemon_owned(
        DaemonOwnedAuthority::from_caller(&Caller::daemon_owned(None, None, None))
            .expect("a daemon-owned caller has authority"),
    );
    let context =
        CallContext::new(SESSION, Some(PROJECT.to_owned())).with_authority(authority.clone());
    if scoped {
        context
            .authorize_native_rewrite(
                &call,
                AuthorizedScope::new(
                    authority,
                    Some(SESSION.into()),
                    Some(PROJECT.into()),
                    Some(PROJECT.into()),
                ),
            )
            .expect("the fixture scope is installed once");
    }
    let finish = Finish {
        served: Served::Mcp,
        context: &context,
        caller: &call,
        fin: &call,
        dispatched_pair: pair,
        enforce: true,
        offload: false,
        cli_internal: false,
        intent: None,
        form: ResultForm::Plain,
    };
    let driver: Arc<dyn NativeAfter> = Arc::new(RefusingNativeAfter);
    match ArmedNativeAfter::arm_with(Some(driver), &finish).await {
        Ok(_) => panic!("the fixture arm is refused"),
        Err(refusal) => refusal,
    }
}

/// A refused caller authority answers as Python's refusal reaches the caller
/// (mcp_policy.py:56, :204, :213; preflight.rs, intercept.rs), with no id in it.
#[tokio::test]
async fn an_arm_refused_for_its_authority_answers_the_policy_refusal() {
    let pair = DispatchedPair {
        session_id: Some(SESSION),
        project_id: Some(PROJECT),
    };

    assert_eq!(
        arm_refusal(true, pair).await,
        json!({"success": false, "error": "policy evaluation refused"})
    );
}

/// An arm refused before the handler never says the call ran.
#[tokio::test]
async fn an_arm_refused_before_dispatch_says_the_call_did_not_run() {
    let not_run = json!({
        "success": false,
        "error": "the call did not run; dispatch scope mismatch",
        "error_code": DISPATCH_SCOPE_MISMATCH,
        "server_name": "fixture",
        "tool_name": "note",
    });
    let other_session = "11111111-2222-4333-8444-555555555599";

    let outcomes = vec![
        (
            "no scope",
            arm_refusal(
                false,
                DispatchedPair {
                    session_id: Some(SESSION),
                    project_id: Some(PROJECT),
                },
            )
            .await,
        ),
        (
            "another dispatched session",
            arm_refusal(
                true,
                DispatchedPair {
                    session_id: Some(other_session),
                    project_id: Some(PROJECT),
                },
            )
            .await,
        ),
    ];

    assert_eq!(
        outcomes,
        vec![
            ("no scope", not_run.clone()),
            ("another dispatched session", not_run)
        ]
    );
}

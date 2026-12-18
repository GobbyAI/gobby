use gobby_core::machine::{MachineIdError, read_machine_id_from_home};

use super::*;

fn failures() -> Result<Value> {
    Ok(serde_json::from_str(corpus_file!("cases/failures.json"))?)
}

fn recorded_raised_failure(case: &Value, collaborator: &str, method: &str) -> Result<()> {
    assert_eq!(case["failing_collaborator"], collaborator);
    assert_eq!(case["expect"]["raised"], "CollaboratorFailure");
    assert!(case["expect"]["native_output"].is_null());
    let failed = case["expect"]["collaborator_calls"]
        .as_array()
        .context("recorded collaborator calls")?
        .iter()
        .filter(|call| call["outcome"] == "failed")
        .collect::<Vec<_>>();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["collaborator"], collaborator);
    assert_eq!(failed[0]["method"], method);
    Ok(())
}

#[test]
pub(super) fn recorded_machine_identity_failure_refuses_before_admission() -> Result<()> {
    let corpus = failures()?;
    let case = recorded_case(&corpus, "failing-get-machine-id")?;
    recorded_raised_failure(case, "get_machine_id", "__call__")?;
    let home = tempfile::tempdir()?;
    assert!(matches!(
        read_machine_id_from_home(home.path()),
        Err(MachineIdError::Missing)
    ));
    fs::write(home.path().join("machine_id"), HUB.to_string())?;
    assert_eq!(read_machine_id_from_home(home.path())?, HUB.to_string());
    Ok(())
}

#[test]
fn recorded_broadcast_failure_distinguishes_failure_from_missing_seam() -> Result<()> {
    let corpus = failures()?;
    let case = recorded_case(&corpus, "failing-broadcaster")?;
    recorded_raised_failure(case, "broadcaster", "broadcast_event")?;
    let message = case["failure"]["error"]
        .as_str()
        .context("recorded broadcast failure message")?;
    with_replay_lifecycle(
        case,
        |fixture| fixture,
        async |composition, fixture, checkout, _pool| {
            let operational_failure = DispatchError::Handler(HandlerError::Handler {
                message: message.to_owned(),
            });
            for error in [operational_failure, DispatchError::SeamUnavailable] {
                let observer = BroadcastFault {
                    delegate: fixture,
                    calls: AtomicUsize::new(0),
                    error,
                };
                let faulted = HookDispatchComposition {
                    observers: &observer,
                    ..*composition
                };
                let mut event =
                    normalized_event(case, case["payload"].clone(), LOCAL_SESSION, checkout)?;
                assert_eq!(event.event_type, HookEventType::BeforeTool);
                let result = dispatch(&faulted, &mut HookManager::default(), &mut event).await;

                assert_eq!(observer.calls.load(Ordering::Relaxed), 1);
                if observer.error == DispatchError::SeamUnavailable {
                    assert!(matches!(result, Err(DispatchError::SeamUnavailable)));
                } else {
                    // The Python fixture raises while constructing the broadcast coroutine.
                    // An error from the actual background broadcast leaves the decision intact.
                    assert_eq!(result?.decision, HookDecision::Allow);
                }
            }
            Ok(())
        },
    )
}

#[test]
fn recorded_unread_call_tool_runs_native_hook_and_scoped_discovery() -> Result<()> {
    let corpus = failures()?;
    let case = recorded_case(&corpus, "failing-call-tool")?;
    let recorded = &case["expect"];
    let recorded_calls = recorded["collaborator_calls"]
        .as_array()
        .context("recorded call-tool case trace")?;
    assert!(
        recorded_calls
            .iter()
            .all(|call| { call["collaborator"] != "call_tool" && call["outcome"] == "ok" })
    );
    assert!(recorded["raised"].is_null());
    assert!(recorded["response"].get("context").is_none());

    with_replay_lifecycle(
        case,
        |ports| {
            Arc::new(NativeLifecycle::new(
                ports.clone(),
                ports.clone(),
                ports.clone(),
                ports,
            ))
        },
        async |composition, fixture, checkout, pool| {
            let rules = ObservedRulePass {
                driver: composition.rules,
                trace: &fixture.steps,
                decisions: Mutex::new(Vec::new()),
            };
            let observed = HookDispatchComposition {
                rules: &rules,
                ..*composition
            };
            let mut manager = HookManager::default().with_receipt_preparation(Arc::new(
                HubReceiptPreparation::new(Arc::clone(pool), Arc::new(chrono::Utc::now)),
            ));
            let mut event =
                normalized_event(case, case["payload"].clone(), LOCAL_SESSION, checkout)?;
            assert_eq!(event.event_type.as_str(), recorded["event_type"]);
            let response = dispatch_delivery(
                &observed,
                &mut manager,
                &mut event,
                Instant::now() + Duration::from_secs(5),
                Some("recorded-unread-call-tool"),
            )
            .await?;
            assert_eq!(response.decision, HookDecision::Allow);
            let steps = fixture.steps.lock().unwrap();
            let target = HookEventType::BeforeAgent;
            assert!(
                steps.ends_with(&[
                    ReplayStep::Pass(target),
                    ReplayStep::EventHandler(target),
                    ReplayStep::Broadcast(target),
                ]),
                "native dispatch trace: {steps:?}"
            );
            drop(steps);

            // The seeded session has no committed discovery marker. Native performs
            // typed inventory capture on the admitted project, rather than reading
            // the Python handler's unused generic call_tool member.
            let contributors = response.context_contributors();
            assert!(contributors.iter().any(|(source, body)| {
                source == "mcp:_proxy/list_mcp_servers" && body.contains("gobby-native-replay")
            }));
            let projected = project_response(&response);
            assert_eq!(
                differing_fields(&recorded["response"], &projected),
                BTreeSet::from(["context", "metadata"])
            );
            assert_eq!(
                differing_fields(&recorded["response"]["metadata"], &projected["metadata"]),
                BTreeSet::from([
                    "_first_hook_for_session",
                    "external_id",
                    "machine_id",
                    "project_id",
                    "session_id",
                    "session_ref",
                ])
            );
            assert_eq!(event.metadata["_platform_session_id"], json!(LOCAL_SESSION));
            Ok(())
        },
    )
}

struct BroadcastFault<'a> {
    delegate: &'a dyn ResponseObservers,
    calls: AtomicUsize,
    error: DispatchError,
}

impl ResponseObservers for BroadcastFault<'_> {
    fn enrich<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a mut HookResponse,
        workflow_context: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        self.delegate.enrich(event, response, workflow_context)
    }

    fn broadcast<'a>(
        &'a self,
        event: &'a HookEvent,
        _response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            assert_eq!(event.event_type, HookEventType::BeforeTool);
            self.calls.fetch_add(1, Ordering::Relaxed);
            Err(self.error.clone())
        })
    }
}

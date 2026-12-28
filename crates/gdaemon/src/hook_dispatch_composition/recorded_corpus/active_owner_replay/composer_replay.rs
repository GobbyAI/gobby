use super::*;
use gobby_core::family::{FramePublisher, PublishRefused};
use gobby_ingress::{handlers::enrichment::SessionRefRead, pipeline::rules::HookDiscovery};
use std::collections::HashSet;

mod native;
mod ports;
pub(super) use native::ReplayNative;

pub(super) struct NoProxyDiscovery;

impl DiscoveryResults for NoProxyDiscovery {
    fn format(&self, _: &CapturedResult) -> Result<String, DispatchError> {
        Err(DispatchError::SeamUnavailable)
    }

    fn suggested_names(&self, _: &str) -> Result<HashSet<String>, DispatchError> {
        Err(DispatchError::SeamUnavailable)
    }

    fn stage_suggested_names(&self, _: &str, _: &[String]) -> Result<(), DispatchError> {
        Err(DispatchError::SeamUnavailable)
    }
}

impl HookDiscovery for NoProxyDiscovery {
    fn list_servers<'a>(&'a self, _: Uuid, _: &'a str) -> BoxFut<'a, Option<Value>> {
        Box::pin(async { None })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FaultPort {
    Cleanup,
    CompactionAttention,
    ScheduleHandoff,
    Publisher,
}

pub(super) struct ReplayFault {
    port: FaultPort,
    message: String,
    failed_calls: AtomicUsize,
}

impl ReplayFault {
    pub(super) fn from_row(row: &Value) -> Result<Option<Self>> {
        let port = match row["id"].as_str() {
            Some("failing-workflow-handler") => FaultPort::Cleanup,
            Some("failing-attention-metadata-store") => FaultPort::CompactionAttention,
            Some("failing-agent-run-manager") => FaultPort::ScheduleHandoff,
            Some("failing-broadcaster") => FaultPort::Publisher,
            _ => return Ok(None),
        };
        let descriptor = row.get("failure").context("recorded fault descriptor")?;
        let collaborator = row["failing_collaborator"]
            .as_str()
            .context("fault collaborator")?;
        let method = descriptor["method"].as_str().context("fault method")?;
        let error = descriptor["error"].as_str().context("fault error")?;
        Ok(Some(Self {
            port,
            message: format!("{collaborator}.{method}: {error}"),
            failed_calls: AtomicUsize::new(0),
        }))
    }

    pub(super) fn handler_error(&self, port: FaultPort) -> Option<HandlerError> {
        (self.port == port).then(|| {
            self.failed_calls.fetch_add(1, Ordering::Relaxed);
            HandlerError::Handler {
                message: self.message.clone(),
            }
        })
    }

    pub(super) fn publisher(&self) -> Option<&dyn FramePublisher> {
        (self.port == FaultPort::Publisher).then_some(self)
    }

    pub(super) fn verify(&self) -> Result<()> {
        anyhow::ensure!(
            self.failed_calls.load(Ordering::Relaxed) == 1,
            "expected one failed native invocation for {}",
            self.message,
        );
        Ok(())
    }
}

impl FramePublisher for ReplayFault {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> std::result::Result<(), PublishRefused> {
        self.failed_calls.fetch_add(1, Ordering::Relaxed);
        Err(PublishRefused)
    }
}

pub(super) fn redact_uuids(text: &str) -> String {
    static UUID: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}").unwrap()
    });
    UUID.replace_all(text, "<uuid>").into_owned()
}

pub(super) fn canonicalize_output(output: &mut Value) {
    match output {
        Value::String(text) => *text = redact_uuids(text),
        Value::Array(items) => items.iter_mut().for_each(canonicalize_output),
        Value::Object(fields) => fields.values_mut().for_each(canonicalize_output),
        _ => {}
    }
}

pub(super) struct ReplaySessionRefs<'a>(pub &'a HookRows<'a>);

impl SessionRefRead for ReplaySessionRefs<'_> {
    fn session_ref<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Option<String>> {
        Box::pin(async move {
            let row = self.0.get(Uuid::parse_str(session_id).ok()?).await.ok()??;
            if row.machine_id != HUB || row.project_id != PROJECT {
                return None;
            }
            Some(format!("{}#{}", row.project_name?, row.seq_num?))
        })
    }
}

struct Call {
    event: HookEventType,
    unavailable: bool,
}

struct NativeTarget {
    response: Value,
    output: Vec<u8>,
    error: Option<String>,
}

enum TargetExpectation {
    Recorded,
    Capture(Mutex<Option<NativeTarget>>),
    MatchesControl(NativeTarget),
}

pub(super) struct ObservedComposer {
    calls: Mutex<Vec<Call>>,
    startup_setups: AtomicUsize,
    startup_target: AtomicBool,
    expectation: TargetExpectation,
    pub(super) strict: bool,
}

impl ObservedComposer {
    fn new(expectation: TargetExpectation) -> Self {
        Self {
            calls: Mutex::default(),
            startup_setups: AtomicUsize::new(0),
            startup_target: AtomicBool::new(false),
            expectation,
            strict: false,
        }
    }

    pub(super) fn replays_faults(&self) -> bool {
        !matches!(self.expectation, TargetExpectation::Capture(_))
    }

    fn record<'a>(
        &'a self,
        event: HookEventType,
        response: BoxFut<'a, Result<HookResponse, HandlerError>>,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move {
            let response = response.await;
            self.calls.lock().unwrap().push(Call {
                event,
                unavailable: matches!(response, Err(HandlerError::SeamUnavailable { .. })),
            });
            response
        })
    }

    pub(super) fn compare_target(&self, row: &Value, observed: &Observation) -> Result<()> {
        let expected = row.get("correct").unwrap_or(&row["expect"]);
        let calls = self.calls.lock().unwrap();
        anyhow::ensure!(
            expected["event_type"] == observed.event_type.as_str(),
            "target event type differs from recording"
        );
        if bypasses_inner(row) {
            anyhow::ensure!(
                calls.is_empty(),
                "inner composer ran before an outer decision"
            );
        } else {
            anyhow::ensure!(
                calls.iter().any(|call| call.event == observed.event_type),
                "target did not reach its handler"
            );
            anyhow::ensure!(
                !calls.iter().any(|call| call.unavailable),
                "native composer owner unavailable for {}",
                observed.event_type.as_str()
            );
        }
        match &self.expectation {
            TargetExpectation::Recorded => {
                anyhow::ensure!(
                    expected["raised"].is_string() == observed.error.is_some(),
                    "raised disposition differs from recording: {:?}",
                    observed.error
                );
                anyhow::ensure!(
                    expected["response"] == observed.response,
                    "response differs in fields {:?}, metadata fields {:?}",
                    differing_fields(&expected["response"], &observed.response),
                    differing_fields(
                        &expected["response"]["metadata"],
                        &observed.response["metadata"]
                    )
                );
                anyhow::ensure!(
                    expected["native_output"] == observed.output,
                    "native output differs in fields {:?}",
                    differing_fields(&expected["native_output"], &observed.output)
                );
            }
            TargetExpectation::Capture(target) => {
                anyhow::ensure!(
                    observed.error.is_none()
                        && observed.response.is_object()
                        && observed.output.is_object(),
                    "no-fault native control did not complete"
                );
                *target.lock().unwrap() = Some(NativeTarget {
                    response: observed.response.clone(),
                    output: serde_json::to_vec(&observed.output)?,
                    error: observed.error.clone(),
                });
            }
            TargetExpectation::MatchesControl(control) => {
                anyhow::ensure!(
                    observed.error == control.error
                        && observed.response == control.response
                        && serde_json::to_vec(&observed.output)? == control.output,
                    "native target differs from its no-fault control"
                );
                if row["id"] == "failing-broadcaster" {
                    anyhow::ensure!(
                        observed.response.get("decision").is_none()
                            && observed.output == json!({"continue": true}),
                        "failed publisher must retain the exact native Allow rendering"
                    );
                }
            }
        }
        self.startup_target.store(
            observed.event_type == HookEventType::SessionStart,
            Ordering::Relaxed,
        );
        Ok(())
    }

    pub(super) fn check_empty_target(&self) -> Result<()> {
        anyhow::ensure!(
            self.calls.lock().unwrap().is_empty(),
            "inner composer ran before admission"
        );
        Ok(())
    }
}

fn native_control(row: &Value, manifest: &Value) -> Result<NativeTarget> {
    let mut clean = row.clone();
    let fields = clean.as_object_mut().context("recorded case object")?;
    fields.remove("kind");
    fields
        .remove("failing_collaborator")
        .context("ruled fault collaborator")?;
    fields.remove("failure").context("ruled fault descriptor")?;
    let composer = ObservedComposer::new(TargetExpectation::Capture(Mutex::default()));
    replay_inner(&clean, manifest, false, false, Some(&composer))?;
    let TargetExpectation::Capture(result) = composer.expectation else {
        unreachable!();
    };
    result
        .into_inner()
        .unwrap()
        .context("no-fault native target observation")
}

pub(super) struct ObservedDelivery<'a> {
    pub trace: &'a ObservedComposer,
    pub inner: &'a dyn HookHandlers,
    pub setup: bool,
    pub(super) steps: Option<&'a Mutex<Vec<ReplayStep>>>,
}

impl HookHandlers for ObservedDelivery<'_> {
    fn has_handler(&self, event_type: HookEventType) -> bool {
        self.inner.has_handler(event_type)
    }

    fn handle_session_start<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        let event_type = event.event_type;
        let response = self.inner.handle_session_start(event);
        if self.setup {
            Box::pin(async move {
                let response = response.await?;
                self.trace.startup_setups.fetch_add(1, Ordering::Relaxed);
                Ok(response)
            })
        } else if let Some(steps) = self.steps {
            self.trace.record(
                event_type,
                Box::pin(async move {
                    let response = response.await?;
                    steps
                        .lock()
                        .unwrap()
                        .push(ReplayStep::EventHandler(event_type));
                    Ok(response)
                }),
            )
        } else {
            self.trace.record(event_type, response)
        }
    }

    fn handle_session_end<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        let event_type = event.event_type;
        let response = self.inner.handle_session_end(event);
        if self.setup {
            response
        } else {
            self.trace.record(event_type, response)
        }
    }

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        let event_type = event.event_type;
        let response = self.inner.handle_event(event);
        if self.setup {
            response
        } else {
            self.trace.record(event_type, response)
        }
    }
}

fn bypasses_inner(row: &Value) -> bool {
    matches!(
        row["id"].as_str(),
        Some(
            "claude-blocking-webhook-denies-tool"
                | "claude-rule-block-short-circuits-handler"
                | "failing-resolve-project-id"
                | "claude-worktree-create"
        )
    )
}

fn replay_strict(corpus: &str, id: &str) -> Result<ReplayResult> {
    let manifest: Value = serde_json::from_str(corpus_file!("manifest.json"))?;
    let corpus: Value = serde_json::from_str(corpus)?;
    let row = super::super::recorded_case(&corpus, id)?;
    let mut composer = ObservedComposer::new(TargetExpectation::Recorded);
    composer.strict = true;
    replay_inner(row, &manifest, false, false, Some(&composer))
        .with_context(|| format!("strict replay of {id}"))
}

#[test]
fn strict_claude_rule_block() -> Result<()> {
    let result = replay_strict(
        corpus_file!("cases/edge.json"),
        "claude-rule-block-short-circuits-handler",
    )?;
    assert_eq!(
        result.summary.0, "native rule driver",
        "{}",
        result.summary.2
    );
    Ok(())
}

#[test]
fn strict_claude_webhook_block() -> Result<()> {
    let result = replay_strict(
        corpus_file!("cases/edge.json"),
        "claude-blocking-webhook-denies-tool",
    )?;
    assert_eq!(
        result.summary.0, "native blocking webhook",
        "{}",
        result.summary.2
    );
    Ok(())
}

#[test]
fn strict_claude_local_start() -> Result<()> {
    let result = replay_strict(corpus_file!("cases/handlers.json"), "claude-session-start")?;
    assert_eq!(
        result.summary.0, "native adapter or direct dispatch",
        "{}",
        result.summary.2
    );
    Ok(())
}

#[test]
fn dormant_composer_replays_active_owner_corpus() -> Result<()> {
    let manifest: Value = serde_json::from_str(corpus_file!("manifest.json"))?;
    let files = [
        corpus_file!("cases/edge.json"),
        corpus_file!("cases/failures.json"),
        corpus_file!("cases/handlers.json"),
        corpus_file!("cases/session_start.json"),
    ];
    let mut ids = BTreeSet::new();
    let mut differences = Vec::new();
    let mut ruled = 0;
    let mut startup_setups = 0;
    let mut startup_targets = 0;
    for file in files {
        let corpus: Value = serde_json::from_str(file)?;
        for row in corpus["cases"].as_array().context("recorded cases")? {
            let id = row["id"].as_str().context("case ID")?;
            if RETIRED.contains(&id) {
                continue;
            }
            anyhow::ensure!(ids.insert(id.to_owned()), "duplicate case {id}");
            let ruling = match id {
                // The linked hook_execution witness exercises the actual node front door.
                "claude-node-session-missing-row" => {
                    anyhow::ensure!(row["scenario"] == "node_session_missing_row");
                    continue;
                }
                "failing-workflow-config-resolver" | "failing-message-processor-resolver" => {
                    Some("removed resolver, exact clean native response and output")
                }
                "failing-agent-run-manager" => Some(
                    "schedule_handoff called and failed, exact clean native response and output",
                ),
                "failing-broadcaster" => {
                    Some("native publisher called and failed, provider proceeds with continue=true")
                }
                _ => None,
            };
            let expectation = match ruling {
                Some(_) => TargetExpectation::MatchesControl(
                    native_control(row, &manifest)
                        .with_context(|| format!("row {id} (control=true)"))?,
                ),
                None => TargetExpectation::Recorded,
            };
            let composer = ObservedComposer::new(expectation);
            let result = replay_inner(row, &manifest, false, false, Some(&composer))
                .with_context(|| format!("row {id} (control=false)"));
            startup_setups += composer.startup_setups.load(Ordering::Relaxed);
            startup_targets += usize::from(composer.startup_target.load(Ordering::Relaxed));
            if let Err(error) = result {
                differences.push(format!("{error:#}"));
            } else if let Some(evidence) = ruling {
                ruled += 1;
                println!("Ruled replay row {id}: {evidence}");
            }
        }
    }
    anyhow::ensure!(ids.len() == 66, "active corpus inventory drift");
    anyhow::ensure!(
        startup_setups == 63
            && startup_targets == 6
            && ruled == 4
            && ids.contains("claude-session-start")
            && differences.is_empty(),
        "SessionStart setup deliveries {startup_setups}/63, targets {startup_targets}/6, ruled matches {ruled}/4, named Claude case present: {}; {} composer replay differences:\n{}",
        ids.contains("claude-session-start"),
        differences.len(),
        differences.join("\n")
    );
    println!(
        "SessionStart setup deliveries {startup_setups}/63, targets {startup_targets}/6, including claude-session-start. Ruled matches {ruled}/4. Unruled differences: 0."
    );
    Ok(())
}

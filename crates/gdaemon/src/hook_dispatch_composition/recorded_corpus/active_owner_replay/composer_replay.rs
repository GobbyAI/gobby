use super::*;
use gobby_ingress::handlers::enrichment::SessionRefRead;

mod native;
mod ports;
pub(super) use native::ReplayNative;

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

pub(super) struct ObservedComposer {
    calls: Mutex<Vec<Call>>,
    startup_setups: AtomicUsize,
    startup_target: AtomicBool,
}

impl ObservedComposer {
    fn new() -> Self {
        Self {
            calls: Mutex::default(),
            startup_setups: AtomicUsize::new(0),
            startup_target: AtomicBool::new(false),
        }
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
        anyhow::ensure!(
            expected["raised"].is_string() == observed.error.is_some(),
            "raised disposition differs from recording"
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

pub(super) struct ObservedDelivery<'a> {
    pub trace: &'a ObservedComposer,
    pub inner: &'a dyn HookHandlers,
    pub setup: bool,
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
            let composer = ObservedComposer::new();
            let result = match id {
                // The linked hook_execution witness exercises the actual node front door.
                "claude-node-session-missing-row" => {
                    anyhow::ensure!(row["scenario"] == "node_session_missing_row");
                    continue;
                }
                _ => replay_inner(row, &manifest, false, false, Some(&composer)).map(|_| ()),
            };
            startup_setups += composer.startup_setups.load(Ordering::Relaxed);
            startup_targets += usize::from(composer.startup_target.load(Ordering::Relaxed));
            if let Err(error) = result {
                differences.push(format!("{id}: {error:#}"));
            }
        }
    }
    anyhow::ensure!(ids.len() == 66, "active corpus inventory drift");
    anyhow::ensure!(
        startup_setups == 63
            && startup_targets == 6
            && ids.contains("claude-session-start")
            && differences.is_empty(),
        "SessionStart setup deliveries {startup_setups}/63, targets {startup_targets}/6, named Claude case present: {}; {} composer replay differences:\n{}",
        ids.contains("claude-session-start"),
        differences.len(),
        differences.join("\n")
    );
    Ok(())
}

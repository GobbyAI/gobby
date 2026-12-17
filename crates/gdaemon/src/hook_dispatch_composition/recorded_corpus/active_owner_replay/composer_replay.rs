use super::*;
use crate::hook_handlers::composer::DormantHookHandlers;
use gobby_ingress::handlers::enrichment::SessionRefRead;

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
    inner: DormantHookHandlers,
    calls: Mutex<Vec<Call>>,
}

impl ObservedComposer {
    fn new() -> Self {
        Self {
            inner: DormantHookHandlers,
            calls: Mutex::default(),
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
        Ok(())
    }
}

impl HookHandlers for ObservedComposer {
    fn has_handler(&self, event_type: HookEventType) -> bool {
        self.inner.has_handler(event_type)
    }

    fn handle_session_start<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        self.record(event.event_type, self.inner.handle_session_start(event))
    }

    fn handle_session_end<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        self.record(event.event_type, self.inner.handle_session_end(event))
    }

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        self.record(event.event_type, self.inner.handle_event(event))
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
    for file in files {
        let corpus: Value = serde_json::from_str(file)?;
        for row in corpus["cases"].as_array().context("recorded cases")? {
            let id = row["id"].as_str().context("case ID")?;
            if RETIRED.contains(&id) {
                continue;
            }
            anyhow::ensure!(ids.insert(id.to_owned()), "duplicate case {id}");
            let result = match id {
                // The linked hook_execution witness exercises the actual node front door.
                "claude-node-session-missing-row" => {
                    anyhow::ensure!(row["scenario"] == "node_session_missing_row");
                    continue;
                }
                "failing-get-machine-id" => {
                    collaborator_faults::recorded_machine_identity_failure_refuses_before_admission(
                    )
                }
                _ => replay_inner(row, &manifest, false, false, Some(&ObservedComposer::new()))
                    .map(|_| ()),
            };
            if let Err(error) = result {
                differences.push(format!("{id}: {error:#}"));
            }
        }
    }
    anyhow::ensure!(ids.len() == 66, "active corpus inventory drift");
    anyhow::ensure!(
        differences.is_empty(),
        "{} composer replay differences:\n{}",
        differences.len(),
        differences.join("\n")
    );
    Ok(())
}

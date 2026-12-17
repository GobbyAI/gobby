use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_ingress::pipeline::project::resolve_project;

use super::*;

#[test]
fn pre_compact_corpus_targets_reach_the_native_rule_pass() -> Result<()> {
    let manifest: Value = serde_json::from_str(corpus_file!("manifest.json"))?;
    let handlers: Value = serde_json::from_str(corpus_file!("cases/handlers.json"))?;
    let failures: Value = serde_json::from_str(corpus_file!("cases/failures.json"))?;
    let cases = [
        (&handlers, "claude-pre-compact"),
        (&failures, "failing-memory-manager"),
        (&failures, "failing-attention-metadata-store"),
    ];

    let mut missed = Vec::new();
    for (corpus, id) in cases {
        let (owner, _, details) = replay(recorded_case(corpus, id)?, &manifest, false)?;
        if owner != "native rule driver" {
            missed.push(format!("{id}: {owner}: {details}"));
        }
    }

    assert!(missed.is_empty(), "{}", missed.join("\n"));
    Ok(())
}

#[tokio::test]
async fn recorded_session_start_propagates_the_project_resolver_failure() -> Result<()> {
    let failures: Value = serde_json::from_str(corpus_file!("cases/failures.json"))?;
    let case = recorded_case(&failures, "failing-resolve-project-id")?;
    let hook = case["hook_type"].as_str().context("recorded hook type")?;
    let scratch = tempfile::tempdir()?;
    let cwd = scratch.path().to_str().context("temporary checkout path")?;
    let mut payload = case["payload"].clone();
    payload["cwd"] = json!(cwd);
    payload["machine_id"] = json!(HUB);
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, cwd, &local, &mut backend);
    let mut event = ClaudeAdapter::new(hook, EpochScope::Local, &mut reads)
        .translate_to_hook_event(&AdapterDelivery {
            source: "claude",
            hook_type: hook,
            key: None,
            platform_session_id: None,
            enqueued_at: None,
            input_data: payload,
        })
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .context("recorded SessionStart produced no event")?;
    let fault = ProjectResolverFault {
        cwd,
        calls: AtomicUsize::new(0),
        error: DispatchError::ProjectUnavailable {
            reason: "synthetic local project resolver failure".into(),
        },
    };

    assert_eq!(event.event_type, HookEventType::SessionStart);
    assert_eq!(
        resolve_project(&mut event, EpochScope::Local, &HUB.to_string(), &fault).await,
        Err(fault.error.clone())
    );
    assert_eq!(fault.calls.load(Ordering::Relaxed), 1);
    assert!(event.project_id.is_none());
    Ok(())
}

pub(super) struct ProjectResolverFault<'a> {
    pub(super) cwd: &'a str,
    pub(super) calls: AtomicUsize,
    pub(super) error: DispatchError,
}

impl ProjectReads for ProjectResolverFault<'_> {
    fn by_session_id<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        panic!("the recorded startup has no platform or terminal session hint")
    }

    fn cached_session<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async { Ok(None) })
    }

    fn active_session<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async { Ok(None) })
    }

    fn recover_session<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async { Ok(None) })
    }

    fn checkouts<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Vec<ProjectCheckout>, DispatchError>> {
        panic!("local startup must not consult node checkouts")
    }

    fn current_context(&self) -> BoxFut<'_, Result<Option<String>, DispatchError>> {
        panic!("the recorded startup has a non-root checkout")
    }

    fn local_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>> {
        Box::pin(async move {
            assert_eq!(cwd, Some(self.cwd));
            self.calls.fetch_add(1, Ordering::Relaxed);
            Err(self.error.clone())
        })
    }
}

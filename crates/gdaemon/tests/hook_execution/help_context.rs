//! A rule pass's context reaches the agent after the handler's, except on a help prompt, whose
//! context waits for the next work turn (event_enrichment.py:130-139). The installed routing,
//! here a synthetic one, decides what is a help prompt.

use std::sync::Arc;

use anyhow::{Result, anyhow};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::lanes::{HelpRoutingSource, LaneOverrides};
use gobby_ingress::adapters::help_routing::{HelpRouting, SkillExpansion};
use gobby_workflows::engine::driver::{DriverError, DriverOutcome};
use gobby_workflows::event::HookResponse;
use serde_json::{Value, json};

use super::{
    Delivery, EXTERNAL, HUB, Hub, PROJECT, Parts, Recorder, SESSION, binding, decided, run,
};

const NOTE: &str = "fixture rule note for the agent";
const ROUTE: &str = "/fixture-router";

/// Routing that takes only the bare synthetic route for help.
struct Routes;

impl HelpRouting for Routes {
    fn help_prefix(&self, prompt: &str) -> Option<String> {
        (prompt.trim() == ROUTE).then(|| ROUTE.to_owned())
    }

    fn rewrite_skill_expansion(&self, _expansion: &SkillExpansion<'_>) -> Option<String> {
        None
    }
}

impl HelpRoutingSource for Routes {
    fn load(&self) -> BoxFut<'_, Arc<dyn HelpRouting + Send + Sync>> {
        Box::pin(async { Arc::new(Routes) as Arc<dyn HelpRouting + Send + Sync> })
    }
}

struct Routed;

impl LaneOverrides for Routed {
    fn help_routing(&self) -> Option<Arc<dyn HelpRoutingSource>> {
        Some(Arc::new(Routes))
    }
}

/// An allowing pass that leaves one note for the agent.
fn noting() -> Result<DriverOutcome, DriverError> {
    let mut response = HookResponse::default();
    response.add_context([("fixture-rule".to_owned(), NOTE.to_owned())], false);
    Ok(decided(response))
}

/// The CLI response to a bound session's prompt.
fn answer(prompt: &str) -> Result<String> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(noting);
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "UserPromptSubmit",
        "prompt": prompt,
    });
    let delivery = Delivery::claude("user-prompt-submit", EpochScope::Local, input).header(SESSION);
    let parts = Parts {
        lanes: Some(Arc::new(Routed)),
        ..Parts::with(&pass)
    };
    let outcome =
        run(&binding(&hub, parts), &delivery)?.map_err(|error| anyhow!("refused: {error:?}"))?;
    Ok(Value::Object(outcome.response).to_string())
}

#[test]
fn a_work_prompt_carries_the_pass_context() -> Result<()> {
    let answer = answer("fix the flaky row")?;
    assert!(answer.contains(NOTE), "{answer}");
    Ok(())
}

#[test]
fn a_help_prompt_leaves_the_pass_context_for_the_next_turn() -> Result<()> {
    let answer = answer(ROUTE)?;
    assert!(!answer.contains(NOTE), "{answer}");
    Ok(())
}

//! The deferred proxy hooks and the post-rewrite recheck (core.py:704-788).
//!
//! Proxy hooks run only on before_tool, only when the first pass left no block gate, and only
//! after the first pass's declarative rewrite has been applied to the tool input. A rewrite or
//! a proxy change sends the transformed input through agent enforcement again without the
//! base-merge admission (ruling 16), then step enforcement, then a block-effects-only replay
//! of the pass whose gates replace the first pass's (none, by the entry condition). The replay
//! never sees the write admission, and sees the git step only behind the command launcher.

use serde_json::{Map, Value};

use crate::definitions::RuleTriggerEvent;
use crate::event::HookResponse;

use super::super::driver::DriverError;
use super::super::effects::provider_native_input_updates;
use super::super::eval_context::{TaskProjection, project_target_task};
use super::super::native_driver::{LifecycleContext, PassMode, PassRunner};
use super::super::pass::{BlockGate, DeferredProxyHook};
use super::state::State;
use super::{
    EnforcementDenial, EnforcementInput, ProxyContext, ProxyHooks, ProxyResult, ToolEnforcement,
};

pub(super) enum Recheck {
    /// Neither a rewrite nor a proxy change: the first pass stands.
    Unchanged,
    /// A proxy hook denied (core.py:722-729); an armed edit/write mark stays.
    ProxyBlocked(Box<HookResponse>),
    /// Enforcement denied the transformed input (core.py:754-781); an armed mark clears.
    EnforcementBlocked(EnforcementDenial),
    /// The replay's gates (core.py:783-788).
    Replayed(Vec<BlockGate>),
}

/// The seams and pass inputs the recheck reuses from the first pass.
pub(super) struct Rewrite<'s> {
    pub(super) context: &'s LifecycleContext<'s>,
    pub(super) enforcement: &'s dyn ToolEnforcement,
    pub(super) proxies: &'s dyn ProxyHooks,
    pub(super) triggers: &'s [RuleTriggerEvent],
    pub(super) facts: &'s Map<String, Value>,
    pub(super) target: TaskProjection,
    /// Whether the delivery may answer the dirty facts (dirty_facts::anchored).
    pub(super) anchored: bool,
}

impl Rewrite<'_> {
    /// `data` is the event data the first pass saw; it carries the transformed tool input
    /// afterwards. `modified_input` is the first pass's replacement input and becomes the
    /// response's.
    pub(super) async fn run(
        &self,
        pass: &mut dyn PassRunner,
        state: &mut State,
        data: &mut Map<String, Value>,
        proxy_hooks: &[DeferredProxyHook],
        modified_input: &mut Option<Map<String, Value>>,
    ) -> Result<Recheck, DriverError> {
        // core.py:708-715: the declarative rewrite reaches the input the handlers see.
        let mut rewritten = false;
        if let (Some(updates), Some(Value::Object(tool_input))) =
            (modified_input.as_ref(), data.get_mut("tool_input"))
        {
            tool_input.extend(
                updates
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
            rewritten = !updates.is_empty();
        }

        // core.py:717-744.
        let context = ProxyContext {
            source: self.context.event.source,
            cwd: self.context.event.cwd.as_deref(),
            node_origin: pass.node_origin(),
            deadline: self.context.deadline,
        };
        let proxy_changed = match self.proxies.run(proxy_hooks, data, context).await? {
            ProxyResult::Unchanged => false,
            ProxyResult::Block(response) => return Ok(Recheck::ProxyBlocked(response)),
            ProxyResult::Changed(tool_input) => {
                let command = tool_input
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                data.insert("tool_input".to_owned(), Value::Object(tool_input));
                if let Some(command) = command {
                    *modified_input = Some(proxied_input(modified_input.take(), data, command));
                }
                true
            }
        };
        if !rewritten && !proxy_changed {
            return Ok(Recheck::Unchanged);
        }

        // core.py:746-781: agent enforcement without the admission, then step enforcement.
        let input = EnforcementInput::new(self.context, data, &state.vars);
        if let Some(denial) = self.enforcement.agent(input, false).await? {
            return Ok(Recheck::EnforcementBlocked(denial));
        }
        let verdict = self.enforcement.step(input, pass.checkout()).await?;
        state.absorb(verdict.changes);
        if let Some(denial) = verdict.denial {
            return Ok(Recheck::EnforcementBlocked(denial));
        }

        // core.py:783-788. Both admissions were proved on the original input.
        let mut facts = self.facts.clone();
        let target =
            project_target_task(self.context, pass, data, &state.vars, Some(self.target)).await?;
        target.write_facts(&mut facts);
        super::dirty_facts::write(
            self.context,
            self.anchored,
            data,
            &state.vars,
            target,
            &mut facts,
        );
        facts.insert("base_merge_write".to_owned(), Value::Bool(false));
        if !self.only_launched(data) {
            facts.insert("base_merge_git_step".to_owned(), Value::Bool(false));
        }
        let replay = pass
            .evaluate(
                self.triggers,
                data,
                &state.vars,
                &facts,
                PassMode::BlockEffectsOnly,
            )
            .await?;
        state.absorb(replay.eager_changes);
        state.receipt_variables.extend(replay.receipt_variables);
        Ok(Recheck::Replayed(replay.gates))
    }

    /// Whether the rewrite only put the command launcher before the original command.
    fn only_launched(&self, data: &Map<String, Value>) -> bool {
        let original = self.context.event.data.get("tool_input");
        let Some(mut launched) = original.and_then(Value::as_object).cloned() else {
            return false;
        };
        let Some(Value::String(command)) = launched.get_mut("command") else {
            return false;
        };
        command.insert_str(0, "rtk ");
        data.get("tool_input").and_then(Value::as_object) == Some(&launched)
    }
}

/// core.py:735-744 then `_replacement_tool_input` (evaluation.py:188-207): the proxy's command
/// lands on the replacement input, on the provider's own field name.
fn proxied_input(
    modified_input: Option<Map<String, Value>>,
    data: &Map<String, Value>,
    command: String,
) -> Map<String, Value> {
    let base = data
        .get("_raw_tool_input")
        .and_then(Value::as_object)
        .or_else(|| data.get("tool_input").and_then(Value::as_object))
        .cloned()
        .unwrap_or_default();
    let update = Map::from_iter([("command".to_owned(), Value::String(command))]);
    let native = provider_native_input_updates(&base, update);
    let mut input = modified_input.unwrap_or(base);
    input.extend(native);
    input
}

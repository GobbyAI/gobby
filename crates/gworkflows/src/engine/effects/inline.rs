//! Inline `mcp_call` through the host's port (effects.py:141-240, mcp_injections.py:131-224).

use serde_json::{Map, Value as Json};

use crate::definitions::{Delivery, RuleEffect};
use crate::seams::NodeCheckoutBackend;

use super::super::agent_tools::is_reserved;
use super::super::compiled::CompiledRule;
use super::super::mcp_injection_cache::{InlineMcpCall, InlineMcpOutcome, injected};
use super::super::pass::Run;

impl<B: NodeCheckoutBackend + Send> Run<'_, '_, '_, '_, '_, B> {
    /// Run the call inline with its rendered arguments when the host lends a port and the call
    /// injects its result and is either foreground or cached by the host. Otherwise the
    /// arguments come back for the deferred path, so they render once (effects.py:136-142).
    pub(super) async fn inline_mcp_call(
        &mut self,
        rule: &CompiledRule,
        effect: &RuleEffect,
        arguments: Map<String, Json>,
    ) -> Option<Map<String, Json>> {
        let Some(port) = self.inline_port() else {
            return Some(arguments);
        };
        if !effect.inject_result {
            return Some(arguments);
        }
        let call = InlineMcpCall {
            rule_id: rule.id,
            rule_name: rule.name.clone(),
            server: effect.server.clone().unwrap_or_default(),
            tool: effect.tool.clone().unwrap_or_default(),
            arguments,
            background: effect.background,
            block_on_failure: effect.block_on_failure,
            block_on_success: effect.block_on_success,
            timeout_seconds: effect.timeout_seconds,
            success_variable: effect
                .success_variable
                .as_ref()
                .filter(|name| !name.is_empty())
                .filter(|name| !is_reserved(name) || rule.is_internal())
                .cloned(),
            delivery: effect.delivery,
        };
        if call.background && !port.cached(&call) {
            return Some(call.arguments);
        }
        match port.dispatch(&call).await {
            InlineMcpOutcome::Succeeded(result) => {
                if let Some(name) = &call.success_variable {
                    self.variables.insert(name.clone(), Json::Bool(true));
                    self.eager_changes.insert(name.clone(), Json::Bool(true));
                    if call.delivery == Delivery::OnReceipt {
                        self.receipt_variables
                            .insert(name.clone(), Json::Bool(true));
                    }
                }
                match injected(port, &call, &result).await {
                    Ok(part) => self.context.extend(part),
                    // effects.py:228-239. The error never quotes the result.
                    Err(error) => {
                        tracing::warn!(
                            "Inline mcp_call {}/{} raised (rule {}): {error}",
                            call.server,
                            call.tool,
                            rule.name
                        );
                        if call.block_on_failure {
                            self.inline_blocks.push(format!(
                                "Auto-heal prerequisite failed: {}/{}: {error}",
                                call.server, call.tool
                            ));
                        }
                        return None;
                    }
                }
                if call.block_on_success {
                    self.inline_blocks.push(format!(
                        "Intercepted by {}/{} — see context below.",
                        call.server, call.tool
                    ));
                }
            }
            InlineMcpOutcome::Failed(error) if call.block_on_failure => {
                self.inline_blocks.push(format!(
                    "Auto-heal prerequisite failed: {}/{}: {error}",
                    call.server, call.tool
                ));
            }
            // A failure without a block, or a cached call still running, publishes nothing.
            InlineMcpOutcome::Failed(_) | InlineMcpOutcome::Pending => {}
        }
        None
    }
}

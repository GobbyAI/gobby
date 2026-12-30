//! Registry effects run after its transaction and under the same captured lease.

use gobby_ai::llm::TextGenerationRequest;
use gobby_templates::prompt_loader::load_prompt;

use super::*;
use crate::mcp::registry::lifecycle::{
    DescriptionLimits, LifecycleEffect, ListToolsOutcome, ServerHealth, describe_with_model,
    save_description, warm,
};

pub(crate) struct RegistryEffectContext<'a> {
    pub fence: FenceCapture,
    pub model: Option<&'a TextGenerationService>,
    pub epoch: &'a ConfigEpoch,
    pub oauth_operator: bool,
}

/// The configured time for reading one server's inventory.
pub(in crate::mcp) fn refresh_budget(epoch: &ConfigEpoch) -> Duration {
    epoch
        .active_values
        .get("mcp_client_proxy.refresh_timeout")
        .and_then(Value::as_f64)
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .filter(|budget| !budget.is_zero())
        .unwrap_or(Duration::from_secs(300))
}

impl ExternalBackend {
    pub(crate) async fn apply_registry_effect(
        &self,
        project: Uuid,
        id: Uuid,
        effect: LifecycleEffect,
        context: RegistryEffectContext<'_>,
    ) -> ServerHealth {
        match effect {
            LifecycleEffect::None => ServerHealth::default(),
            LifecycleEffect::NeedsConfiguration(names) => {
                self.note_configuration(id, Some(&names));
                ServerHealth::default()
            }
            LifecycleEffect::Disconnect(id) => {
                self.note_configuration(id, None);
                self.empty_inventory
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                let mut current = None;
                if let Ok(Some(row)) = registry::get_by_id(&self.db, project, id).await
                    && row.enabled
                    && self.check_current(&row, &context.fence, None).await.is_ok()
                    && let Ok(bearer) = self.bearer(&row, context.oauth_operator).await
                {
                    current = build_spec_with_bearer(&self.db, &self.secrets, &row, bearer)
                        .await
                        .ok();
                }
                self.clients
                    .disconnect_stale(
                        &id.to_string(),
                        current.as_ref().map(|resolved| &resolved.spec),
                    )
                    .await;
                ServerHealth::default()
            }
            LifecycleEffect::Warm { describe } => {
                let Ok(Some(row)) = registry::get_by_id(&self.db, project, id).await else {
                    return ServerHealth::default();
                };
                let budget = refresh_budget(context.epoch);
                let mut observed = None;
                let health = warm(async || {
                    self.warm_registry_row(&row, &context, budget, &mut observed)
                        .await
                })
                .await;
                if let Some(connection) = observed.filter(|_| describe) {
                    self.describe_registry_row(&row, &health, context, budget, &connection)
                        .await;
                }
                health
            }
        }
    }

    async fn warm_registry_row(
        &self,
        row: &ServerRow,
        context: &RegistryEffectContext<'_>,
        budget: Duration,
        observed: &mut Option<ResolvedSpec>,
    ) -> ListToolsOutcome {
        let Some(deadline) = Instant::now().checked_add(budget) else {
            return ListToolsOutcome::Unavailable;
        };
        let bearer = timeout_at(deadline, async {
            self.check_current(row, &context.fence, None).await?;
            self.bearer(row, context.oauth_operator).await
        })
        .await;
        let bearer = match bearer {
            Ok(Ok(bearer)) => bearer,
            Ok(Err(Failure {
                auth_command: Some(command),
                ..
            })) => {
                self.note_configuration(row.id, Some(&[]));
                return ListToolsOutcome::AuthorizationRequired { command };
            }
            _ => return ListToolsOutcome::Unavailable,
        };
        let resolved = match timeout_at(
            deadline,
            build_spec_with_bearer(&self.db, &self.secrets, row, bearer),
        )
        .await
        {
            Ok(Ok(resolved)) => {
                self.note_configuration(row.id, None);
                resolved
            }
            Ok(Err(SpecError::NeedsConfiguration { missing, .. })) => {
                self.note_configuration(row.id, Some(&missing));
                return ListToolsOutcome::MissingSecrets {
                    names: missing,
                    global: row.project_id.to_string() == GLOBAL_PROJECT_ID,
                };
            }
            Ok(Err(SpecError::ReservedSecretValue { .. })) => {
                self.note_configuration(row.id, Some(&[]));
                return ListToolsOutcome::Unavailable;
            }
            _ => return ListToolsOutcome::Unavailable,
        };
        let request = McpRequest {
            call_id: Uuid::new_v4().to_string(),
            op: McpOp::ListTools,
            server: resolved.spec,
            tool: None,
            arguments: None,
            uri: None,
            timeout_ms: remaining_ms(deadline),
        };
        self.remember(row.project_id, &row.name, row.id);
        let mut reply = match self.request(&request, row, &context.fence, deadline).await {
            Ok(reply) => reply,
            Err(Failure {
                auth_command: Some(command),
                ..
            }) => return ListToolsOutcome::AuthorizationRequired { command },
            Err(_) => return ListToolsOutcome::Unavailable,
        };
        redact(&mut reply, &resolved.redactions);
        match reply.get_mut("tools").map(Value::take) {
            Some(Value::Array(tools)) => {
                *observed = Some(ResolvedSpec {
                    spec: request.server,
                    redactions: resolved.redactions,
                });
                ListToolsOutcome::Connected(tools)
            }
            _ => ListToolsOutcome::Unavailable,
        }
    }

    async fn describe_registry_row(
        &self,
        row: &ServerRow,
        health: &ServerHealth,
        context: RegistryEffectContext<'_>,
        budget: Duration,
        connection: &ResolvedSpec,
    ) {
        let Some(model) = context
            .model
            .or_else(|| self.description_model.get().map(Arc::as_ref))
        else {
            return;
        };
        let values = &context.epoch.active_values;
        let request = TextGenerationRequest {
            caller: Some("tools.server_description".into()),
            profile: values
                .get("tool_summarizer.profile")
                .and_then(Value::as_str)
                .map(str::to_owned),
            candidates: values
                .get("tool_summarizer.candidates")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            ..TextGenerationRequest::default()
        };
        let Some(deadline) = Instant::now().checked_add(budget) else {
            return;
        };
        let user_path = values
            .get("tool_summarizer.server_description_prompt_path")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .unwrap_or("features/server_description");
        let system_path = values
            .get("tool_summarizer.server_description_system_prompt_path")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .unwrap_or("features/server_description_system");
        let Ok(Some(mut description)) = timeout_at(deadline, async {
            // The daemon's summarizer loads global and bundled prompts.
            let Ok(user) = load_prompt(&self.db, user_path, None).await else {
                tracing::warn!(server_id = %row.id, "MCP server description prompt could not be loaded");
                return None;
            };
            let system = load_prompt(&self.db, system_path, None).await.ok();
            describe_with_model(
                model,
                request,
                row,
                health,
                &user,
                system.as_ref(),
                DescriptionLimits::from_config(context.epoch),
            )
            .await
        })
        .await
        else {
            return;
        };
        redact_text(&mut description, &connection.redactions);

        let saved = context
            .fence
            .clone()
            .scope(
                self.db
                    .transaction_finalizing_until(deadline, budget, None, true, async |tx| {
                        if !self
                            .connection_matches(tx, row, Some(&connection.spec))
                            .await?
                        {
                            return Ok(false);
                        }
                        context.fence.with_current_binding(&self.db, || ())?;
                        let changed = save_description(tx, row, &description).await?;
                        context.fence.with_current_binding(&self.db, || ())?;
                        Ok(changed)
                    }),
            )
            .await;
        if saved.is_err() {
            tracing::warn!(server_id = %row.id, "MCP server description publication failed");
        }
    }
}

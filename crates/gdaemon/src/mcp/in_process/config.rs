//! `gobby-config`, served by the daemon: the public schema and the masked values for any
//! admitted caller, and `patch_config_values`. An operator credential patches as the user; every other verified caller patches only as the installed
//! `config_patch_authorization` rules decide for its session, through the policy the HTTP
//! route asks. The patch itself is the HTTP route's (`ConfigPatcher`).

use std::sync::{Arc, OnceLock};

use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use gobby_runtime::{ConfigPatchAuthority, ConfigPatchDecision, ConfigPatcher};
use serde_json::{Value, json};

use crate::front_door::admission::config_patch_policy;

pub const SERVER: &str = "gobby-config";
pub const PATCH: &str = "patch_config_values";

/// Contributes the patch tool and shares its slot, which [`bind_config_tools`] fills.
pub fn config_tools(pool: Arc<Pool>, services: &mut Extensions) -> Box<dyn ToolFamily> {
    let patch = Arc::new(ConfigPatch {
        pool,
        patcher: OnceLock::new(),
    });
    services.insert_shared(Arc::clone(&patch));
    Box::new(ConfigTools(patch))
}

/// Binds the patch to the daemon's start context, which publishes a committed revision.
pub fn bind_config_tools(context: &FamilyContext) {
    if let Some(patch) = context.extension::<ConfigPatch>() {
        patch
            .patcher
            .get_or_init(|| ConfigPatcher::new(Arc::clone(&patch.pool), context));
    }
}

struct ConfigPatch {
    pool: Arc<Pool>,
    patcher: OnceLock<ConfigPatcher>,
}

impl ConfigPatch {
    /// The values for any admitted caller. Python's tool raises where the route answers an
    /// error, so a failure is an execution error with the message.
    async fn values(&self) -> Result<Value, ToolError> {
        let answer = match self.patcher.get() {
            Some(patcher) => patcher.values().await,
            None => Err("Configuration runtime is not ready".into()),
        };
        answer.map_err(|message| ToolError::Failed {
            code: "EXECUTION_ERROR".into(),
            message,
        })
    }

    async fn call(&self, ctx: ToolContext, arguments: Value) -> Result<Value, ToolError> {
        let Some(patcher) = self.patcher.get() else {
            return Ok(json!({"error": {
                "code": "runtime_unavailable", "message": "Configuration runtime is not ready",
                "path": [], "retryable": true,
            }}));
        };
        let authority = match &ctx.caller {
            Some(ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. }) => {
                ConfigPatchAuthority::Operator
            }
            Some(
                ToolCaller::Session {
                    session_id,
                    project_id,
                    ..
                }
                | ToolCaller::Agent {
                    session_id,
                    project_id,
                    ..
                },
            ) => ConfigPatchAuthority::Decided(
                config_patch_policy::decide(&self.pool, session_id, project_id).await,
            ),
            // The policy decides for a session; work with none to name cannot be decided.
            Some(ToolCaller::DaemonOwned { .. }) => {
                ConfigPatchAuthority::Decided(ConfigPatchDecision::Unavailable)
            }
            None => {
                return Err(ToolError::Failed {
                    code: "PERMISSION_DENIED".into(),
                    message: "Configuration patch requires a verified caller".into(),
                });
            }
        };
        Ok(patcher.patch(authority, &arguments).await)
    }
}

struct ConfigTools(Arc<ConfigPatch>);

impl ToolFamily for ConfigTools {
    fn server(&self) -> ToolServer {
        let patch = Arc::clone(&self.0);
        let values = Arc::clone(&self.0);
        let no_arguments = json!({"type": "object", "properties": {}, "required": []});
        ToolServer::new(
            SERVER,
            "Public daemon configuration schema, values, and revisioned patching",
            vec![
                ToolDefinition::from_input_schema(
                    "get_config_schema",
                    "Get the public daemon configuration schema.",
                    no_arguments.clone(),
                    |_, _| async { Ok(gobby_core::config::public_config_schema()) },
                )
                .read_only(true),
                ToolDefinition::from_input_schema(
                    "get_config_values",
                    "Get desired and active public daemon configuration values.",
                    no_arguments,
                    move |_, _| {
                        let values = Arc::clone(&values);
                        async move { values.values().await }
                    },
                )
                .read_only(true),
                ToolDefinition::from_input_schema(
                    PATCH,
                    "Patch public daemon configuration values at an expected revision.",
                    ConfigPatcher::input_schema(),
                    move |ctx, arguments| {
                        let patch = Arc::clone(&patch);
                        async move { patch.call(ctx, arguments).await }
                    },
                )
                .brief("Patch public daemon configuration values. Requires: expected_revision"),
            ],
        )
    }
}

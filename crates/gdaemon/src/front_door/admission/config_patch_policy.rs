use std::sync::Arc;
use std::time::Duration;

use gobby_core::admission::AgentClaims;
use gobby_core::postgres_pool::Pool;
use gobby_runtime::ConfigPatchDecision;
use gobby_sessions::ports::ProjectScope;
use gobby_workflows::engine::compiled::HubRuleSource;
use gobby_workflows::engine::pass::PassDriver;
use gobby_workflows::engine::{ConfigPatchAuthorization, ConfigPatchVerdict};

use crate::front_door::hook_runtime::helper_queries::HookRuleHelperQueries;
use crate::hook_definition_reads::hook_definition_reads;
use crate::hook_rule_queries::HookRuleSessionQueries;

pub(super) async fn decide(pool: &Arc<Pool>, claims: &AgentClaims) -> ConfigPatchDecision {
    tokio::time::timeout(Duration::from_secs(5), evaluate(pool, claims))
        .await
        .unwrap_or(ConfigPatchDecision::Unavailable)
}

async fn evaluate(pool: &Arc<Pool>, claims: &AgentClaims) -> ConfigPatchDecision {
    let (Ok(session_id), Ok(project_id)) = (claims.session_id.parse(), claims.project_id.parse())
    else {
        return ConfigPatchDecision::Unavailable;
    };
    let mut helpers = HookRuleHelperQueries::new(
        HookRuleSessionQueries::new(pool, ProjectScope::Confined(project_id)),
        hook_definition_reads(Arc::clone(pool))(),
    );
    let actor = ConfigPatchAuthorization {
        project_id,
        session_id,
    };
    let source = HubRuleSource::new(Arc::clone(pool));
    let driver = PassDriver::for_config_patch();
    match driver
        .authorize_config_patch(&source, &actor, &mut helpers)
        .await
    {
        Ok(ConfigPatchVerdict::Allow) => ConfigPatchDecision::Allow,
        Ok(ConfigPatchVerdict::Deny(reason)) => ConfigPatchDecision::Deny(reason),
        Err(_) => ConfigPatchDecision::Unavailable,
    }
}

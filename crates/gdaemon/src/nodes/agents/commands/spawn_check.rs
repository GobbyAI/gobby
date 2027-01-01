//! The checks of a spawn that need no state.

use std::path::{Path, PathBuf};

use gobby_runtime::probe::codex::KEY_VARIABLE as CODEX_ENDPOINT_API_KEY_ENV;

use super::super::sandbox::{
    external_roots::{validate_external_write_roots, validate_unmarked_write_paths},
    operator_bootstrap_path,
    runtime::require_managed_srt,
};
use super::{LaunchContext, NodeAgents, SpawnPayload, model_lookup};

/// Providers a spawn may name. Each maps to a command in `provider_command`.
const PROVIDERS: [&str; 5] = ["claude", "codex", "grok", "droid", "agy"];

/// The first `extra_env` key that this launch may not carry. Only Codex takes one, its
/// endpoint key.
pub(super) fn refused_variable(payload: &SpawnPayload) -> Option<&str> {
    let refused = payload.extra_env.iter().find(|(key, value)| {
        payload.provider != "codex"
            || key.as_str() != CODEX_ENDPOINT_API_KEY_ENV
            || value.contains('\0')
    });
    refused.map(|(key, _)| key.as_str())
}

/// An error is a code and its message. The hub settles such a run as never launched.
pub(super) fn check(
    agents: &NodeAgents,
    context: &LaunchContext,
    payload: &SpawnPayload,
) -> Result<(), (&'static str, String)> {
    if payload.has_private_composer_prompt() {
        return Err((
            "remote_composer_ledger_unavailable",
            "Launch node has no bound composer ledger".into(),
        ));
    }
    let invalid = |message| Err(("invalid_payload", message));
    if !PROVIDERS.contains(&payload.provider.as_str()) {
        return invalid(format!("unsupported provider `{}`", payload.provider));
    }
    if !Path::new(&payload.source_root).is_dir() {
        let root = &payload.source_root;
        return invalid(format!("source_root `{root}` is not a directory"));
    }
    let lookup = payload.model_lookup.as_ref();
    if lookup.is_some_and(|lookup| !model_lookup::is_here(lookup)) {
        return invalid("the model server is not on this machine".into());
    }
    if let Err(error) = require_managed_srt(&payload.sandbox) {
        return invalid(error.to_string());
    }
    let operator_bootstrap = match operator_bootstrap_path() {
        Ok(path) => path,
        Err(error) => return invalid(format!("operator account lookup failed: {error}")),
    };
    let hub = payload.credential_authority_roots.iter();
    let hub: Vec<PathBuf> = hub.map(PathBuf::from).collect();
    // The operator's own paths wait for the policy compiler, which also takes a missing one.
    let (gobby, home, env) = (&agents.home, &context.home, &context.ambient);
    let operator = operator_bootstrap.as_deref();
    let checked = match &payload.external_write_roots {
        Some(roots) => validate_external_write_roots(roots, gobby, home, env, &hub, operator),
        None => {
            let paths = &payload.sandbox.extra_write_paths;
            validate_unmarked_write_paths(paths, gobby, home, env, &hub, operator)
        }
    };
    checked.map_err(|message| ("invalid_write_grant", message))?;
    if context.installation.root.as_os_str().is_empty() {
        let message = "SRT install is not verified; managed spawns are refused";
        return Err(("command_failed", message.into()));
    }
    Ok(())
}

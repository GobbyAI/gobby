use std::ffi::OsString;
use std::path::{Path, PathBuf};

use gobby_runtime::json::{Json, dumps};
use gobby_runtime::probe::ProbeEndpoint;
use gobby_runtime::probe::codex::{api_key, config_overrides};
use serde_json::Value;

use super::{Invocation, Output, compose_prompt, model_arg};
use crate::AiState;
use crate::config::AiConfigSnapshot;
use crate::llm::TextGenerationRequest;
use crate::llm::generation::GenerationError;
use crate::registry::CapabilityBinding;

pub(crate) use gobby_runtime::probe::codex::KEY_VARIABLE;

/// A Responses-wire generation endpoint served through the Codex CLI. It holds the resolved key,
/// so it has no `Debug`.
pub(crate) struct Endpoint {
    pub(crate) overrides: Vec<String>,
    pub(crate) key: String,
}

/// Python `_responses_text_generate_adapter_factory` (`_text_generation_builder.py:126-139`):
/// any failure to build the endpoint's environment or overrides is the factory's, which the
/// service reports as an adapter that could not be initialized.
pub(crate) async fn endpoint(
    state: &AiState,
    config: &AiConfigSnapshot,
    binding: &CapabilityBinding,
) -> Result<Endpoint, GenerationError> {
    let init_failure = || {
        GenerationError::Failed(format!(
            "Failed to initialize text_generate adapter for provider {}",
            gobby_runtime::pystr::repr(&binding.provider)
        ))
    };
    let name = binding
        .metadata
        .get("endpoint")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .or_else(|| binding.provider.strip_prefix("endpoint:"))
        .ok_or_else(init_failure)?;
    let endpoint = config
        .generation_endpoints()
        .remove(name)
        .ok_or_else(init_failure)?;
    let key = config
        .generation_endpoint_key(name, state.secrets())
        .await
        .map_err(|_| init_failure())?;
    let endpoint = ProbeEndpoint {
        name: name.to_owned(),
        protocol: endpoint.protocol,
        wire_api: endpoint.wire_api,
        api_base: endpoint.api_base,
        model: endpoint.model,
        api_key: key,
        tool_chat: endpoint.tool_chat,
    };
    let key = api_key(&endpoint).map_err(|_| init_failure())?.to_owned();
    Ok(Endpoint {
        overrides: config_overrides(&endpoint),
        key,
    })
}

pub(super) fn prepare(
    request: &TextGenerationRequest,
    model: Option<&str>,
    effort: Option<&str>,
    cwd: &Path,
    overrides: Option<&[String]>,
    image_paths: &[PathBuf],
) -> Invocation {
    let output = cwd.join("last-message.txt");
    let mut args = Vec::new();
    if let Some(overrides) = overrides {
        // A request model replaces the endpoint's and goes last (Python
        // `_text_generation_adapters.py:458-466`).
        let model = model.filter(|model| !model.is_empty());
        for value in overrides
            .iter()
            .filter(|value| model.is_none() || !value.starts_with("model="))
        {
            args.extend([OsString::from("-c"), OsString::from(value)]);
        }
        if let Some(model) = model {
            let value = format!("model={}", dumps(&Json::Str(model.to_owned())));
            args.extend([OsString::from("-c"), OsString::from(value)]);
        }
    }
    args.extend([
        OsString::from("exec"),
        OsString::from("--output-last-message"),
        output.clone().into_os_string(),
    ]);
    if overrides.is_none() {
        model_arg(&mut args, model);
    }
    if let Some(effort) = effort {
        args.push("-c".into());
        args.push(
            format!(
                "model_reasoning_effort={}",
                serde_json::Value::String(effort.into())
            )
            .into(),
        );
    }
    for path in image_paths {
        args.push(OsString::from("--image"));
        args.push(path.as_os_str().to_owned());
    }
    args.push(OsString::from("-"));
    Invocation {
        args,
        stdin: Some(compose_prompt(request, true).into_bytes()),
        stage: None,
        output: Output::LastMessage(output),
    }
}

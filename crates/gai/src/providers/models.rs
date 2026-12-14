//! Model catalog wire projection for the providers family.

mod local;
mod matrix;

use std::sync::Arc;

use serde_json::{Value, json};

use super::health::WebChatHealth;
use super::list::cli_provider_rows;
use crate::AiState;
use crate::config::GenerationEndpoint;

pub(super) async fn data(ai: &Arc<AiState>, health: &dyn WebChatHealth) -> Value {
    let config = ai.config();
    let (endpoints, aliases) = config
        .as_ref()
        .map(|config| {
            (
                config.generation_endpoints_in_order(),
                config.model_metadata_aliases(),
            )
        })
        .unwrap_or_default();
    let (cli, groups) = tokio::join!(
        cli_provider_rows(ai, health),
        local::discover(ai, config.as_ref(), &endpoints)
    );
    let mut providers = Vec::with_capacity(cli.len() + groups.len());
    let mut codex = Value::Null;
    for row in cli {
        let Value::Object(mut row) = row else {
            continue;
        };
        let Some(Value::String(provider)) = row.remove("name") else {
            continue;
        };
        row.remove("path");
        let snapshot = match ai.local_store() {
            Some(store) => matrix::read(&store.pool, &aliases, &provider).await,
            None => None,
        };
        let (mut models, refresh) = snapshot.unwrap_or_else(|| {
            (
                Vec::new(),
                json!({"generation": 0, "sources": [{"source_key": "local", "state": "pending"}]}),
            )
        });
        if provider == "codex" {
            codex = Value::Object(row.clone());
            models.extend(
                endpoints
                    .iter()
                    .filter(|(_, endpoint)| endpoint.wire_api == "responses")
                    .map(|(name, endpoint)| responses_entry(name, endpoint)),
            );
            row.insert("execution_provider".into(), json!("codex"));
        }
        row.insert("provider".into(), json!(provider));
        row.insert("models".into(), json!(models));
        row.insert("refresh".into(), refresh);
        providers.push(Value::Object(row));
    }
    providers.extend(local::project(groups, &codex));
    json!({"providers": providers})
}

fn responses_entry(name: &str, endpoint: &GenerationEndpoint) -> Value {
    let label = responses_endpoint_label(name);
    json!({
        "value": format!("endpoint:{name}/{}", endpoint.model),
        "label": format!("{label}: {}", endpoint.model),
        "canonical_id": endpoint.model,
        "input_modalities": modalities_for_model(endpoint, &endpoint.model),
        "supports_tools": endpoint.tool_chat,
        "execution_provider": "codex",
    })
}

fn responses_endpoint_label(name: &str) -> String {
    if name == "openrouter" {
        return "OpenRouter".to_owned();
    }
    // Endpoint names use lowercase ASCII letters, digits, hyphens and underscores.
    let mut label = String::with_capacity(name.len());
    let mut previous_is_letter = false;
    for character in name.chars() {
        label.push(match character {
            '-' | '_' => ' ',
            _ if !previous_is_letter => character.to_ascii_uppercase(),
            _ => character,
        });
        previous_is_letter = character.is_ascii_alphabetic();
    }
    label
}

fn modalities_for_model<'a>(endpoint: &'a GenerationEndpoint, model: &str) -> Option<&'a [String]> {
    if endpoint.probed_model.as_deref() == Some(model) {
        endpoint.input_modalities.as_deref()
    } else {
        None
    }
}

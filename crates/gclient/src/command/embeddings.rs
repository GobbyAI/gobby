//! Dormant operator verbs for the local embedding catalog and switch service.

use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

use super::click::{Click, ValueOption};
use super::operator::{escape_terminal_multiline, status_error, OperatorReply};
use super::operator_dispatch::OperatorContext;
use super::rollback::python_repr;
use super::OperatorOutput;

const CATALOG_DATA: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../gai/contracts/embedding_catalog.v1.json"
));
const GROUP: Click<'_> = Click {
    command: "embeddings",
    usage: "Usage: gobby embeddings [OPTIONS] COMMAND [ARGS]...\n",
};
const GROUP_HELP: &str = concat!(
    "\n  Embedding configuration commands.\n\n",
    "Options:\n  --help  Show this message and exit.\n\n",
    "Commands:\n",
    "  catalog  List available embedding models from the catalog.\n",
    "  doctor   Emit embedding config health as JSON.\n",
    "  switch   Switch the active embedding model (staged, two-phase, resumable).\n",
);
const CATALOG: Click<'_> = Click {
    command: "embeddings catalog",
    usage: "Usage: gobby embeddings catalog [OPTIONS]\n",
};
const CATALOG_HELP: &str = concat!(
    "\n  List available embedding models from the catalog.\n\n",
    "Options:\n  --help  Show this message and exit.\n",
);
const DOCTOR: Click<'_> = Click {
    command: "embeddings doctor",
    usage: "Usage: gobby embeddings doctor [OPTIONS]\n",
};
const DOCTOR_HELP: &str = concat!(
    "\n  Emit embedding config health as JSON.\n\n",
    "Options:\n  --help  Show this message and exit.\n",
);
const SWITCH: Click<'_> = Click {
    command: "embeddings switch",
    usage: "Usage: gobby embeddings switch [OPTIONS] [CATALOG_KEY]\n",
};
const SWITCH_HELP: &str = concat!(
    "\n  Switch the active embedding model (staged, two-phase, resumable).\n\n",
    "  Examples:\n",
    "      gobby embeddings switch qwen3-8b-q8   # Start a new switch\n",
    "      gobby embeddings switch --status      # Check current run status\n",
    "      gobby embeddings switch --resume      # Resume an interrupted run\n",
    "      gobby embeddings switch --abort       # Abort the current run\n\n",
    "Options:\n",
    "  --status         Show the current switch run status.\n",
    "  --resume         Resume an interrupted switch run.\n",
    "  --abort          Abort the current switch run.\n",
    "  --provider TEXT  Provider to use (ollama, lmstudio, vllm). Auto-detected by\n",
    "                   server fingerprint if omitted.\n",
    "  --api-base TEXT  Embedding server URL (required for --provider vllm unless\n",
    "                   already configured).\n",
    "  --model TEXT     Served model name for --provider vllm or lmstudio (default:\n",
    "                   vllm's only served model, or LM Studio's loaded embedding\n",
    "                   model).\n",
    "  --help           Show this message and exit.\n",
);
static ACTIONS: [(&str, Method, &str); 3] = [
    ("--status", Method::GET, "status"),
    ("--resume", Method::POST, "resume"),
    ("--abort", Method::POST, "abort"),
];
const VALUE_OPTIONS: &[ValueOption] = &[
    ValueOption {
        long: "--provider",
        short: None,
    },
    ValueOption {
        long: "--api-base",
        short: None,
    },
    ValueOption {
        long: "--model",
        short: None,
    },
];

pub(super) async fn run_operator(
    arguments: &[String],
    context: &OperatorContext,
) -> OperatorOutput {
    run(arguments, context)
        .await
        .unwrap_or_else(|output| output)
}

async fn run(
    arguments: &[String],
    context: &OperatorContext,
) -> Result<OperatorOutput, OperatorOutput> {
    let (name, arguments) = GROUP.subcommand(arguments, GROUP_HELP)?;
    let (command, help) = match name {
        "catalog" => (&CATALOG, CATALOG_HELP),
        "doctor" => (&DOCTOR, DOCTOR_HELP),
        "switch" => return switch(arguments, context).await,
        _ => return Err(GROUP.unknown_command(name)),
    };
    let parsed = command.parse(arguments, &[], &[])?;
    if parsed.has("--help") {
        return Ok(command.help(help));
    }
    command.exact_positions(&parsed.positions, &[])?;
    if name == "catalog" {
        catalog()
    } else {
        doctor(context).await
    }
}

fn catalog() -> Result<OperatorOutput, OperatorOutput> {
    let catalog: Value = serde_json::from_str(CATALOG_DATA)
        .map_err(|_| failure("Could not read the built-in embedding catalog."))?;
    let entries = catalog
        .get("summary")
        .filter(|summary| summary.is_array())
        .ok_or_else(|| failure("Could not read the built-in embedding catalog."))?;
    OperatorOutput::json(entries).map_err(|error| failure(&error.message))
}

async fn doctor(context: &OperatorContext) -> Result<OperatorOutput, OperatorOutput> {
    let home = context
        .gobby_home
        .to_str()
        .ok_or_else(|| failure("The Gobby home path is not valid Unicode."))?;
    let daemon = context.gdaemon().map_err(OperatorOutput::from_error)?;
    // The read-only one-shot owns the report and inherits stderr through the shared runner.
    let reply = daemon
        .read(["embeddings-doctor"], &[("GOBBY_HOME", home)])
        .await
        .map_err(OperatorOutput::from_error)?;
    let stdout = String::from_utf8(reply.stdout)
        .map_err(|_| failure("Embedding doctor returned invalid output."))?;
    Ok(OperatorOutput {
        exit: reply.exit,
        stdout,
        ..OperatorOutput::default()
    })
}

async fn switch(
    arguments: &[String],
    context: &OperatorContext,
) -> Result<OperatorOutput, OperatorOutput> {
    let flags = ACTIONS.each_ref().map(|(flag, _, _)| *flag);
    let parsed = SWITCH.parse_options(arguments, &flags, VALUE_OPTIONS, true)?;
    if parsed.has("--help") {
        return Ok(SWITCH.help(SWITCH_HELP));
    }
    if parsed.positions.len() > 1 {
        return Err(SWITCH.extra_arguments(&parsed.positions[1..]));
    }
    let mut actions = ACTIONS.iter().filter(|(flag, _, _)| parsed.has(flag));
    let action = actions.next();
    if actions.next().is_some() {
        return Err(SWITCH.usage_error("Choose only one of --status, --resume, or --abort"));
    }
    let (method, operation, body) = match action {
        Some((_, method, operation)) => (method.clone(), *operation, None),
        None => {
            let Some(key) = parsed.positions.first() else {
                return Err(OperatorOutput {
                    stdout: "Available keys: gobby embeddings catalog\n".into(),
                    ..failure("catalog_key is required to start a switch.")
                });
            };
            (
                Method::POST,
                "start",
                Some(json!({
                    "catalog_key": key,
                    "provider": parsed.value("--provider"),
                    "api_base": parsed.value("--api-base"),
                    "model": parsed.value("--model"),
                })),
            )
        }
    };

    let client = context.client().map_err(|error| failure(&error.message))?;
    let reply = client
        .request_with_deadline(
            method,
            &["api", "embeddings", "switch", operation],
            &[],
            None,
            body.as_ref(),
            Duration::from_secs(30),
        )
        .await
        .map_err(|error| failure(&error.message))?;
    render_switch(reply)
}

fn render_switch(reply: OperatorReply) -> Result<OperatorOutput, OperatorOutput> {
    if reply.status == StatusCode::UNAUTHORIZED {
        return Err(failure(concat!(
            "Daemon authentication failed: API key missing or stale; ",
            "run 'gobby auth login' to provision this machine's bootstrap key"
        )));
    }
    if reply.status.is_client_error() || reply.status.is_server_error() {
        return Err(failure(&switch_error_detail(&reply)));
    }

    match reply.body {
        Some(Value::String(text)) => Ok(plain_output(&text)),
        Some(body) => {
            let mut output =
                OperatorOutput::json(&body).map_err(|error| failure(&error.message))?;
            output.exit = i32::from(body.get("status").and_then(Value::as_str) == Some("failed"));
            Ok(output)
        }
        None => Ok(plain_output(&reply.text)),
    }
}

fn switch_error_detail(reply: &OperatorReply) -> String {
    let detail = match &reply.body {
        Some(Value::Object(body)) => body.get("detail"),
        Some(Value::Null | Value::Bool(false)) => None,
        Some(Value::String(text)) if text.is_empty() => None,
        Some(Value::Number(number)) if number.as_f64() == Some(0.0) => None,
        Some(Value::Array(items)) if items.is_empty() => None,
        Some(value) => Some(value),
        None => None,
    };
    match detail {
        Some(Value::String(text)) => text.clone(),
        Some(value) => python_value_repr(value),
        None if reply.text.is_empty() => status_error(reply.status),
        None => reply.text.clone(),
    }
}

fn python_value_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => python_repr(text),
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(python_value_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(fields) => {
            let fields: Vec<_> = fields
                .iter()
                .map(|(key, value)| format!("{}: {}", python_repr(key), python_value_repr(value)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
    }
}

fn plain_output(stdout: &str) -> OperatorOutput {
    OperatorOutput {
        stdout: format!("{}\n", escape_terminal_multiline(stdout)),
        ..OperatorOutput::default()
    }
}

fn failure(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("Error: {}\n", escape_terminal_multiline(message)),
        ..OperatorOutput::default()
    }
}

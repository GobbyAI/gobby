//! Dormant operator commands for token ledger pages and provider capacity.

use reqwest::{Method, StatusCode};
use serde_json::Value;
use uuid::Uuid;

use super::operator::tasks::{resolve_task, Resolution};
use super::operator::{escape_terminal_text, status_error, OperatorOutput, OperatorReply};
use super::operator_dispatch::OperatorContext;
use super::{sessions, CommandError};

mod audit;
mod parse;
mod render;
mod stats;

const LEDGER_PATH: &[&str] = &["api", "admin", "usage", "ledger"];
const DEFAULT_PROVIDERS: &[&str] = &["claude", "codex", "grok", "droid", "qwen", "agy"];

enum Scope<'a> {
    Session(&'a str),
    Task(&'a str),
}

struct LedgerOptions<'a> {
    scope: Scope<'a>,
    cursor: Option<&'a str>,
    limit: String,
    json: bool,
}

enum Command<'a> {
    Audit(audit::Options<'a>),
    Ledger(LedgerOptions<'a>),
    Quota(Vec<&'a str>),
    Stats(Option<&'a str>),
}

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let result = match parse::command(arguments) {
        Ok(Command::Audit(options)) => audit::run(context, options).await,
        Ok(Command::Ledger(options)) => ledger(options, context).await,
        Ok(Command::Quota(providers)) => quota(&providers, context).await,
        Ok(Command::Stats(project)) => stats::run(context, project).await,
        Err(output) => return output,
    };
    result.unwrap_or_else(OperatorOutput::from_error)
}

async fn ledger(
    options: LedgerOptions<'_>,
    context: &OperatorContext,
) -> Result<OperatorOutput, CommandError> {
    let client = context.client()?;
    let (selector, id) = match options.scope {
        Scope::Task(reference) => match resolve_task(reference, &context.cwd, &client).await? {
            Resolution::Found { task, .. } => ("task_id", response_id(&task)?),
            Resolution::Unresolved(mut output) => {
                output.exit = 1;
                output.stderr.push_str(&format!(
                    "Error: Task not found: {}\n",
                    escape_terminal_text(reference)
                ));
                return Ok(output);
            }
        },
        Scope::Session(reference) => {
            let response = reply_json(sessions::lookup(reference, &context.cwd, &client).await?)?;
            let session = &response["result"];
            match session["found"].as_bool() {
                Some(true) if response["success"] == true => ("session_id", response_id(session)?),
                Some(false) => {
                    return Err(CommandError {
                        code: 1,
                        message: format!(
                            "Error: Session {} not found",
                            escape_terminal_text(reference)
                        ),
                    });
                }
                _ => return Err(CommandError::connection("invalid session lookup response")),
            }
        }
    };

    let mut query = vec![(selector, id.as_str()), ("limit", options.limit.as_str())];
    if let Some(cursor) = options.cursor {
        query.push(("cursor", cursor));
    }
    let reply = client
        .request(Method::GET, LEDGER_PATH, &query, None, None)
        .await?;
    let page = reply_json(reply)?;
    if !page["totals"].is_object() || !page["rows"].is_array() {
        return Err(CommandError::connection("invalid token ledger response"));
    }
    if options.json {
        OperatorOutput::json(&page)
    } else {
        Ok(OperatorOutput {
            stdout: render::ledger(&page),
            ..OperatorOutput::default()
        })
    }
}

fn response_id(value: &Value) -> Result<String, CommandError> {
    value["id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .map(|id| id.to_string())
        .ok_or_else(|| CommandError::connection("invalid scope identifier in daemon reply"))
}

fn reply_json(reply: OperatorReply) -> Result<Value, CommandError> {
    if !reply.status.is_success() {
        return Err(CommandError {
            code: if reply.status == StatusCode::UNAUTHORIZED {
                3
            } else {
                1
            },
            message: status_error(reply.status),
        });
    }
    reply.into_json()
}

async fn quota(
    providers: &[&str],
    context: &OperatorContext,
) -> Result<OperatorOutput, CommandError> {
    let client = context.client()?;
    let providers = if providers.is_empty() {
        DEFAULT_PROVIDERS
    } else {
        providers
    };
    let mut output = OperatorOutput::default();
    for provider in providers {
        let result = async {
            let path = ["api", "providers", provider, "usage"];
            let reply = client.request(Method::GET, &path, &[], None, None).await?;
            if reply.status != StatusCode::OK {
                return Err(CommandError {
                    code: 1,
                    message: format!(
                        "Error: {}: daemon returned HTTP {}",
                        escape_terminal_text(provider),
                        reply.status.as_u16(),
                    ),
                });
            }
            let snapshot = reply.into_json()?;
            if !snapshot["provider"].is_string()
                || !snapshot["state"].is_string()
                || !snapshot["supported"].is_boolean()
                || !snapshot["windows"].is_array()
            {
                return Err(CommandError::connection("invalid provider usage response"));
            }
            Ok(snapshot)
        }
        .await;
        match result {
            Ok(snapshot) => render::quota(&snapshot, &mut output.stdout),
            Err(error) => {
                let error = OperatorOutput::from_error(error);
                output.exit = error.exit;
                output.stderr = error.stderr;
                break;
            }
        }
    }
    Ok(output)
}

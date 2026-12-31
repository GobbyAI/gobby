use reqwest::Method;
use serde_json::json;

use super::{
    operator::{OperatorClient, OperatorOutput},
    operator_dispatch::OperatorContext,
    CommandError,
};

const USAGE: &str = "Usage: gobby wakes reset [--json]\n       gclient wakes reset [--json]";

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    match run_reset(arguments, context).await {
        Ok(output) => output,
        Err(error) => OperatorOutput::from_error(error),
    }
}

async fn run_reset(
    arguments: &[String],
    context: &OperatorContext,
) -> Result<OperatorOutput, CommandError> {
    let json = match arguments {
        [flag] | [_, flag] if matches!(flag.as_str(), "--help" | "-h") => {
            return Ok(OperatorOutput {
                exit: 0,
                stdout: format!("{USAGE}\n"),
                stderr: String::new(),
            });
        }
        [verb] if verb == "reset" => false,
        [verb, flag] if verb == "reset" && flag == "--json" => true,
        _ => return Err(CommandError::usage(USAGE)),
    };
    let cleared = reset(&context.client()?).await?;
    if json {
        return OperatorOutput::json(&json!({ "cleared": cleared }));
    }
    Ok(OperatorOutput {
        exit: 0,
        stdout: format!("{}\n", reset_message(cleared)),
        stderr: String::new(),
    })
}

pub(crate) async fn reset(client: &OperatorClient) -> Result<u64, CommandError> {
    let reply = client
        .request(
            Method::POST,
            &["api", "terminals", "reset-wakes"],
            &[],
            None,
            None,
        )
        .await?
        .into_json()?;
    reply["cleared"]
        .as_u64()
        .ok_or_else(|| CommandError::connection("Missing pane count in the wake reset response"))
}

pub(crate) fn reset_message(cleared: u64) -> String {
    let panes = if cleared == 1 { "pane" } else { "panes" };
    format!("Wakes turned back on for {cleared} {panes}.")
}

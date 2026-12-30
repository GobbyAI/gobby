//! Read the retained ledger through the native daemon executable.

use serde::Deserialize;

use super::super::operator::OperatorOutput;
use super::super::operator_dispatch::OperatorContext;
use super::super::CommandError;

#[derive(Deserialize)]
struct Stats {
    rows: i64,
    sessions: i64,
    input_tokens: i64,
    output_tokens: i64,
    cache_creation_tokens: i64,
    cache_read_tokens: i64,
}

pub(super) async fn run(
    context: &OperatorContext,
    project: Option<&str>,
) -> Result<OperatorOutput, CommandError> {
    let home = context
        .gobby_home
        .to_str()
        .ok_or_else(|| CommandError::connection("The Gobby home path is not valid Unicode."))?;
    let gdaemon = context.gdaemon()?;
    let mut arguments = vec!["token-ledger-stats"];
    if let Some(project) = project {
        arguments.extend(["--project", project]);
    }
    let reply = gdaemon.read(arguments, &[("GOBBY_HOME", home)]).await?;
    if reply.exit != 0 {
        return Ok(OperatorOutput {
            exit: reply.exit,
            ..OperatorOutput::default()
        });
    }
    let stats: Stats = serde_json::from_slice(&reply.stdout)
        .map_err(|_| CommandError::connection("Could not read token event ledger statistics."))?;
    Ok(OperatorOutput {
        stdout: format!(
            "rows={}\ntotals: in={} out={} cache_write={} cache_read={}\nsessions={}\n",
            stats.rows,
            stats.input_tokens,
            stats.output_tokens,
            stats.cache_creation_tokens,
            stats.cache_read_tokens,
            stats.sessions,
        ),
        ..OperatorOutput::default()
    })
}

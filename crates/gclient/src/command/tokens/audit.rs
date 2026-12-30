//! Run the offline token audit through the native daemon executable.

use super::super::operator::OperatorOutput;
use super::super::operator_dispatch::OperatorContext;
use super::super::CommandError;

pub(super) enum Scope<'a> {
    Session(&'a str),
    All,
}

pub(super) struct Options<'a> {
    pub scope: Scope<'a>,
    pub project: Option<&'a str>,
    pub fix: bool,
}

pub(super) async fn run(
    context: &OperatorContext,
    options: Options<'_>,
) -> Result<OperatorOutput, CommandError> {
    let home = context
        .gobby_home
        .to_str()
        .ok_or_else(|| CommandError::connection("The Gobby home path is not valid Unicode."))?;
    let mut arguments = vec!["token-ledger-audit"];
    match options.scope {
        Scope::Session(session) => arguments.extend(["--session", session]),
        Scope::All => arguments.push("--all"),
    }
    if let Some(project) = options.project {
        arguments.extend(["--project", project]);
    }
    if options.fix {
        arguments.push("--fix");
    }
    let reply = context
        .gdaemon()?
        .read(arguments, &[("GOBBY_HOME", home)])
        .await?;
    Ok(OperatorOutput {
        exit: reply.exit,
        stdout: String::from_utf8(reply.stdout)
            .map_err(|_| CommandError::connection("Could not read the token audit report."))?,
        ..OperatorOutput::default()
    })
}

//! `gobby init`: checks its options and hands the work to `gdaemon project-init`.

use std::path::Path;

use super::click::{Click, ValueOption};
use super::operator::OperatorOutput;
use super::operator_dispatch::OperatorContext;
use super::rollback::python_repr;

const INIT: Click<'static> = Click {
    command: "init",
    usage: "Usage: gobby init [OPTIONS]\n",
};
const HELP: &str = concat!(
    "\n  Initialize a new Gobby project in the current directory.\n\n",
    "Options:\n",
    "  -n, --name TEXT       Project name\n",
    "  -C, --path DIRECTORY  Target directory (default: current directory)\n",
    "  --help                Show this message and exit.\n",
);
const VALUES: [ValueOption; 2] = [
    ValueOption {
        long: "--name",
        short: Some("-n"),
    },
    ValueOption {
        long: "--path",
        short: Some("-C"),
    },
];

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    match line(arguments) {
        Ok(line) => one_shot(&line, context).await,
        Err(output) => output,
    }
}

/// Runs a `gdaemon` one-shot on this process's own streams and takes over its exit code.
pub(super) async fn one_shot(line: &[&str], context: &OperatorContext) -> OperatorOutput {
    let exit = match context.gdaemon() {
        Ok(gdaemon) => gdaemon.run(line, &[]).await,
        Err(error) => Err(error),
    };
    match exit {
        Ok(exit) => OperatorOutput {
            exit,
            ..OperatorOutput::default()
        },
        Err(error) => OperatorOutput::from_error(error),
    }
}

fn line(arguments: &[String]) -> Result<Vec<&str>, OperatorOutput> {
    let parsed = INIT.parse(arguments, &[], &VALUES)?;
    if parsed.has("--help") {
        return Err(INIT.help(HELP));
    }
    let path = parsed.value("--path");
    if let Some(path) = path.filter(|path| !Path::new(path).is_dir()) {
        let problem = if Path::new(path).exists() {
            "is a file"
        } else {
            "does not exist"
        };
        return Err(INIT.usage_error(&format!(
            "Invalid value for '-C' / '--path': Directory {} {problem}.",
            python_repr(path)
        )));
    }
    if !parsed.positions.is_empty() {
        return Err(INIT.extra_arguments(&parsed.positions));
    }
    let mut line = vec!["project-init"];
    for (option, value) in [("--name", parsed.value("--name")), ("--path", path)] {
        if let Some(value) = value {
            line.extend([option, value]);
        }
    }
    Ok(line)
}

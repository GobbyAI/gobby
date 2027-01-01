//! `gobby sync`: checks its options and hands the work to `gdaemon content-sync`.

use super::click::{Click, ValueOption};
use super::init::one_shot;
use super::operator::OperatorOutput;
use super::operator_dispatch::OperatorContext;
use super::rollback::python_repr;

const SYNC: Click<'static> = Click {
    command: "sync",
    usage: "Usage: gobby sync [OPTIONS]\n",
};
const HELP: &str = concat!(
    "\n  Sync bundled content (skills, prompts, rules, agents, workflows) to the\n",
    "  database.\n\n",
    "  The content is compiled into gdaemon, so there is no integrity check.\n\n",
    "Options:\n",
    "  --force                         Reinstall without asking first.\n",
    "  --verify-only                   Report on the content's integrity, don't sync.\n",
    "  --fail-on-verify                With --verify-only, exit non-zero when\n",
    "                                  integrity verification fails.\n",
    "  --type [agents|prompts|rules|skills|workflows]\n",
    "                                  Sync only specific content types\n",
    "                                  (repeatable).\n",
    "  --verbose                       Show per-type details.\n",
    "  --reinstall [rules|agents|pipelines|variables|all]\n",
    "                                  Hard-delete bundled installed definitions\n",
    "                                  and re-sync that domain.\n",
    "  --help                          Show this message and exit.\n",
);
const TYPES: [&str; 5] = ["agents", "prompts", "rules", "skills", "workflows"];
const REINSTALLS: [&str; 5] = ["rules", "agents", "pipelines", "variables", "all"];

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    match line(arguments) {
        Ok(line) => one_shot(&line, context).await,
        Err(output) => output,
    }
}

fn line(arguments: &[String]) -> Result<Vec<&str>, OperatorOutput> {
    let parsed = SYNC.parse(
        arguments,
        &["--force", "--verify-only", "--fail-on-verify", "--verbose"],
        &[
            ValueOption {
                long: "--type",
                short: None,
            },
            ValueOption {
                long: "--reinstall",
                short: None,
            },
        ],
    )?;
    if parsed.has("--help") {
        return Err(SYNC.help(HELP));
    }
    let mut line = vec!["content-sync"];
    let switches = ["--force", "--verify-only", "--fail-on-verify"];
    line.extend(switches.into_iter().filter(|switch| parsed.has(switch)));
    for value in parsed.values("--type") {
        line.extend(["--type", choice("--type", &TYPES, value)?]);
    }
    if parsed.has("--verbose") {
        line.push("--verbose");
    }
    if let Some(value) = parsed.value("--reinstall") {
        line.extend(["--reinstall", choice("--reinstall", &REINSTALLS, value)?]);
    }
    if !parsed.positions.is_empty() {
        return Err(SYNC.extra_arguments(&parsed.positions));
    }
    Ok(line)
}

/// The listed name that `value` spells in any case.
fn choice(
    option: &str,
    names: &[&'static str],
    value: &str,
) -> Result<&'static str, OperatorOutput> {
    names
        .iter()
        .copied()
        .find(|name| name.eq_ignore_ascii_case(value))
        .ok_or_else(|| {
            SYNC.usage_error(&format!(
                "Invalid value for '{option}': {} is not one of '{}'.",
                python_repr(value),
                names.join("', '")
            ))
        })
}

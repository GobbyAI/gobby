//! Parse the operator verb and forward it to the daemon one-shot.

use super::click::Click;
use super::init::one_shot;
use super::operator::OperatorOutput;
use super::operator_dispatch::OperatorContext;

const BUILD_SWEEP: Click<'static> = Click {
    command: "build-sweep",
    usage: "Usage: gobby build-sweep [OPTIONS]\n",
};
const HELP: &str = concat!(
    "\n  Sweep orphaned cache trees and idle Cargo output in this project's workspaces.\n\n",
    "  Workspace cleanup covers numbered session directories, including history.\n",
    "  Eligible Cargo targets are removed with all profile output, the test SRT\n",
    "  home, and target-triple temporary output. Links are unlinked without following\n",
    "  them. The report lists files directly under each eligible profile. The rotating\n",
    "  current/ directory of a persistent agent is excluded.\n\n",
    "Options:\n",
    "  --apply  Remove eligible build artifacts. Default: report only.\n",
    "  --json   Emit findings as JSON.\n",
    "  --help   Show this message and exit.\n",
);

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let switches = ["--apply", "--json"];
    let parsed = match BUILD_SWEEP.parse(arguments, &switches, &[]) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if parsed.has("--help") {
        return BUILD_SWEEP.help(HELP);
    }
    if !parsed.positions.is_empty() {
        return BUILD_SWEEP.extra_arguments(&parsed.positions);
    }
    let mut line = vec!["build-sweep"];
    line.extend(switches.into_iter().filter(|flag| parsed.has(flag)));
    one_shot(&line, context).await
}

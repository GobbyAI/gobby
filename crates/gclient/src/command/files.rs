use super::click::Click;
use super::operator::OperatorOutput;
use super::operator_dispatch::OperatorContext;

const GROUP: Click<'_> = Click {
    command: "files",
    usage: "Usage: gobby files [OPTIONS] COMMAND [ARGS]...\n",
};
const GROUP_HELP: &str = "\n  Operate on the hub-owned files home.\n\nOptions:\n  --help  Show this message and exit.\n\nCommands:\n  migrate  Move leftover hub files into the provisioned files_home.\n";
const MIGRATE: Click<'_> = Click {
    command: "files migrate",
    usage: "Usage: gobby files migrate [OPTIONS]\n",
};
const MIGRATE_HELP: &str = "\n  Move leftover hub files into the provisioned files_home.\n\nOptions:\n  --help  Show this message and exit.\n";

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let rest = match GROUP.subcommand(arguments, GROUP_HELP) {
        Ok(("migrate", rest)) => rest,
        Ok((name, _)) => return GROUP.unknown_command(name),
        Err(output) => return output,
    };
    let parsed = match MIGRATE.parse(rest, &[], &[]) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if parsed.has("--help") {
        return MIGRATE.help(MIGRATE_HELP);
    }
    if let Err(output) = MIGRATE.exact_positions(&parsed.positions, &[]) {
        return output;
    }

    let exit = match context.gdaemon() {
        Ok(gdaemon) => gdaemon.run(["files-migrate"], &[]).await,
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

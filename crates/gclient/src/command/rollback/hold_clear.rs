//! Operator-owned removal of a generation hold and its task-bound checkout freeze.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::git_child::{run_git, GitExit};
use gobby_core::installed_set::promotion::generations::clear_hold;
use gobby_core::landing_freeze::{read_freeze, write_freeze, FreezeRequest};

use super::{
    escape_terminal_text, failed, misused, opt, parse, printed, python_repr, Context, Kind,
    OperatorOutput, Spec,
};

const HELP: &str = "Usage: gobby rollback hold clear [OPTIONS]

  Clear the stored hold and any task-bound landing freeze of the checkout.

Options:
  --path DIRECTORY  Checkout whose task-bound landing freeze is also cleared.
                    [default: .]
  --help            Show this message and exit.
";
const SPEC: Spec = Spec {
    help: HELP,
    argument: false,
    options: &[opt("--path", Kind::Text, false)],
};

pub(super) fn run(
    context: &Context<'_>,
    arguments: &[String],
    admission: impl FnOnce() -> Option<&'static str>,
) -> OperatorOutput {
    let parsed = match parse(&SPEC, arguments, context.now) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    let checkout = Path::new(parsed.text("--path").unwrap_or("."));
    if let Some(error) = path_error(checkout) {
        let name = python_repr(&checkout.to_string_lossy());
        return misused(
            HELP,
            &format!("Invalid value for '--path': Directory {name} {error}."),
        );
    }
    if let Some(refusal) = admission() {
        return failed(format!("Error: {refusal}\n"));
    }

    let mut output = match clear_hold(context.bin_dir) {
        Ok(true) => printed("Cleared the generation hold.\n".into()),
        Ok(false) => printed("No generation hold was stored.\n".into()),
        Err(error) => {
            return failed(format!(
                "Error: {}\n",
                escape_terminal_text(&error.to_string())
            ))
        }
    };
    let Some(common) = common_dir(checkout) else {
        output.stdout.push_str(
            "Left the landing freeze alone: no checkout freeze was checked, because the path \
             is not inside a git checkout.\n",
        );
        return output;
    };
    let freeze = read_freeze(&common);
    let Some(task) = freeze.task_id.filter(|_| freeze.on) else {
        output
            .stdout
            .push_str("Left the landing freeze alone: it is off or not bound to a task.\n");
        return output;
    };

    let request = FreezeRequest {
        on: false,
        reason: "cleared by gobby rollback hold clear",
        session_id: context.session,
        task_id: None,
    };
    match write_freeze(&common, request) {
        Ok(_) => output.stdout.push_str(&format!(
            "Cleared the landing freeze bound to task {}.\n",
            escape_terminal_text(&task)
        )),
        Err(error) => {
            output.exit = 1;
            output.stderr = format!(
                "Error: Cannot write the landing freeze: {}\n",
                escape_terminal_text(&error.to_string())
            );
        }
    }
    output
}

fn path_error(path: &Path) -> Option<&'static str> {
    match path.metadata() {
        Err(_) => Some("does not exist"),
        Ok(metadata) if !metadata.is_dir() => Some("is a file"),
        Ok(_) if path.read_dir().is_err() => Some("is not readable"),
        Ok(_) => None,
    }
}

fn common_dir(checkout: &Path) -> Option<PathBuf> {
    let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"].map(Into::into);
    let result = run_git(checkout, &args, None, Duration::from_secs(30)).ok()?;
    let stdout = String::from_utf8_lossy(&result.stdout);
    let path = stdout.trim();
    (result.status == GitExit::Code(0) && !path.is_empty()).then(|| PathBuf::from(path))
}

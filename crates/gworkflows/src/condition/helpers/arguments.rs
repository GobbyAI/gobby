//! Dispatch condition helpers that use only their evaluated arguments.

mod shell_review;

use crate::condition::value::Value;
use crate::condition::{Args, HelperError};

pub(crate) fn call_argument_helper(name: &str, args: &Args) -> Option<Result<Value, HelperError>> {
    argument_helper(name).map(|predicate| shell_review::evaluate(args, predicate))
}

pub(crate) fn has_argument_helper(name: &str) -> bool {
    argument_helper(name).is_some()
}

fn argument_helper(name: &str) -> Option<fn(&[String]) -> bool> {
    let predicate: fn(&[String]) -> bool = match name {
        "shell_command_consumes_code_review" => shell_review::git,
        "shell_command_invokes_gcode" => shell_review::gcode,
        "shell_command_runs_ocr_review" => shell_review::ocr,
        _ => return None,
    };
    Some(predicate)
}

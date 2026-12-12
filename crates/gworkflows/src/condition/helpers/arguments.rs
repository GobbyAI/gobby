//! Dispatch condition helpers that use only their evaluated arguments.

mod shell_review;

use crate::condition::value::Value;
use crate::condition::{Args, HelperError};

pub(crate) fn call_argument_helper(name: &str, args: &Args) -> Option<Result<Value, HelperError>> {
    let result = match name {
        "shell_command_consumes_code_review" => shell_review::evaluate(args, shell_review::git),
        "shell_command_invokes_gcode" => shell_review::evaluate(args, shell_review::gcode),
        "shell_command_runs_ocr_review" => shell_review::evaluate(args, shell_review::ocr),
        _ => return None,
    };
    Some(result)
}

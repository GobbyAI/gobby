use std::ffi::OsString;

use gobby_runtime::pystr::format_g;

use super::{Invocation, Output, compose_prompt, model_arg};
use crate::llm::{GenerationError, TextGenerationRequest};

pub(super) fn prepare(
    request: &TextGenerationRequest,
    model: Option<&str>,
    effort: Option<&str>,
    timeout_seconds: f64,
) -> Result<Invocation, GenerationError> {
    let mut args = vec![
        OsString::from("--print-timeout"),
        OsString::from(format!("{}s", format_g(timeout_seconds))),
    ];
    model_arg(&mut args, model);
    if let Some(effort) = effort {
        args.extend(["--effort".into(), effort.into()]);
    }
    args.extend([
        OsString::from("--print"),
        compose_prompt(request, true).into(),
    ]);
    Ok(Invocation {
        args,
        stdin: None,
        stage: None,
        output: Output::NonemptyStdout,
    })
}

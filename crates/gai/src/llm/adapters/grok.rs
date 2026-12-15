use std::ffi::OsString;

use super::{Invocation, Output, compose_prompt, model_arg};
use crate::llm::TextGenerationRequest;

pub(super) fn prepare(
    request: &TextGenerationRequest,
    model: Option<&str>,
    effort: Option<&str>,
) -> Invocation {
    let mut args = vec![OsString::from("--output-format"), OsString::from("plain")];
    model_arg(&mut args, model);
    if let Some(effort) = effort {
        args.extend(["--reasoning-effort".into(), effort.into()]);
    }
    args.extend([
        OsString::from("--single"),
        compose_prompt(request, true).into(),
    ]);
    Invocation {
        args,
        stdin: None,
        stage: None,
        output: Output::Stdout,
    }
}

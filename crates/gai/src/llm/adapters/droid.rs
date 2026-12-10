use std::ffi::OsString;

use super::{Invocation, Output, compose_prompt, model_arg};
use crate::llm::TextGenerationRequest;

pub(super) fn prepare(request: &TextGenerationRequest, model: Option<&str>) -> Invocation {
    let mut args = ["exec", "--output-format", "text"]
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    model_arg(&mut args, model);
    args.push(compose_prompt(request, false).into());
    Invocation {
        args,
        stdin: None,
        stage: None,
        output: Output::Stdout,
    }
}

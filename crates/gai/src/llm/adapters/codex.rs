use std::ffi::OsString;
use std::path::Path;

use super::{Invocation, Output, compose_prompt, model_arg};
use crate::llm::TextGenerationRequest;

pub(super) fn prepare(
    request: &TextGenerationRequest,
    model: Option<&str>,
    cwd: &Path,
) -> Invocation {
    let output = cwd.join("last-message.txt");
    let mut args = vec![
        OsString::from("exec"),
        OsString::from("--output-last-message"),
        output.clone().into_os_string(),
    ];
    model_arg(&mut args, model);
    args.push(OsString::from("-"));
    Invocation {
        args,
        stdin: Some(compose_prompt(request, true).into_bytes()),
        stage: None,
        output: Output::LastMessage(output),
    }
}

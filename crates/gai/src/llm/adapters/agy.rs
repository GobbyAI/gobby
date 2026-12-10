use std::ffi::OsString;

use gobby_runtime::pystr::format_g;

use super::{Invocation, Output, compose_prompt, model_arg};
use crate::llm::{GenerationError, TextGenerationRequest};

// Python's provider_model_defaults.py:66-198, default-effort display only.
fn default_display(model: &str) -> Result<&'static str, GenerationError> {
    match model {
        "gemini-3.7-flash" => Ok("Gemini 3.7 Flash (Medium)"),
        "gemini-3.6-flash" => Ok("Gemini 3.6 Flash (Medium)"),
        "gemini-3.5-flash" => Ok("Gemini 3.5 Flash (Medium)"),
        "gemini-3.1-pro" => Ok("Gemini 3.1 Pro (High)"),
        "claude-sonnet-4-6" => Ok("Claude Sonnet 4.6 (Thinking)"),
        "claude-opus-4-6" => Ok("Claude Opus 4.6 (Thinking)"),
        "gpt-oss-120b" => Ok("GPT-OSS 120B (Medium)"),
        _ => Err(GenerationError::Failed("Unknown Antigravity model".into())),
    }
}

pub(super) fn prepare(
    request: &TextGenerationRequest,
    model: Option<&str>,
    timeout_seconds: f64,
) -> Result<Invocation, GenerationError> {
    let mut args = vec![
        OsString::from("--print-timeout"),
        OsString::from(format!("{}s", format_g(timeout_seconds))),
    ];
    let display = model.map(default_display).transpose()?;
    model_arg(&mut args, display);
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

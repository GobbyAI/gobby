//! Provider-specific ordinary one-shot generation contracts.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::generation::{GenerationError, TextGenerationRequest, TextResult};

mod agy;
pub(super) mod claude;
pub(super) mod codex;
pub(super) mod codex_images;
mod droid;
pub(super) mod env;
mod grok;

const ONE_SHOT_DIRECTIVE: &str = "Non-interactive one-shot request: answer directly from the information \
    in this prompt. Do not use tools, run commands, read or write files, or \
    explore the workspace; any tool request will be denied. Do not narrate \
    plans or actions. Reply with only the requested output.";

pub(super) struct Invocation {
    pub args: Vec<OsString>,
    pub stdin: Option<Vec<u8>>,
    /// Input held back until a matching stdout line arrives; `stdin` is then the first chunk.
    pub stage: Option<gobby_core::child::StagedInput>,
    pub output: Output,
}

pub(super) enum Output {
    Stdout,
    LastMessage(PathBuf),
    NonemptyStdout,
    ClaudeResult,
}

impl Output {
    pub fn finish(self, stdout: &[u8]) -> Result<TextResult, GenerationError> {
        let (text, nonempty) = match self {
            Self::LastMessage(path) => (
                std::fs::read_to_string(path).map_err(|error| {
                    GenerationError::Failed(format!("Could not read generation result: {error}"))
                })?,
                false,
            ),
            Self::Stdout => (String::from_utf8_lossy(stdout).into_owned(), false),
            Self::NonemptyStdout => (String::from_utf8_lossy(stdout).into_owned(), true),
            Self::ClaudeResult => return claude::finish(stdout),
        };
        let text = text.trim().to_owned();
        if nonempty && text.is_empty() {
            return Err(GenerationError::Failed(
                "Antigravity CLI returned empty stdout".into(),
            ));
        }
        Ok(TextResult { text, usage: None })
    }
}

pub(super) fn supports(provider: &str) -> bool {
    matches!(provider, "claude" | "codex" | "droid" | "grok" | "agy")
}

pub(super) fn prepare(
    provider: &str,
    request: &TextGenerationRequest,
    (model, effort): (Option<&str>, Option<&str>),
    cwd: &Path,
    timeout_seconds: f64,
    overrides: Option<&[String]>,
    image_paths: &[PathBuf],
) -> Result<Invocation, GenerationError> {
    match provider {
        "codex" => Ok(codex::prepare(
            request,
            model,
            effort,
            cwd,
            overrides,
            image_paths,
        )),
        "droid" => Ok(droid::prepare(request, model, effort)),
        "grok" => Ok(grok::prepare(request, model, effort)),
        "agy" => agy::prepare(request, model, effort, timeout_seconds),
        "claude" => claude::prepare(request, model, effort),
        _ => Err(GenerationError::Failed(
            "No native CLI adapter registered".into(),
        )),
    }
}

fn compose_prompt(request: &TextGenerationRequest, directive: bool) -> String {
    let system = request
        .system_prompt
        .as_deref()
        .filter(|text| !text.is_empty());
    match (system, directive) {
        (Some(system), true) => format!("{system}\n\n{ONE_SHOT_DIRECTIVE}\n\n{}", request.prompt),
        (None, true) => format!("{ONE_SHOT_DIRECTIVE}\n\n{}", request.prompt),
        (Some(system), false) => format!("{system}\n\n{}", request.prompt),
        (None, false) => request.prompt.clone(),
    }
}

fn model_arg(args: &mut Vec<OsString>, model: Option<&str>) {
    if let Some(model) = model.filter(|model| !model.is_empty()) {
        args.extend([OsString::from("--model"), OsString::from(model)]);
    }
}

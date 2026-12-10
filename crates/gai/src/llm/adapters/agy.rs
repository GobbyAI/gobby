use std::ffi::OsString;

use gobby_runtime::pystr::{format_g, repr};

use super::{Invocation, Output, compose_prompt, model_arg};
use crate::llm::{GenerationError, TextGenerationRequest};

// Python's provider_model_defaults.py:66-198 and _agy_models.py:57-89.
struct DisplayModel {
    id: &'static str,
    default_effort: &'static str,
    displays: &'static [(&'static str, &'static str)],
}

const DISPLAY_MODELS: &[DisplayModel] = &[
    DisplayModel {
        id: "gemini-3.7-flash",
        default_effort: "medium",
        displays: &[
            ("high", "Gemini 3.7 Flash (High)"),
            ("low", "Gemini 3.7 Flash (Low)"),
            ("medium", "Gemini 3.7 Flash (Medium)"),
        ],
    },
    DisplayModel {
        id: "gemini-3.6-flash",
        default_effort: "medium",
        displays: &[
            ("high", "Gemini 3.6 Flash (High)"),
            ("low", "Gemini 3.6 Flash (Low)"),
            ("medium", "Gemini 3.6 Flash (Medium)"),
        ],
    },
    DisplayModel {
        id: "gemini-3.5-flash",
        default_effort: "medium",
        displays: &[
            ("high", "Gemini 3.5 Flash (High)"),
            ("low", "Gemini 3.5 Flash (Low)"),
            ("medium", "Gemini 3.5 Flash (Medium)"),
        ],
    },
    DisplayModel {
        id: "gemini-3.1-pro",
        default_effort: "high",
        displays: &[
            ("high", "Gemini 3.1 Pro (High)"),
            ("low", "Gemini 3.1 Pro (Low)"),
        ],
    },
    DisplayModel {
        id: "claude-sonnet-4-6",
        default_effort: "high",
        displays: &[("high", "Claude Sonnet 4.6 (Thinking)")],
    },
    DisplayModel {
        id: "claude-opus-4-6",
        default_effort: "high",
        displays: &[("high", "Claude Opus 4.6 (Thinking)")],
    },
    DisplayModel {
        id: "gpt-oss-120b",
        default_effort: "medium",
        displays: &[("medium", "GPT-OSS 120B (Medium)")],
    },
];

fn resolve_display(model: &str, effort: Option<&str>) -> Result<&'static str, GenerationError> {
    let entry = DISPLAY_MODELS
        .iter()
        .find(|entry| entry.id == model)
        .ok_or_else(|| GenerationError::Failed("Unknown Antigravity model".into()))?;
    let requested = effort.unwrap_or(entry.default_effort);
    entry
        .displays
        .iter()
        .find_map(|&(candidate, display)| (candidate == requested).then_some(display))
        .ok_or_else(|| {
            let accepted = entry
                .displays
                .iter()
                .map(|&(effort, _)| effort)
                .collect::<Vec<_>>()
                .join(", ");
            GenerationError::ReasoningRejected(format!(
                "Unsupported Antigravity reasoning_effort {} for model {}; accepted: {accepted}",
                repr(requested),
                repr(model)
            ))
        })
}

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
    let display = model
        .map(|model| resolve_display(model, effort))
        .transpose()?;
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

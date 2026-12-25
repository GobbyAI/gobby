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
    args.extend(
        [
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ]
        .map(OsString::from),
    );
    let content = compose_prompt(request, true);
    let mut stdin =
        serde_json::to_vec(&serde_json::json!({"event": "user", "message": {"content": content}}))
            .map_err(|_| {
                GenerationError::Failed("Could not encode the Antigravity prompt".into())
            })?;
    stdin.push(b'\n');
    Ok(Invocation {
        args,
        stdin: Some(stdin),
        stage: None,
        output: Output::AgyResult,
    })
}

pub(super) fn finish(stdout: &[u8]) -> Result<String, GenerationError> {
    let invalid =
        || GenerationError::Failed("Antigravity CLI returned an invalid result stream".into());
    let stdout = std::str::from_utf8(stdout).map_err(|_| invalid())?;
    let mut answer = None;
    for line in stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let event: serde_json::Value = serde_json::from_str(line).map_err(|_| invalid())?;
        match event.get("event").and_then(serde_json::Value::as_str) {
            Some("error") => return Err(invalid()),
            Some("result") => {
                let result = &event["result"];
                if result["status"].as_str() != Some("SUCCESS") || answer.is_some() {
                    return Err(invalid());
                }
                answer = Some(
                    result["response"]
                        .as_str()
                        .filter(|text| !text.trim().is_empty())
                        .ok_or_else(invalid)?
                        .to_owned(),
                );
            }
            Some(_) => {}
            None => return Err(invalid()),
        }
    }
    answer.ok_or_else(invalid)
}

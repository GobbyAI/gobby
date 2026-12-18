//! `POST /api/projects/{project_id}/verification/refresh`: refresh the verification section of
//! the project's checkout on this machine, as `gobby projects refresh-verification --json` does.
//!
//! The text-generation call runs between prepare and publish, never under the metadata guard,
//! and its reply is validated as data against deterministic evidence: nothing is executed.

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Response, StatusCode};
use gobby_ai::llm::GenerationError;
use gobby_core::route_family::ProxiedCheck;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::checkouts::{CheckoutMutationError, project_deleted};
use super::{MUTATION_BODY_LIMIT, mutation_access, reply};
use crate::checkout_files::checkout_root;
use crate::checkout_write::{read_bounded_object, validation};
use crate::services::ProjectServices;
use crate::verification::{
    RefreshError, Synthesis, VerificationCandidate, VerificationRefresh, current_verification,
};

const SUFFIX: &str = "/verification/refresh";
const FIELDS: [&str; 4] = ["fix", "ai", "profile", "candidates"];
const SETTINGS: &str = "project_verification_synthesis";
const DEFAULT_PROFILE: &str = "feature_mid";
const DEFAULT_THRESHOLD: f64 = 0.75;
const NO_SERVICE: &str = "No text generation service is available.";
const NO_ACCEPTED: &str = "AI verification synthesis returned no accepted commands.";
/// The whole public text of an internal generation failure; its detail never leaves.
const FAILED: &str = "AI verification synthesis failed.";

type Refusal = Box<Response<Body>>;

/// The project id in a refresh path, or `None` for every other path.
pub(crate) fn project_in_path(path: &str) -> Option<&str> {
    path.strip_prefix(super::BELOW)?
        .strip_suffix(SUFFIX)
        .filter(|id| !id.is_empty() && !id.contains('/'))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Auto,
    On,
    Off,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

/// The CLI's options: `--fix`, `--ai`, `--profile` and each `--candidate`.
struct Options {
    fix: bool,
    mode: Mode,
    profile: Option<String>,
    models: Option<Vec<String>>,
}

struct Ai {
    mode: Mode,
    used: bool,
    error: Option<String>,
}

pub(crate) async fn serve(
    services: Option<&ProjectServices>,
    parts: &Parts,
    body: Body,
    project: String,
) -> Response<Body> {
    refresh(services, parts, body, &project)
        .await
        .unwrap_or_else(|refusal| *refusal)
}

async fn refresh(
    services: Option<&ProjectServices>,
    parts: &Parts,
    body: Body,
    project: &str,
) -> Result<Response<Body>, Refusal> {
    let (services, pool) = mutation_access(services, parts).await?;
    let body = read_bounded_object(&parts.headers, body, MUTATION_BODY_LIMIT).await?;
    let options = options(&body).map_err(|errors| validation(json!(errors)))?;
    let root = checkout_root(services, project).await?;
    let id = Uuid::parse_str(project)
        .map_err(|_| Box::new(CheckoutMutationError::ProjectNotFound.into_response()))?;
    if project_deleted(pool, id)
        .await
        .map_err(|error| Box::new(error.into_response()))?
    {
        return Err(conflict(
            "SoftDeletedProjectRejectedError",
            format!("project {project} is soft-deleted"),
        ));
    }

    let path = PathBuf::from(&root);
    let mut refresh =
        tokio::task::spawn_blocking(move || VerificationRefresh::prepare(&path, Synthesis::Off))
            .await
            .map_err(|error| internal(&error))?
            .map_err(|error| refused(&root, error))?;
    let ai = synthesize(services, &mut refresh, &options).await?;
    let changed = refresh.changed();
    let (refresh, written) = if options.fix && changed {
        let (refresh, published) = tokio::task::spawn_blocking(move || {
            let published = refresh.publish();
            (refresh, published)
        })
        .await
        .map_err(|error| internal(&error))?;
        (refresh, published.map_err(|error| refused(&root, error))?)
    } else {
        (refresh, false)
    };
    Ok(reply(
        StatusCode::OK,
        &payload(&refresh, changed, written, &ai),
    ))
}

/// Python's `refresh_project_verification` AI branch: `auto` reports a failure and falls back
/// to the deterministic selection; `on` refuses.
async fn synthesize(
    services: &ProjectServices,
    refresh: &mut VerificationRefresh,
    options: &Options,
) -> Result<Ai, Refusal> {
    let mode = options.mode;
    let mut ai = Ai {
        mode,
        used: false,
        error: None,
    };
    if mode == Mode::Off {
        return Ok(ai);
    }
    let Some(service) = services.text_generation() else {
        if mode == Mode::On {
            return Err(ai_refused(NO_SERVICE));
        }
        ai.error = Some(NO_SERVICE.to_owned());
        return Ok(ai);
    };
    let (profile, models, threshold) = settings(services, options);
    let request = refresh.synthesis_request(&profile, &models, threshold);
    let response = match service.generate_json(request).await {
        Ok(response) => Value::Object(response),
        Err(error) => {
            let public = match &error {
                GenerationError::Failed(_) => None,
                GenerationError::Unavailable(unavailable) => Some(unavailable.message()),
                GenerationError::Rejected(message)
                | GenerationError::ReasoningRejected(message) => Some(message.clone()),
            };
            if mode == Mode::On {
                return Err(ai_refused(&public.map_or_else(
                    || FAILED.to_owned(),
                    |text| format!("AI verification synthesis failed: {text}"),
                )));
            }
            ai.error = Some(public.unwrap_or_else(|| FAILED.to_owned()));
            return Ok(ai);
        }
    };
    let synthesis = if mode == Mode::On {
        Synthesis::Required {
            response: &response,
            confidence_threshold: threshold,
        }
    } else {
        Synthesis::Auto {
            response: Some(&response),
            confidence_threshold: threshold,
        }
    };
    if let Err(error) = refresh.apply_synthesis(synthesis) {
        return Err(refused(&refresh.root().to_string_lossy(), error));
    }
    ai.used = true;
    Ok(ai)
}

/// The configured profile, candidates and threshold, with the CLI's overrides: a profile
/// clears the configured candidates unless candidates are also given.
fn settings(services: &ProjectServices, options: &Options) -> (String, Vec<String>, f64) {
    let values = services.config_epoch().active_values;
    let setting = |leaf: &str| values.get(&format!("{SETTINGS}.{leaf}"));
    let mut profile = setting("profile")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_PROFILE)
        .to_owned();
    let mut models: Vec<String> = setting("candidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| model.as_str().map(str::to_owned))
        .collect();
    let threshold = setting("confidence_threshold")
        .and_then(Value::as_f64)
        .filter(|threshold| (0.0..=1.0).contains(threshold))
        .unwrap_or(DEFAULT_THRESHOLD);
    if let Some(chosen) = &options.profile {
        profile.clone_from(chosen);
        models.clear();
    }
    if let Some(chosen) = &options.models {
        models.clone_from(chosen);
    }
    (profile, models, threshold)
}

fn payload(refresh: &VerificationRefresh, changed: bool, written: bool, ai: &Ai) -> Value {
    json!({
        "project_path": refresh.root().to_string_lossy(),
        "project_json": refresh.root().join(".gobby/project.json").to_string_lossy(),
        "changed": changed,
        "written": written,
        "warnings": refresh.warnings(),
        "ai": {
            "mode": ai.mode.as_str(),
            "used": ai.used,
            "error": ai.error,
            "rejected": refresh.rejected(),
        },
        "before": refresh.before(),
        "after": refresh.after(),
        "diff": refresh.diff(),
        "candidates": refresh
            .candidates()
            .iter()
            .map(VerificationCandidate::to_prompt)
            .collect::<Vec<_>>(),
    })
}

/// Validates the body as a model with `extra="forbid"` would, every error at once.
fn options(body: &Map<String, Value>) -> Result<Options, Vec<Value>> {
    let mut errors = Vec::new();
    let mut options = Options {
        fix: false,
        mode: Mode::Auto,
        profile: None,
        models: None,
    };
    if let Some(value) = body.get("fix") {
        match boolean(value) {
            Ok(fix) => options.fix = fix,
            Err((kind, message)) => errors.push(error(&["fix"], kind, message, value)),
        }
    }
    if let Some(value) = body.get("ai") {
        match value.as_str() {
            Some("auto") => options.mode = Mode::Auto,
            Some("on") => options.mode = Mode::On,
            Some("off") => options.mode = Mode::Off,
            _ => {
                let mut literal = error(
                    &["ai"],
                    "literal_error",
                    "Input should be 'auto', 'on' or 'off'",
                    value,
                );
                literal["ctx"] = json!({"expected": "'auto', 'on' or 'off'"});
                errors.push(literal);
            }
        }
    }
    match body.get("profile") {
        None | Some(Value::Null) => {}
        Some(Value::String(profile)) => options.profile = Some(profile.clone()),
        Some(value) => errors.push(string_error(&["profile"], value)),
    }
    match body.get("candidates") {
        None | Some(Value::Null) => {}
        Some(Value::Array(values)) => {
            let mut models = Vec::new();
            for (index, value) in values.iter().enumerate() {
                match value {
                    Value::String(model) => models.push(model.clone()),
                    value => errors.push(string_error(&["candidates", &index.to_string()], value)),
                }
            }
            options.models = Some(models);
        }
        Some(value) => errors.push(error(
            &["candidates"],
            "list_type",
            "Input should be a valid list",
            value,
        )),
    }
    for (key, value) in body
        .iter()
        .filter(|(key, _)| !FIELDS.contains(&key.as_str()))
    {
        errors.push(error(
            &[key],
            "extra_forbidden",
            "Extra inputs are not permitted",
            value,
        ));
    }
    if errors.is_empty() {
        Ok(options)
    } else {
        Err(errors)
    }
}

/// Lax boolean parsing: a boolean, `0`/`1`, or one of the accepted words.
fn boolean(value: &Value) -> Result<bool, (&'static str, &'static str)> {
    const PARSING: (&str, &str) = (
        "bool_parsing",
        "Input should be a valid boolean, unable to interpret input",
    );
    match value {
        Value::Bool(flag) => Ok(*flag),
        Value::Number(number) => match number.as_f64() {
            Some(0.0) => Ok(false),
            Some(1.0) => Ok(true),
            _ => Err(PARSING),
        },
        Value::String(text) => match text.to_ascii_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Ok(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true),
            _ => Err(PARSING),
        },
        _ => Err(("bool_type", "Input should be a valid boolean")),
    }
}

fn string_error(location: &[&str], value: &Value) -> Value {
    error(
        location,
        "string_type",
        "Input should be a valid string",
        value,
    )
}

/// One error entry; a location part that is an index is a number, as for a list item.
fn error(location: &[&str], kind: &str, message: &str, input: &Value) -> Value {
    let mut loc = vec![json!("body")];
    loc.extend(location.iter().map(|part| match part.parse::<u64>() {
        Ok(index) => json!(index),
        Err(_) => json!(part),
    }));
    json!({"type": kind, "loc": loc, "msg": message, "input": input})
}

fn conflict(kind: &'static str, message: String) -> Refusal {
    Box::new(CheckoutMutationError::Conflict(kind, message).into_response())
}

fn internal(error: &impl std::fmt::Display) -> Refusal {
    Box::new(CheckoutMutationError::Internal(error.to_string()).into_response())
}

/// The CLI's `{"error": message}` for a refusal Python raises as an AI or read error.
fn ai_refused(message: &str) -> Refusal {
    Box::new(reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"error": message}),
    ))
}

fn refused(root: &str, error: RefreshError) -> Refusal {
    let marker = Path::new(root).join(".gobby/project.json");
    match error {
        RefreshError::MarkerMissing => conflict(
            "ProjectMarkerMissingError",
            format!("No .gobby/project.json found in {root}."),
        ),
        RefreshError::ProjectChanged => conflict(
            "MarkerMismatchError",
            format!("checkout or project marker at {root} changed during refresh"),
        ),
        RefreshError::NoAcceptedSynthesis => ai_refused(NO_ACCEPTED),
        RefreshError::Metadata(refusal) => ai_refused(&format!(
            "Refusing to update {}: {refusal:?}",
            marker.display()
        )),
        RefreshError::Io(error) => {
            ai_refused(&format!("Refusing to update {}: {error}", marker.display()))
        }
    }
}

/// Checks a proxied refresh without mutating anything: when the reply says it wrote, the
/// request asked for a write and the checkout's verification section is the reply's `after`.
pub(crate) async fn check_proxied(
    services: &ProjectServices,
    request: &[u8],
    project: &str,
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    if status != StatusCode::OK {
        return ProxiedCheck::Skipped;
    }
    let Ok(reply) = serde_json::from_slice::<Value>(response) else {
        return ProxiedCheck::Mismatch("response is not JSON".to_owned());
    };
    if reply["written"] != Value::Bool(true) {
        return ProxiedCheck::Skipped;
    }
    let fix = serde_json::from_slice::<Value>(request)
        .ok()
        .and_then(|body| boolean(&body["fix"]).ok());
    if fix != Some(true) {
        return ProxiedCheck::Mismatch("/written".to_owned());
    }
    let Ok(root) = checkout_root(services, project).await else {
        return ProxiedCheck::Skipped;
    };
    let current = tokio::task::spawn_blocking(move || current_verification(Path::new(&root)))
        .await
        .ok()
        .flatten();
    if current.as_ref() == Some(&reply["after"]) {
        ProxiedCheck::Verified
    } else {
        ProxiedCheck::Mismatch("/after".to_owned())
    }
}

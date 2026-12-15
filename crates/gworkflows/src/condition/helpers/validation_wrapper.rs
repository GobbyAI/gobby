use gobby_runtime::classifier::{ValidationDetectionConfig, classify_validation_command};
use serde_json::{Map, Value as Json};
use uuid::Uuid;

use super::bind_with;
use crate::condition::value::Value;
use crate::condition::{Args, HelperError};
use crate::evidence::command_equivalence::wrapper_reason;
use crate::evidence::launchers::normalize_validation_evidence_command;
use crate::normalize::pyre::py_strip;
use crate::seams::{CheckoutReads, NodeCheckoutBackend};

pub(crate) fn with_checkout<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    project: Option<Uuid>,
    args: &Args,
    resolve_config: impl FnOnce(&Map<String, Json>) -> Result<ValidationDetectionConfig, HelperError>,
) -> Result<Value, HelperError> {
    let Some((command, reason)) = wrapped_command(args)? else {
        return Ok(Value::None);
    };
    let project = project.ok_or(HelperError::UnavailableReader)?;
    let marker = reads
        .admitted_local_project_marker(project)
        .map_err(|_| HelperError::UnavailableReader)?
        .ok_or(HelperError::UnavailableReader)?;
    let config = resolve_config(&marker)?;
    Ok(classify_validation_command(&command, Some(&config))
        .map_or(Value::None, |_| Value::Str(reason.into())))
}

pub(crate) fn without_checkout(args: &Args) -> Result<Value, HelperError> {
    match wrapped_command(args)? {
        Some(_) => Err(HelperError::UnavailableReader),
        None => Ok(Value::None),
    }
}

fn wrapped_command(args: &Args) -> Result<Option<(String, String)>, HelperError> {
    let [Value::Str(command)] = bind_with(args, &["command"], 1)? else {
        return Ok(None);
    };
    if py_strip(&command).is_empty() {
        return Ok(None);
    }
    let command = normalize_validation_evidence_command(&command, None);
    Ok(wrapper_reason(&command).map(|reason| (command, reason)))
}

//! Session-reference normalization and the wrapper-originator fence.

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::{HookEvent, HookEventType};
use serde_json::{Map, Value};

use crate::envelope::python_strip;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RefResolutionError {
    NotResolved,
    Unavailable,
}

#[derive(Clone, Copy)]
pub enum RefUsage {
    Originator,
    Target,
}

/// The session owner resolves references in the admitted project context.
pub trait SessionRefResolver: Send + Sync {
    fn resolve<'a>(
        &'a self,
        reference: &'a str,
        project_id: Option<&'a str>,
        usage: RefUsage,
    ) -> BoxFut<'a, Result<String, RefResolutionError>>;
}

/// Normalize eligible wrapper/nested session refs, then refuse a foreign wrapper.
/// The caller supplies only the canonical, machine-bound platform session ID.
pub fn prepare_session_refs<'a>(
    event: &'a mut HookEvent,
    own_session: Option<&'a str>,
    resolver: Option<&'a dyn SessionRefResolver>,
) -> BoxFut<'a, Option<String>> {
    Box::pin(async move {
        let resolver = resolver?;
        if event.event_type != HookEventType::BeforeTool {
            return None;
        }
        let tool = event.data.get("tool_name").and_then(Value::as_str)?;
        if !tool.starts_with("mcp__gobby__")
            || matches!(
                tool,
                "mcp__gobby__set_variable" | "mcp__gobby__get_variable"
            )
        {
            return None;
        }
        let wrapper = tool == "mcp__gobby__call_tool";
        let project = event.project_id.as_deref();
        let input = event
            .data
            .get_mut("tool_input")
            .and_then(Value::as_object_mut)?;
        normalize_session_ref(input, project, resolver, RefUsage::Originator).await;
        if wrapper
            && let Some(arguments) = input.get_mut("arguments").and_then(Value::as_object_mut)
        {
            normalize_session_ref(arguments, project, resolver, RefUsage::Target).await;
        }
        let own = own_session.filter(|own| !own.is_empty())?;
        let reference = input.get("session_id").and_then(Value::as_str)?;
        let trimmed = python_strip(reference);
        if trimmed.is_empty() || reference == own {
            return None;
        }
        match resolver
            .resolve(trimmed, project, RefUsage::Originator)
            .await
        {
            Ok(resolved) if resolved == own => return None,
            Ok(_) => {}
            Err(_) => tracing::debug!("Originator session ref did not resolve"),
        }
        Some(format!(
            "session_id {} does not name this session ({own}). A session may originate Gobby MCP calls only as itself: pass your own session_id or omit it, and name another session only inside arguments.",
            repr_reference(reference),
        ))
    })
}

async fn normalize_session_ref(
    input: &mut Map<String, Value>,
    project: Option<&str>,
    resolver: &dyn SessionRefResolver,
    usage: RefUsage,
) {
    let Some(reference) = input
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|reference| is_alias(reference))
    else {
        return;
    };
    match resolver.resolve(reference, project, usage).await {
        Ok(resolved) if resolved != reference => {
            input.insert("session_id".into(), Value::String(resolved));
        }
        Ok(_) => {}
        Err(RefResolutionError::NotResolved) => tracing::debug!("Could not resolve session ref"),
        Err(RefResolutionError::Unavailable) => {
            tracing::warn!("Unexpected error resolving session ref")
        }
    }
}

fn ascii_digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_alias(reference: &str) -> bool {
    ascii_digits(reference.strip_prefix('#').unwrap_or(reference))
        || reference.rsplit_once('#').is_some_and(|(project, number)| {
            project.chars().next().is_some_and(|first| {
                first != '#' && !first.is_whitespace() && !('\u{1c}'..='\u{1f}').contains(&first)
            }) && !project.contains('\n')
                && ascii_digits(number)
        })
}

// Python's repr uses single quotes unless double quotes avoid an escape.
// Unicode nonprintable categories outside control characters remain unpinned.
fn repr_reference(reference: &str) -> String {
    let quote = if reference.contains('\'') && !reference.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut result = String::with_capacity(reference.len() + 2);
    result.push(quote);
    for character in reference.chars() {
        match character {
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            '\\' => result.push_str("\\\\"),
            character if character == quote => {
                result.push('\\');
                result.push(character);
            }
            character if character.is_control() => {
                result.push_str(&format!("\\x{:02x}", u32::from(character)))
            }
            character => result.push(character),
        }
    }
    result.push(quote);
    result
}

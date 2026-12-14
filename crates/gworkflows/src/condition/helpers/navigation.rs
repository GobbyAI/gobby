use serde_json::{Map, Value as Json};

use super::{Args, HelperError, Value, bind_with, text};
use crate::condition::value::{Dict, truthy};
use crate::matching::navigation::recovery;
use crate::seams::{CheckoutReads, NodeCheckoutBackend};

const SEGMENTS: &str = "canonical_code_navigation_segments";
const PATHS: &str = "canonical_file_paths";
const CANDIDATES: &str = "canonical_code_navigation_ignore_candidates";
const OPERATION: &str = "canonical_code_navigation_action";

pub(crate) fn navigation_requires_index<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    variables: &Map<String, Json>,
    args: &Args,
) -> Result<Value, HelperError> {
    let [data, action, broad_only] = bind_with(args, &["data", "action", "broad_only"], 1)?;
    let Value::Dict(data) = data else {
        return Err(HelperError::Exception);
    };
    let event = project_event(&data);
    let action = match &action {
        Value::None => None,
        Value::Str(action) => Some(Json::String(action.to_string())),
        // Preserve a supplied nontext filter without converting its unused contents.
        _ => Some(Json::Bool(false)),
    };
    recovery::navigation_requires_index(
        reads,
        &event,
        variables,
        action.as_ref(),
        truthy(&broad_only),
    )
    .map(Value::Bool)
    .map_err(|_| HelperError::Exception)
}

fn project_event(data: &Dict) -> Map<String, Json> {
    let mut event = project_segment(data);
    for (name, value) in data.iter() {
        match text(name) {
            Some(key @ ("cwd" | "project_path")) => {
                if let Value::Str(value) = value {
                    event.insert(key.to_owned(), Json::String(value.to_string()));
                }
            }
            Some("tool_input") => {
                if let Value::Dict(input) = value {
                    let base_dirs = input.iter().filter_map(|(name, value)| {
                        let key @ ("workdir" | "cwd") = text(name)? else {
                            return None;
                        };
                        text(value).map(|path| (key.to_owned(), Json::String(path.to_owned())))
                    });
                    event.insert("tool_input".to_owned(), Json::Object(base_dirs.collect()));
                }
            }
            Some(SEGMENTS) => {
                let segments = match value {
                    Value::List(items) | Value::Tuple(items) => items
                        .iter()
                        .map(|item| match item {
                            Value::Dict(segment) => Json::Object(project_segment(segment)),
                            _ => Json::Null,
                        })
                        .collect(),
                    _ if truthy(value) => vec![Json::Null],
                    _ => Vec::new(),
                };
                event.insert(SEGMENTS.to_owned(), Json::Array(segments));
            }
            _ => {}
        }
    }
    event
}

fn project_segment(segment: &Dict) -> Map<String, Json> {
    segment
        .iter()
        .filter_map(|(name, value)| {
            let key = text(name)?;
            let projected = match key {
                OPERATION => match value {
                    Value::Str(operation) => Json::String(operation.to_string()),
                    // Empty values mean there is no operation. A nonempty nontext
                    // operation remains present so the predicate can reject it.
                    _ if truthy(value) => Json::Bool(false),
                    _ => return None,
                },
                "canonical_source_read_scope" => Json::String(text(value)?.to_owned()),
                "canonical_code_navigation_broad"
                | "canonical_code_index_navigation"
                | "canonical_code_navigation_script_execution"
                | "canonical_search_revision_scoped"
                | "canonical_code_navigation_gcode_supported" => Json::Bool(truthy(value)),
                "canonical_code_navigation_repo_scope"
                | "canonical_code_navigation_checkout_scope" => {
                    Json::Bool(!matches!(value, Value::Bool(false)))
                }
                PATHS => match value {
                    Value::List(items) | Value::Tuple(items) => project_paths(items),
                    _ if truthy(value) => Json::Bool(true),
                    _ => return None,
                },
                CANDIDATES => match value {
                    Value::List(items) => project_paths(items),
                    // A non-list does not trigger the current segment's ignore lookup.
                    // A truthy non-list encountered in the all-segments scan is malformed.
                    _ if truthy(value) => Json::Bool(true),
                    _ => return None,
                },
                _ => return None,
            };
            Some((key.to_owned(), projected))
        })
        .collect()
}

fn project_paths(items: &[Value]) -> Json {
    Json::Array(
        items
            .iter()
            .map(|item| match item {
                Value::Str(path) => Json::String(path.to_string()),
                _ => Json::Null,
            })
            .collect(),
    )
}

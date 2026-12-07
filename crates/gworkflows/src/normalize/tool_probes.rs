//! JSON probes over tool-field normalization, for the conformance corpus only.
//!
//! The routed probes take an oracle row's `{entry, input: {args, kwargs}, construct}` and
//! answer as the oracle records: the return value, or `{result, mutated_args}` when the
//! call changed an argument, or `{raised}` when Python raises.

use gobby_core::hook_ledger::EpochScope;
use gobby_core::tool_outcomes::{
    classify_raw_tool_result, hook_event_tool_outcome, tool_outcome_from_data,
};
use serde_json::{Map, Value, json};

use super::git::rewrite::{APPLY_REWRITE_KEY, applies_rewritten_input};
use super::mcp::{call_tool_arguments_refusal, canonical_call_tool_input};
use super::metadata::{
    build_canonical_tool_metadata, gate_rewritable_scripts, merge_shell_segment_metadata,
    without_code_index_navigation,
};
use super::notifications::normalize_notification_input;
use super::probe_json::{metadata, metadata_json, segment, segment_json, tokens, tokens_json};
use super::scope_probes::{MACHINE, ORACLE_REPO, Reads, Shared, answer, replace_text, replay_in};
use super::segments::{
    bound_pipeline_reads, pipeline_filter_output_line_bound, split_shell_segments,
};
use super::shell::tokenize_shell_command;
use super::tools::paths::{
    compact_tool_name, extract_apply_patch_text, extract_change_path,
    extract_structured_mutation_paths, extract_tool_input_paths, is_structured_file_mutation,
    normalize_apply_patch_input, normalize_file_change_input, setdefault_tool_input_paths,
    structured_write_paths,
};
use super::tools::{normalize_tool_display_fields, normalize_tool_fields};
use crate::event::SessionSource;
use crate::matching::navigation::CodeNavigation;
use crate::matching::navigation::recovery::annotate_navigation_outcome;
use crate::seams::{ApplyReads, LocalCheckout, LocalProof};

const METADATA_CLASS: &str = "gobby.hooks._normalization_segments._ShellSegmentMetadata";
const TOKENIZE: &str = "gobby.hooks._normalization_shell.tokenize_shell_command";
const SPLIT: &str = "gobby.hooks._normalization_segments._split_shell_segments";

/// One routed `_normalization_paths`, `_normalization_metadata` or
/// `_normalization_segments` oracle row, with `{repo}` read as a fixed checkout path.
pub fn routed_normalization_rows(row: &Value) -> Value {
    let row = replace_text(row, "{repo}", ORACLE_REPO);
    let outcome = routed_args(&row).and_then(|mut args| {
        let entry = row["entry"].as_str().unwrap_or_default();
        let kwargs = &row["input"]["kwargs"];
        let before = args.clone();
        let result = call_routed(entry, &mut args, kwargs)?;
        Ok(recorded(result, &before, &args))
    });
    let answer = outcome.unwrap_or_else(|error| json!({"error": error}));
    replace_text(&answer, ORACLE_REPO, "{repo}")
}

/// The row's positional arguments: `from` calls resolved, `construct` items built.
fn routed_args(row: &Value) -> Result<Vec<Value>, String> {
    let mut args = row["input"]["args"]
        .as_array()
        .ok_or("row has no args")?
        .iter()
        .map(resolve)
        .collect::<Result<Vec<_>, _>>()?;
    for built in row["construct"].as_array().into_iter().flatten() {
        if built["class"] != METADATA_CLASS {
            return Err(format!("unknown construct class {}", built["class"]));
        }
        let index = index(&built["index"])?;
        let items = built["items"].as_array().ok_or("construct has no items")?;
        let metadata = items
            .iter()
            .map(|item| metadata(item).map(|built| metadata_json(&built)))
            .collect::<Result<Vec<_>, _>>()?;
        *args.get_mut(index).ok_or("construct index out of range")? = Value::Array(metadata);
    }
    Ok(args)
}

/// A `{"from": {entry, args}}` argument is the JSON form of that call's return value.
fn resolve(value: &Value) -> Result<Value, String> {
    let Some(call) = value.get("from") else {
        return Ok(value.clone());
    };
    let args = call["args"]
        .as_array()
        .ok_or("from has no args")?
        .iter()
        .map(resolve)
        .collect::<Result<Vec<_>, _>>()?;
    let first = args.first().ok_or("from has no first argument")?;
    match call["entry"].as_str() {
        Some(TOKENIZE) => {
            let command = first.as_str().ok_or("tokenize needs a command")?;
            let tokens =
                tokenize_shell_command(command, None).map_err(|error| format!("{error:?}"))?;
            Ok(tokens_json(&tokens))
        }
        Some(SPLIT) => {
            let segments = split_shell_segments(&tokens(first)?);
            Ok(segments.iter().map(segment_json).collect())
        }
        other => Err(format!("unknown from entry {other:?}")),
    }
}

/// The recorded shape: the plain result, or the result with each argument it changed.
fn recorded(result: Value, before: &[Value], after: &[Value]) -> Value {
    let mutated: Map<String, Value> = before
        .iter()
        .zip(after)
        .enumerate()
        .filter(|(_, (before, after))| before != after)
        .map(|(index, (_, after))| (index.to_string(), after.clone()))
        .collect();
    if mutated.is_empty() {
        result
    } else {
        json!({"result": result, "mutated_args": mutated})
    }
}

fn strings(value: &Value) -> Result<Vec<String>, String> {
    match value {
        Value::Null => Ok(Vec::new()),
        _ => serde_json::from_value(value.clone()).map_err(|error| error.to_string()),
    }
}

fn metadata_list(value: &Value) -> Result<Vec<super::segments::ShellSegmentMetadata>, String> {
    value
        .as_array()
        .ok_or("expected a metadata list")?
        .iter()
        .map(metadata)
        .collect()
}

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn index(value: &Value) -> Result<usize, String> {
    value
        .as_u64()
        .and_then(|index| usize::try_from(index).ok())
        .ok_or_else(|| format!("expected an index, got {value}"))
}

fn arg(args: &[Value], index: usize) -> &Value {
    args.get(index).unwrap_or(&Value::Null)
}

/// Call `entry` the way Python does; changed arguments are written back into `args`.
fn call_routed(entry: &str, args: &mut [Value], kwargs: &Value) -> Result<Value, String> {
    let name = entry.rsplit('.').next().unwrap_or(entry);
    let mut navigation = CodeNavigation;
    Ok(match name {
        "_merge_shell_segment_metadata" => {
            let metadata = metadata_list(arg(args, 0))?;
            Value::Object(merge_shell_segment_metadata(&metadata, &mut navigation))
        }
        "_build_canonical_tool_metadata" => {
            let extra = kwargs.get("extra").and_then(Value::as_object).cloned();
            let confidence = kwargs["confidence"].as_str().unwrap_or("high");
            let mut built = build_canonical_tool_metadata(
                arg(args, 0).as_str().unwrap_or_default(),
                &strings(&kwargs["paths"])?,
                &strings(&kwargs["write_paths"])?,
                kwargs["repo_mutation"].as_bool().unwrap_or(false),
                confidence,
                extra,
            );
            // Python's kind is untyped; every Rust caller passes a string.
            built.insert("canonical_tool_kind".into(), arg(args, 0).clone());
            Value::Object(built)
        }
        "_gate_rewritable_scripts" => {
            let gated = gate_rewritable_scripts(metadata_list(arg(args, 0))?);
            gated.iter().map(metadata_json).collect()
        }
        "_without_code_index_navigation" => {
            Value::Object(without_code_index_navigation(arg(args, 0).as_object()))
        }
        "_bound_pipeline_reads" => {
            let mut metadata = metadata_list(arg(args, 0))?;
            let segments = arg(args, 1)
                .as_array()
                .ok_or("expected segments")?
                .iter()
                .map(segment)
                .collect::<Result<Vec<_>, _>>()?;
            let positions: Vec<usize> =
                serde_json::from_value(arg(args, 2).clone()).map_err(|error| error.to_string())?;
            let filter = index(arg(args, 3))?;
            bound_pipeline_reads(
                &mut metadata,
                &segments,
                &positions,
                filter,
                arg(args, 4).as_u64(),
            );
            args[0] = metadata.iter().map(metadata_json).collect();
            Value::Null
        }
        "_pipeline_filter_output_line_bound" => {
            let parts = strings(arg(args, 0))?;
            // Python indexes `parts[0]`; the Rust port answers None for an empty list.
            if parts.is_empty() {
                return Ok(json!({"raised": "IndexError"}));
            }
            json!(pipeline_filter_output_line_bound(&parts, &mut navigation))
        }
        "_compact_tool_name" => json!(compact_tool_name(Some(arg(args, 0)))),
        "_extract_apply_patch_text" => json!(extract_apply_patch_text(arg(args, 0))),
        "_extract_change_path" => json!(extract_change_path(arg(args, 0))),
        "_extract_tool_input_paths" => json!(extract_tool_input_paths(arg(args, 0))),
        "_is_structured_file_mutation" => {
            json!(is_structured_file_mutation(
                &object(arg(args, 0)),
                Some(arg(args, 1))
            ))
        }
        "_normalize_apply_patch_input" => Value::Object(normalize_apply_patch_input(arg(args, 0))),
        "_normalize_file_change_input" => normalize_file_change_input(arg(args, 0).clone()),
        "_setdefault_tool_input_paths" => {
            let paths = strings(arg(args, 1))?;
            let tool_input = args.first_mut().ok_or("missing tool input")?;
            setdefault_tool_input_paths(tool_input, &paths);
            Value::Null
        }
        "_structured_write_paths" => json!(structured_write_paths(
            &object(arg(args, 0)),
            Some(arg(args, 1)),
            &strings(arg(args, 2))?,
        )),
        "extract_structured_mutation_paths" => {
            json!(extract_structured_mutation_paths(&object(arg(args, 0))))
        }
        other => return Err(format!("unrouted entry {other}")),
    })
}

/// One tool-field or tool-outcome call `{entry, input: {args, kwargs}, origin?}`,
/// answering `{value, requests}`: the recorded value and every node read made. A call
/// with `"origin": "node"` has no checkout and reads through an unscripted node, so any
/// read it makes is recorded; any other call reads the hub's own disk.
pub fn tool_call(call: &Value) -> Value {
    let entry = call["entry"].as_str().unwrap_or_default().to_owned();
    let input = call["input"].clone();
    let checkout = input["args"][0]["cwd"].as_str().unwrap_or("/").to_owned();
    let origin = if call["origin"] == "node" {
        EpochScope::Remote(MACHINE)
    } else {
        EpochScope::Local
    };
    let observed = replay_in(
        &json!({"query": input}),
        origin,
        &checkout,
        |_| LocalCheckout::default(),
        |reads, input, _| {
            let mut args = input["args"].as_array().cloned().unwrap_or_default();
            let before = args.clone();
            let result = call_tool_entry(reads, &entry, &mut args, &input["kwargs"]);
            recorded(result, &before, &args)
        },
    );
    json!({"value": observed["result"], "requests": observed["requests"]})
}

fn call_tool_entry(
    reads: &mut Reads<'_>,
    entry: &str,
    args: &mut [Value],
    kwargs: &Value,
) -> Value {
    let can_rewrite = kwargs["can_rewrite_input"].as_bool().unwrap_or(false);
    let mut data = object(arg(args, 0));
    let result = match entry {
        "gobby.hooks._normalization_tools.normalize_tool_fields" => {
            normalize_tool_fields(reads, &mut data, can_rewrite)
                .map(|()| Value::Object(data.clone()))
        }
        "gobby.hooks.normalization.normalize_tool_fields" => {
            // The public entry normalizes a copy and returns it.
            return normalize_tool_fields(reads, &mut data, can_rewrite).map_or_else(
                |error| json!({"raised": format!("{error:?}")}),
                |()| Value::Object(data),
            );
        }
        "gobby.hooks._normalization_tools.normalize_tool_display_fields" => {
            normalize_tool_display_fields(reads, &mut data).map(|()| Value::Object(data.clone()))
        }
        "gobby.hooks._normalization_notifications.normalize_notification_input" => {
            normalize_notification_input(&mut data);
            Ok(Value::Object(data.clone()))
        }
        "gobby.hooks.code_navigation_recovery.annotate_navigation_outcome" => {
            annotate_navigation_outcome(&mut data);
            Ok(Value::Null)
        }
        "gobby.hooks.tool_outcomes.classify_raw_tool_result" => {
            return classify_raw_tool_result(arg(args, 0)).to_replay_value();
        }
        "gobby.hooks.tool_outcomes.hook_event_tool_outcome" => {
            return hook_event_tool_outcome(arg(args, 0), arg(args, 1)).to_replay_value();
        }
        "gobby.hooks.tool_outcomes.tool_outcome_from_data" => {
            return tool_outcome_from_data(arg(args, 0)).to_replay_value();
        }
        other => return json!({"error": format!("unrouted entry {other}")}),
    };
    match result {
        Ok(value) => {
            if let Some(slot) = args.first_mut() {
                *slot = Value::Object(data);
            }
            value
        }
        Err(error) => json!({"raised": format!("{error:?}")}),
    }
}

/// The `call_tool` wrapper over its input: the canonical input, the refusal, and the
/// dispatches made (none when refused).
pub fn call_tool_arguments(input: &Value) -> Value {
    let input = object(input);
    let canonical = canonical_call_tool_input(&input);
    let refusal = call_tool_arguments_refusal(&input);
    let dispatches = if refusal.is_some() {
        Vec::new()
    } else {
        let mut dispatch = Map::new();
        for field in ["server_name", "tool_name"] {
            dispatch.insert(
                field.into(),
                canonical.get(field).cloned().unwrap_or(Value::Null),
            );
        }
        let arguments = canonical
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        dispatch.insert("arguments".into(), arguments);
        for field in ["project_id", "intent"] {
            if let Some(Value::String(text)) = canonical.get(field)
                && !text.is_empty()
            {
                dispatch.insert(field.into(), Value::String(text.clone()));
            }
        }
        vec![Value::Object(dispatch)]
    };
    json!({
        "canonical_input": canonical,
        "refusal": refusal.map(|(field, code)| json!({"field": field, "code": code})),
        "dispatches": dispatches,
    })
}

/// `normalize_tool_fields` for an admitted delivery `{admission, source, data}`, with the
/// hub's checkout-root and checked patch reads answered from the script; answers
/// `{data, rewrite}`.
pub fn verified_apply(input: &Value) -> Value {
    let query = &input["query"];
    let admission = &query["admission"];
    let origin = EpochScope::admit(
        admission["envelope_machine"].as_str(),
        admission["verified_machine"].as_str(),
        Ok(admission["hub_machine"].as_str().unwrap_or_default()),
    );
    let Ok(origin) = origin else {
        return json!({"error": "delivery not admitted"});
    };
    let source = query["source"].as_str().and_then(SessionSource::from_wire);
    let can_rewrite = applies_rewritten_input(source);
    let checkout = query["data"]["cwd"].as_str().unwrap_or("/").to_owned();
    replay_in(
        input,
        origin,
        &checkout,
        scripted_apply_reads,
        |reads, query, _| {
            let mut data = object(&query["data"]);
            if let Err(error) = normalize_tool_fields(reads, &mut data, can_rewrite) {
                return json!({"raised": format!("{error:?}")});
            }
            let rewrite = data.get(APPLY_REWRITE_KEY).cloned().unwrap_or(Value::Null);
            json!({"data": data, "rewrite": rewrite})
        },
    )
}

/// A hub checkout whose `git apply` reads come from the script.
fn scripted_apply_reads(shared: &Shared) -> LocalCheckout {
    let (roots, patches) = (Shared::clone(shared), Shared::clone(shared));
    LocalCheckout::with_apply_reads(ApplyReads {
        checkout_root: std::sync::Arc::new(move |cwd| {
            let request = json!({"op": "checkout_root", "cwd": cwd.to_string_lossy()});
            answer(&roots, request)?.as_str().map(Into::into)
        }),
        patch_bytes: std::sync::Arc::new(move |root, path, limit, single_link| {
            let request = json!({
                "op": "validated_patch_bytes", "root": root.to_string_lossy(),
                "path": path.to_string_lossy(), "limit": limit,
                "require_single_link": single_link,
            });
            match answer(&patches, request)
                .and_then(|reply| reply["checked_text"].as_str().map(str::to_owned))
            {
                Some(text) => LocalProof::Proven(text.into_bytes()),
                None => LocalProof::Unproven,
            }
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn recorded_reports_only_changed_arguments() {
        let before = [json!({"a": 1}), json!(2)];
        let after = [json!({"a": 1, "b": 2}), json!(2)];
        assert_eq!(
            recorded(Value::Null, &before, &after),
            json!({"result": null, "mutated_args": {"0": {"a": 1, "b": 2}}})
        );
        assert_eq!(recorded(json!(3), &before, &before), json!(3));
    }

    #[test]
    fn verified_apply_refuses_unadmitted_delivery() {
        let unadmitted = json!({"query": {"admission": {
            "envelope_machine": Uuid::nil().to_string(), "verified_machine": "other",
            "hub_machine": Uuid::nil().to_string(),
        }}});
        assert_eq!(
            verified_apply(&unadmitted),
            json!({"error": "delivery not admitted"})
        );
    }
}

//! Replay of the pair 6 corpus rows against the crate-private segment classifiers.

use super::normalize_pair6 as pair6;
use super::normalize_support::entry::{self, Outcome};
use super::normalize_support::fixture::{self, Call, Route};
use crate::normalize::archives::{
    classify_archive_command, classify_ditto_command, option_directories,
    other_archive_destinations, unzip_destination,
};
use crate::normalize::commands::classify_file_command;
use crate::normalize::commands::{
    CommandInputs, classify_base_command, classify_for_loop_header, execution_context_is_read_only,
    formatter_mutates, literal_assignment_bindings, literal_assignment_values,
    loop_binding_variable_is_stable, loop_header_words_are_literal, plain_loop_binding_reference,
    raw_shell_word_is_literal, shell_loop_binding_disqualifications, shell_option_setup,
    shell_segment_preserves_loop_binding, unresolved_execution_metadata, unwrap_execution_command,
    xargs_reader,
};
use crate::normalize::compound::{
    SpannedToken, case_arm_tokens, case_pattern_process_bodies, command_substitution_bodies,
    heredoc_substitution_bodies, process_substitution_bodies, scan_function_program,
    shell_function_bodies,
};
use crate::normalize::env::{
    env_command, env_directory_operands, prefix, strip_shell_wrappers, utility_command,
};
use crate::normalize::interpreter_segments::{
    InlineProgram, InterpreterSource, PythonExecution, PythonMutationEvidence, python_write_segment,
};
use crate::normalize::metadata::{path_is_unresolved, unknown_write_metadata};
use crate::normalize::navigation::{Navigation, SourceRead};
use crate::normalize::operands::{
    curl_output_paths, file_command_operands, file_transfer_paths, find_has_mutation_predicate,
    grep_is_recursive, resolve_long_option, rg_preprocessor, search_command_paths,
    search_has_pattern_option, search_value_options, shell_positional_args_after,
    sort_output_paths, tar_extract_paths, truncate_positional_paths,
};
use crate::normalize::patch::{classify_patch, patch_options, single_unified_diff};
use crate::normalize::paths::{append_unique_path, parse_apply_patch_paths, rebase_shell_paths};
use crate::normalize::pipeline::{
    interpreter_reads_program_from_stdin, is_neutral_echo_segment, is_read_only_pipeline_stage,
    stdin_program_interpreter,
};
use crate::normalize::redirects::{
    extract_redirection_paths, extract_redirection_paths_from_words,
    has_mutating_output_redirection, is_benign_redirect_target, redirect_source_read_metadata,
    source_output_destinations, tee_output_channels,
};
use crate::normalize::sed::classify_sed_segment;
use crate::normalize::segments::{
    Confidence, SegmentKind, ShellSegment, ShellSegmentMetadata, mark_pipeline_read_escape,
    split_shell_segments,
};
use crate::normalize::stdin::shell_stdin_arguments;
use crate::normalize::{HeredocBody, ShellScan, ShellToken};
use crate::seams::memory::ScriptedCheckout;
use crate::seams::{CheckoutReadError, CheckoutReads, LocalCheckout};
use gobby_core::hook_ledger::EpochScope;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

const MODULE: &str = "gobby.hooks._normalization_";

#[test]
fn segment_vectors_replay_equal() {
    let corpus = fixture::load();
    pair6::verify_pair6_inventory(&corpus);
    pair6::assert_pair6_rows(&corpus.vectors, false, &dispatch);
}

#[test]
fn operand_archive_patch_sed_perl_vectors_replay_equal() {
    pair6::assert_pair6_rows(&fixture::load().vectors, true, &dispatch);
}

/// Serve any routed entry, so derived arguments resolve through the owning adapter.
pub(super) fn dispatch(entry_name: &str, call: &Call) -> Outcome {
    match fixture::route(entry_name) {
        Some(Route::Public) => entry::public(entry_name, call),
        Some(Route::Private) => super::private_entry(entry_name, call),
        _ => pair6_entry(entry_name, call),
    }
}

// ---- argument decoding ----

fn decode<T: DeserializeOwned>(value: &Value) -> Result<T, String> {
    serde_json::from_value(value.clone()).map_err(|err| err.to_string())
}

fn arg(call: &Call, index: usize) -> Result<&Value, String> {
    call.args
        .get(index)
        .ok_or_else(|| format!("missing argument {index}"))
}

fn strings(call: &Call, index: usize) -> Result<Vec<String>, String> {
    decode(arg(call, index)?)
}

fn optional(call: &Call, index: usize) -> Result<Option<String>, String> {
    decode(arg(call, index)?)
}

/// A `str` parameter: the corpus's required rows pass Python's `None` where every branch
/// they reach treats it as the empty word.
fn word(call: &Call, index: usize) -> Result<String, String> {
    Ok(optional(call, index)?.unwrap_or_default())
}

fn keyword<T: DeserializeOwned>(call: &Call, name: &str, default: T) -> Result<T, String> {
    call.kwargs.get(name).map_or(Ok(default), decode)
}

fn only_keywords(call: &Call, allowed: &[&str]) -> Result<(), String> {
    match call
        .kwargs
        .keys()
        .find(|name| !allowed.contains(&name.as_str()))
    {
        Some(name) => Err(format!("unexpected keyword {name}")),
        None => Ok(()),
    }
}

fn token(value: &Value) -> Result<ShellToken, String> {
    Ok(ShellToken {
        value: decode(value.get("value").ok_or("missing token value")?)?,
        quoted: value.get("quoted").map_or(Ok(false), decode)?,
    })
}

fn tokens(value: &Value) -> Result<Vec<ShellToken>, String> {
    match value {
        Value::Array(items) => items.iter().map(token).collect(),
        _ => Err("expected a token list".into()),
    }
}

fn spanned(value: &Value, spans: &Value) -> Result<Vec<SpannedToken>, String> {
    let tokens = tokens(value)?;
    // Python keys spans by token identity, which JSON cannot carry: rows give none.
    if !tokens.is_empty() || spans.as_object().is_none_or(|spans| !spans.is_empty()) {
        return Err("spanned tokens need identity-keyed spans".into());
    }
    Ok(Vec::new())
}

fn tokens_json(tokens: &[ShellToken]) -> Value {
    tokens
        .iter()
        .map(|token| json!({"value": token.value, "quoted": token.quoted}))
        .collect()
}

fn scan(value: &Value) -> Result<ShellScan, String> {
    let heredocs = value
        .get("heredocs")
        .and_then(Value::as_array)
        .ok_or("scan has no heredocs")?
        .iter()
        .map(|body| {
            Ok(HeredocBody {
                text: decode(&body["text"])?,
                quoted: decode(&body["quoted"])?,
                terminated: decode(&body["terminated"])?,
                opener: decode(&body["opener"])?,
                start: decode(&body["start"])?,
                end: decode(&body["end"])?,
            })
        })
        .collect::<Result<_, String>>()?;
    Ok(ShellScan {
        tokens: tokens(value.get("tokens").ok_or("scan has no tokens")?)?,
        spans: decode(value.get("spans").ok_or("scan has no spans")?)?,
        heredocs,
    })
}

fn scan_json(scan: &ShellScan) -> Value {
    json!({
        "tokens": tokens_json(&scan.tokens),
        "spans": scan.spans,
        "heredocs": scan.heredocs.iter().map(|body| json!({
            "text": body.text,
            "quoted": body.quoted,
            "terminated": body.terminated,
            "opener": body.opener,
            "start": body.start,
            "end": body.end,
        })).collect::<Vec<_>>(),
    })
}

fn segment(value: &Value) -> Result<ShellSegment, String> {
    let tokens = tokens(value.get("tokens").ok_or("segment has no tokens")?)?;
    Ok(ShellSegment {
        positions: (0..tokens.len()).collect(),
        tokens,
        separator_before: value.get("separator_before").map_or(Ok(None), decode)?,
        stderr_pipe: value.get("stderr_pipe").map_or(Ok(false), decode)?,
    })
}

fn segment_json(segment: &ShellSegment) -> Value {
    json!({
        "tokens": tokens_json(&segment.tokens),
        "separator_before": segment.separator_before,
        "stderr_pipe": segment.stderr_pipe,
    })
}

/// `_ShellSegmentMetadata(**data)`: absent fields keep the dataclass defaults.
fn metadata(value: &Value) -> Result<ShellSegmentMetadata, String> {
    let fields = value.as_object().ok_or("metadata needs an object")?;
    let kind = fields
        .get("kind")
        .and_then(Value::as_str)
        .and_then(SegmentKind::parse)
        .ok_or("metadata needs a kind")?;
    let mut metadata = ShellSegmentMetadata::new(kind);
    for (name, item) in fields {
        match name.as_str() {
            "kind" => {}
            "paths" => metadata.paths = decode(item)?,
            "write_paths" => metadata.write_paths = decode(item)?,
            "extra" => metadata.extra = decode(item)?,
            "repo_mutation" => metadata.repo_mutation = decode(item)?,
            "confidence" => {
                metadata.confidence = match item.as_str() {
                    Some("high") => Confidence::High,
                    Some("low") => Confidence::Low,
                    _ => return Err("unknown confidence".into()),
                }
            }
            "neutral_setup" => metadata.neutral_setup = decode(item)?,
            "pure_gcode_navigation" => metadata.pure_gcode_navigation = decode(item)?,
            "read_only_pipeline_filter" => metadata.read_only_pipeline_filter = decode(item)?,
            "read_only" => metadata.read_only = decode(item)?,
            "stdin_program_interpreter" => metadata.stdin_program_interpreter = decode(item)?,
            "unverified_write_scope" => metadata.unverified_write_scope = decode(item)?,
            "cwd" => metadata.cwd = decode(item)?,
            "loop_binding_variable" => metadata.loop_binding_variable = decode(item)?,
            "assignment_bindings" => metadata.assignment_bindings = decode(item)?,
            "shell_words" => metadata.shell_words = decode(item)?,
            "shell_raw_words" => metadata.shell_raw_words = decode(item)?,
            "literal_path_root" => metadata.literal_path_root = decode(item)?,
            "navigation_paths" => metadata.navigation_paths = decode(item)?,
            other => return Err(format!("unknown metadata field {other}")),
        }
    }
    Ok(metadata)
}

pub(super) fn metadata_json(metadata: &ShellSegmentMetadata) -> Value {
    json!({
        "kind": metadata.kind.as_str(),
        "paths": metadata.paths,
        "write_paths": metadata.write_paths,
        "extra": metadata.extra,
        "repo_mutation": metadata.repo_mutation,
        "confidence": metadata.confidence.as_str(),
        "neutral_setup": metadata.neutral_setup,
        "pure_gcode_navigation": metadata.pure_gcode_navigation,
        "read_only_pipeline_filter": metadata.read_only_pipeline_filter,
        "read_only": metadata.read_only,
        "stdin_program_interpreter": metadata.stdin_program_interpreter,
        "unverified_write_scope": metadata.unverified_write_scope,
        "cwd": metadata.cwd,
        "loop_binding_variable": metadata.loop_binding_variable,
        "assignment_bindings": metadata.assignment_bindings,
        "shell_words": metadata.shell_words,
        "shell_raw_words": metadata.shell_raw_words,
        "literal_path_root": metadata.literal_path_root,
        "navigation_paths": metadata.navigation_paths,
    })
}

fn evidence(value: &Value) -> Result<Option<PythonMutationEvidence>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let fields = value.as_object().ok_or("evidence needs an object")?;
    if let Some(name) = fields
        .keys()
        .find(|name| !matches!(name.as_str(), "targets" | "unverified"))
    {
        return Err(format!("unknown evidence field {name}"));
    }
    Ok(Some(PythonMutationEvidence {
        targets: fields.get("targets").map_or(Ok(None), decode)?,
        unverified: fields.get("unverified").map_or(Ok(false), decode)?,
    }))
}

fn bound(value: Option<&Value>) -> Result<Option<BTreeMap<String, String>>, String> {
    value.map_or(Ok(None), decode)
}

fn sorted(set: BTreeSet<String>) -> Value {
    json!(set.into_iter().collect::<Vec<_>>())
}

fn read_error(error: CheckoutReadError) -> String {
    format!("checkout read failed: {error:?}")
}

// ---- replay trait inputs ----

/// Navigation for replay: every answer is empty. Some replayed rows do carry navigation
/// keys, three echo rows among them, but those keys arrive in the rows' own input
/// metadata, so no row needs an answer from here. Paths rebase as plain shell paths.
#[derive(Default)]
pub(super) struct ReplayNavigation;

impl Navigation for ReplayNavigation {
    fn rebase_paths(&mut self, paths: &[String], cwd: Option<&str>) -> Vec<String> {
        rebase_shell_paths(paths, cwd)
    }
    fn sed_line_count(&mut self, _parts: &[String], _positional: &[String]) -> Option<u64> {
        None
    }
    fn source_read(&mut self, _paths: &[String], _read: SourceRead) -> Map<String, Value> {
        Map::new()
    }
    fn search(&mut self, _paths: &[String]) -> Map<String, Value> {
        Map::new()
    }
    fn find(&mut self, _parts: &[String], _paths: &[String]) -> Map<String, Value> {
        Map::new()
    }
    fn xargs_read(&mut self, _reader: &[String], _replaced: bool) -> Map<String, Value> {
        Map::new()
    }
    fn head_tail_counts(&mut self, _parts: &[String]) -> (Option<u64>, Option<u64>) {
        (None, None)
    }
    fn head_tail_value_options(&mut self) -> Vec<String> {
        ["-n", "-c", "--lines", "--bytes"]
            .map(String::from)
            .to_vec()
    }
    fn stdin_operands(&mut self) -> Vec<String> {
        ["-", "/dev/stdin", "/dev/fd/0"].map(String::from).to_vec()
    }
}

/// Interpreter source for replay: argv passes through unchanged and nothing is proven.
/// No replayed row needs interpreter selection, which RULE-N2 owns.
#[derive(Default)]
pub(super) struct ReplayInterpreters;

impl InterpreterSource for ReplayInterpreters {
    fn inline_interpreter_parts(&mut self, parts: &[String]) -> Vec<String> {
        parts.to_vec()
    }
    fn python_pipeline_evidence(
        &mut self,
        _parts: &[String],
    ) -> (PythonExecution, Option<PythonMutationEvidence>) {
        (PythonExecution::Indeterminate, None)
    }
    fn inline_program(&mut self, _interpreter: &str, _arguments: &[String]) -> InlineProgram {
        InlineProgram::Indeterminate
    }
}

/// Run `body` with hub-local checkout reads and the replay trait inputs.
fn with_inputs<T>(
    body: impl FnOnce(&mut CommandInputs<'_, '_, ScriptedCheckout>) -> Result<T, CheckoutReadError>,
) -> Result<T, String> {
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::new([]);
    let mut reads = CheckoutReads::new(EpochScope::Local, "/", &local, &mut backend);
    let mut navigation = ReplayNavigation;
    let mut interpreters = ReplayInterpreters;
    let bindings = BTreeMap::new();
    let mut inputs = CommandInputs {
        reads: &mut reads,
        navigation: &mut navigation,
        interpreters: &mut interpreters,
        bindings: &bindings,
        apply_scope: crate::normalize::git::apply::ApplyRewriteScope::Denied,
    };
    body(&mut inputs).map_err(read_error)
}

fn path_arg(call: &Call, index: usize) -> Result<Option<PathBuf>, String> {
    Ok(optional(call, index)?.map(PathBuf::from))
}

// ---- dispatch ----

#[allow(clippy::too_many_lines, reason = "one arm per replayed Python entry")]
fn pair6_entry(entry_name: &str, call: &Call) -> Outcome {
    let name = entry_name
        .strip_prefix(MODULE)
        .ok_or_else(|| format!("unrouted entry {entry_name}"))?;
    let keywordless = !matches!(
        name,
        "base_commands.classify_base_command"
            | "base_commands.unresolved_execution_metadata"
            | "bindings._shell_segment_preserves_loop_binding"
            | "compound.case_arm_tokens"
            | "compound.command_substitution_bodies"
            | "compound.heredoc_substitution_bodies"
            | "operands._shell_positional_args_after"
            | "pipeline._is_read_only_pipeline_stage"
    );
    if keywordless {
        only_keywords(call, &[])?;
    }
    Ok(match name {
        "base_commands._names_uv_project_variable" => {
            json!(super::uv::names_uv_project_variable(&word(call, 0)?))
        }
        "base_commands._uv_project_is_proven" => {
            let directory = word(call, 0)?;
            with_inputs(|inputs| {
                Ok(json!(super::uv::uv_project_is_proven(
                    &directory,
                    inputs.reads
                )))
            })?
        }
        "base_commands._uv_lockfile_targets" => {
            let parts = strings(call, 0)?;
            let cwd = optional(call, 1)?;
            with_inputs(|inputs| {
                Ok(json!(super::uv::uv_lockfile_targets(
                    &parts,
                    cwd.as_deref(),
                    inputs.reads
                )))
            })?
        }
        "base_commands.apply_uv_project_redirect" => {
            let result = arg(call, 0)?.clone();
            let texts: Vec<String> = call.args[1..]
                .iter()
                .map(decode)
                .collect::<Result<_, _>>()?;
            super::uv::apply_uv_project_redirect(result, &texts)
        }
        "operands._git_add_positional_args_after"
        | "operands._git_restore_positional_args_after" => {
            let parts = strings(call, 0)?;
            // The corpus `required-` rows pass `start=None` with empty parts; Python
            // returns [] there without reading `start`.
            let start = decode::<Option<usize>>(arg(call, 1)?)?.unwrap_or_default();
            if name == "operands._git_add_positional_args_after" {
                json!(super::git::git_add_positional_args_after(&parts, start))
            } else {
                json!(super::git::git_restore_positional_args_after(&parts, start))
            }
        }
        "operands._git_grep_is_revision_scoped" => {
            json!(super::git::git_grep_is_revision_scoped(&strings(call, 0)?))
        }
        // paths
        "paths._append_unique_path" => {
            let original = strings(call, 0)?;
            let mut paths = original.clone();
            append_unique_path(&mut paths, &word(call, 1)?);
            // The corpus records an unchanged argument as a bare `None` result.
            if paths == original {
                Value::Null
            } else {
                json!({"result": null, "mutated_args": {"0": paths}})
            }
        }
        "paths._parse_apply_patch_paths" => json!(parse_apply_patch_paths(&word(call, 0)?)),
        // env
        "env.env_command" => json!(env_command(&strings(call, 0)?)),
        "env._utility_command" => json!(utility_command(&strings(call, 0)?)),
        "env._prefix" => json!(prefix(&strings(call, 0)?)),
        "env.strip_shell_wrappers" | "shell._strip_shell_wrappers" => {
            json!(strip_shell_wrappers(&strings(call, 0)?))
        }
        "env.env_directory_operands" => json!(env_directory_operands(&strings(call, 0)?)),
        // operands
        "operands._sort_output_paths" => json!(sort_output_paths(&strings(call, 0)?)),
        "operands._tar_extract_paths" => {
            json!(tar_extract_paths(
                &strings(call, 0)?,
                optional(call, 1)?.as_deref()
            ))
        }
        "operands._resolve_long_option" => {
            json!(resolve_long_option(&word(call, 0)?, &strings(call, 1)?))
        }
        "operands._file_command_operands" => {
            json!(file_command_operands(&word(call, 0)?, &strings(call, 1)?))
        }
        "operands._file_transfer_paths" => {
            let base = path_arg(call, 3)?;
            let (cmd, parts, cwd) = (word(call, 0)?, strings(call, 1)?, optional(call, 2)?);
            json!(with_inputs(|inputs| file_transfer_paths(
                &cmd,
                &parts,
                cwd.as_deref(),
                base.as_deref(),
                inputs.reads
            ))?)
        }
        "operands._truncate_positional_paths" => {
            json!(truncate_positional_paths(&strings(call, 0)?))
        }
        "operands._curl_output_paths" => json!(curl_output_paths(&strings(call, 0)?)),
        "operands._search_value_options" => sorted(search_value_options(&word(call, 0)?)),
        "operands._search_has_pattern_option" => json!(search_has_pattern_option(
            &strings(call, 0)?,
            decode(arg(call, 1)?)?,
            &word(call, 2)?
        )),
        "operands._shell_positional_args_after" => {
            only_keywords(call, &["cmd"])?;
            // A `None` start reaches no word of the empty required-row argv.
            let start: Option<usize> = decode(arg(call, 1)?)?;
            json!(shell_positional_args_after(
                &strings(call, 0)?,
                start.unwrap_or_default(),
                &keyword(call, "cmd", String::new())?,
                None,
                None
            ))
        }
        "operands.rg_preprocessor" => json!(rg_preprocessor(&strings(call, 0)?)),
        "operands._find_has_mutation_predicate" => {
            json!(find_has_mutation_predicate(&strings(call, 0)?))
        }
        "operands._grep_is_recursive" => json!(grep_is_recursive(&strings(call, 0)?)),
        "operands._search_command_paths" => {
            json!(search_command_paths(&word(call, 0)?, &strings(call, 1)?))
        }
        // segments
        "segments._split_shell_segments" => {
            json!(
                split_shell_segments(&tokens(arg(call, 0)?)?)
                    .iter()
                    .map(segment_json)
                    .collect::<Vec<_>>()
            )
        }
        "segments._mark_pipeline_read_escape" => {
            let mut items = arg(call, 0)?
                .as_array()
                .ok_or("metadata list expected")?
                .iter()
                .map(metadata)
                .collect::<Result<Vec<_>, _>>()?;
            let segments = arg(call, 1)?
                .as_array()
                .ok_or("segment list expected")?
                .iter()
                .map(segment)
                .collect::<Result<Vec<_>, _>>()?;
            let positions: Vec<usize> = decode(arg(call, 2)?)?;
            let channels: BTreeSet<String> = decode(arg(call, 4)?)?;
            mark_pipeline_read_escape(
                &mut items,
                &segments,
                &positions,
                decode(arg(call, 3)?)?,
                &channels,
            );
            json!({"result": null, "mutated_args": {"0": items.iter().map(metadata_json).collect::<Vec<_>>()}})
        }
        // bindings
        "bindings._literal_assignment_bindings" => {
            let bound = bound(call.args.get(2))?;
            json!(literal_assignment_bindings(
                &strings(call, 0)?,
                &strings(call, 1)?,
                bound.as_ref()
            ))
        }
        "bindings._literal_assignment_values" => {
            let bound = bound(call.args.get(2))?;
            match literal_assignment_values(&strings(call, 0)?, &strings(call, 1)?, bound.as_ref())
            {
                Some(values) => Value::Object(
                    values
                        .into_iter()
                        .map(|(name, value)| (name, json!(value)))
                        .collect(),
                ),
                None => Value::Null,
            }
        }
        "bindings._loop_binding_variable_is_stable" => {
            json!(loop_binding_variable_is_stable(&word(call, 0)?))
        }
        "bindings._loop_header_words_are_literal" => {
            json!(loop_header_words_are_literal(
                &strings(call, 0)?,
                &strings(call, 1)?
            ))
        }
        "bindings._plain_loop_binding_reference" => json!(plain_loop_binding_reference(
            &word(call, 0)?,
            &strings(call, 1)?,
            &strings(call, 2)?
        )),
        "bindings._raw_shell_word_is_literal" => json!(raw_shell_word_is_literal(&word(call, 0)?)),
        "bindings._shell_loop_binding_disqualifications" => {
            sorted(shell_loop_binding_disqualifications(&strings(call, 0)?))
        }
        "bindings._shell_segment_preserves_loop_binding" => {
            only_keywords(call, &["command_is_known"])?;
            json!(shell_segment_preserves_loop_binding(
                &strings(call, 0)?,
                &word(call, 1)?,
                keyword(call, "command_is_known", false)?
            ))
        }
        "bindings._shell_option_setup" => {
            json!(shell_option_setup(&strings(call, 0)?, &strings(call, 1)?))
        }
        // compound
        "compound.case_arm_tokens" => {
            only_keywords(call, &["case_depth", "new_arm", "command", "spans"])?;
            let spans = call.kwargs.get("spans").cloned().unwrap_or(json!({}));
            let depth: Option<usize> = keyword(call, "case_depth", None)?;
            let new_arm: Option<bool> = keyword(call, "new_arm", None)?;
            let command: Option<String> = keyword(call, "command", None)?;
            let (kept, case_depth, arm) = case_arm_tokens(
                &spanned(arg(call, 0)?, &spans)?,
                depth.unwrap_or_default(),
                new_arm.unwrap_or_default(),
                &command.unwrap_or_default(),
            )
            .map_err(|error| format!("{error:?}"))?;
            // Without tokens Python returns its inputs unchanged, `None` included.
            let case_depth = if depth.is_none() && case_depth == 0 {
                Value::Null
            } else {
                json!(case_depth)
            };
            json!([
                tokens_json(&kept.into_iter().map(|item| item.token).collect::<Vec<_>>()),
                case_depth,
                arm
            ])
        }
        "compound.case_pattern_process_bodies" => {
            let spans = arg(call, 2)?;
            let (bodies, unresolved) = case_pattern_process_bodies(
                &spanned(arg(call, 0)?, spans)?,
                &spanned(arg(call, 1)?, spans)?,
                &word(call, 3)?,
            )
            .map_err(|error| format!("{error:?}"))?;
            json!([bodies, unresolved])
        }
        "compound.process_substitution_bodies" => {
            let (owner, bodies) = process_substitution_bodies(
                &spanned(arg(call, 0)?, arg(call, 1)?)?,
                &word(call, 2)?,
            )
            .map_err(|error| format!("{error:?}"))?;
            json!([
                tokens_json(&owner.into_iter().map(|item| item.token).collect::<Vec<_>>()),
                bodies
            ])
        }
        "compound.command_substitution_bodies" => {
            only_keywords(call, &["depth"])?;
            let spans: Vec<(usize, usize)> = decode(arg(call, 1)?)?;
            match command_substitution_bodies(&word(call, 0)?, &spans, keyword(call, "depth", 0)?) {
                Ok((text, bodies)) => json!([text, bodies]),
                Err(_) => json!({"raised": "ValueError"}),
            }
        }
        "compound.heredoc_substitution_bodies" => {
            only_keywords(call, &["depth"])?;
            json!(heredoc_substitution_bodies(
                &word(call, 0)?,
                keyword(call, "depth", 0)?
            ))
        }
        "compound.scan_function_program" => {
            let scanned = scan(arg(call, 2)?)?;
            scan_function_program(&word(call, 0)?, &word(call, 1)?, &scanned)
                .map_or(Value::Null, |scan| scan_json(&scan))
        }
        "compound.shell_function_bodies" => {
            let scanned = scan(arg(call, 1)?)?;
            match shell_function_bodies(&word(call, 0)?, &scanned) {
                Ok(Some((text, names))) => json!([text, names]),
                Ok(None) => Value::Null,
                Err(_) => json!({"raised": "ValueError"}),
            }
        }
        // redirects
        "redirects._extract_redirection_paths" => {
            json!(extract_redirection_paths_from_words(&strings(call, 0)?))
        }
        "redirects.extract_redirection_paths" => {
            json!(extract_redirection_paths(&tokens(arg(call, 0)?)?))
        }
        "redirects.has_mutating_output_redirection" => {
            json!(has_mutating_output_redirection(&tokens(arg(call, 0)?)?))
        }
        "redirects.redirect_source_read_metadata" => {
            let extra: Option<Map<String, Value>> = decode(arg(call, 0)?)?;
            json!(redirect_source_read_metadata(
                extra.as_ref(),
                &tokens(arg(call, 1)?)?
            ))
        }
        "redirects.source_output_destinations" => {
            json!(source_output_destinations(&tokens(arg(call, 0)?)?))
        }
        "redirects.tee_output_channels" => sorted(tee_output_channels(
            &strings(call, 0)?,
            &tokens(arg(call, 1)?)?,
        )),
        "redirects.is_benign_redirect_target" => json!(is_benign_redirect_target(&word(call, 0)?)),
        // archives
        "archives.classify_archive_command" => classify_archive_command(
            &word(call, 0)?,
            &strings(call, 1)?,
            optional(call, 2)?.as_deref(),
        )
        .map_or(Value::Null, |metadata| metadata_json(&metadata)),
        "archives.classify_ditto_command" => metadata_json(&classify_ditto_command(
            &strings(call, 0)?,
            optional(call, 1)?.as_deref(),
        )),
        "archives._option_directories" => json!(option_directories(
            &strings(call, 0)?,
            optional(call, 1)?.as_deref(),
            &word(call, 2)?,
            &word(call, 3)?
        )),
        "archives._other_archive_destinations" => json!(other_archive_destinations(
            &word(call, 0)?,
            &strings(call, 1)?,
            optional(call, 2)?.as_deref()
        )),
        "archives._unzip_destination" => {
            json!(unzip_destination(
                &strings(call, 0)?,
                optional(call, 1)?.as_deref()
            ))
        }
        // patch
        "patch._patch_options" => match patch_options(&strings(call, 0)?) {
            Some(options) => json!({
                "flags": options.flags.into_iter().collect::<Vec<_>>(),
                "values": options.values,
                "operands": options.operands,
            }),
            None => Value::Null,
        },
        "patch._single_unified_diff" => {
            let data = arg(call, 0)?
                .get("bytes")
                .and_then(Value::as_str)
                .ok_or("expected bytes")?;
            json!(single_unified_diff(data.as_bytes()))
        }
        "patch.classify_patch" => {
            let (parts, cwd, base) = (strings(call, 0)?, optional(call, 1)?, path_arg(call, 2)?);
            metadata_json(&with_inputs(|inputs| {
                classify_patch(&parts, cwd.as_deref(), base.as_deref(), inputs.reads)
            })?)
        }
        // sed, perl and file commands
        "sed.classify_sed_segment" => {
            let (parts, cwd) = (strings(call, 0)?, optional(call, 1)?);
            let raw: Option<Vec<String>> = decode(arg(call, 2)?)?;
            let base = path_arg(call, 3)?;
            metadata_json(&with_inputs(|inputs| {
                classify_sed_segment(
                    &parts,
                    cwd.as_deref(),
                    raw.as_deref(),
                    base.as_deref(),
                    inputs,
                )
            })?)
        }
        "file_commands.classify_file_command" => {
            let (cmd, parts, cwd, base) = (
                word(call, 0)?,
                strings(call, 1)?,
                optional(call, 2)?,
                path_arg(call, 3)?,
            );
            metadata_json(&with_inputs(|inputs| {
                classify_file_command(&cmd, &parts, cwd.as_deref(), base.as_deref(), inputs.reads)
            })?)
        }
        "interpreter_segments._python_write_segment" => metadata_json(&python_write_segment(
            evidence(arg(call, 0)?)?.as_ref(),
            optional(call, 1)?.as_deref(),
        )),
        // base commands
        "base_commands.classify_base_command" => {
            only_keywords(
                call,
                &[
                    "shell_stdin",
                    "base_cwd",
                    "raw_parts",
                    "preprocessor_read_only",
                ],
            )?;
            let (parts, cwd) = (strings(call, 0)?, optional(call, 1)?);
            let shell_stdin = keyword(call, "shell_stdin", false)?;
            let base: Option<PathBuf> =
                keyword::<Option<String>>(call, "base_cwd", None)?.map(PathBuf::from);
            let raw: Option<Vec<String>> = keyword(call, "raw_parts", None)?;
            let preprocessor = keyword(call, "preprocessor_read_only", false)?;
            metadata_json(&with_inputs(|inputs| {
                classify_base_command(
                    &parts,
                    cwd.as_deref(),
                    shell_stdin,
                    base.as_deref(),
                    raw.as_deref(),
                    preprocessor,
                    inputs,
                )
            })?)
        }
        "base_commands.execution_context_is_read_only" => {
            json!(execution_context_is_read_only(&strings(call, 0)?))
        }
        "base_commands.unresolved_execution_metadata" => {
            only_keywords(call, &["outputs", "stdin_arguments"])?;
            let outputs: Option<Vec<String>> = keyword(call, "outputs", None)?;
            metadata_json(&unresolved_execution_metadata(
                &metadata(arg(call, 0)?)?,
                optional(call, 1)?.as_deref(),
                &outputs.unwrap_or_default(),
                keyword(call, "stdin_arguments", false)?,
            ))
        }
        "base_commands.unwrap_execution_command" => {
            let command =
                unwrap_execution_command(&strings(call, 0)?, optional(call, 1)?.as_deref());
            json!({
                "parts": command.parts,
                "cwd": command.cwd,
                "read_only": command.read_only,
                "directory_proven": command.directory_proven,
            })
        }
        "base_commands.xargs_reader" => json!(xargs_reader(&strings(call, 0)?)),
        "base_commands._classify_for_loop_header" => metadata_json(&classify_for_loop_header(
            &strings(call, 0)?,
            optional(call, 1)?.as_deref(),
        )),
        "base_commands._formatter_mutates" => json!(formatter_mutates(&strings(call, 0)?)),
        // pipeline
        "pipeline._interpreter_reads_program_from_stdin" => json!(
            interpreter_reads_program_from_stdin(&mut ReplayInterpreters, &strings(call, 0)?)
        ),
        "pipeline._stdin_program_interpreter" => {
            json!(stdin_program_interpreter(
                &mut ReplayInterpreters,
                &strings(call, 0)?
            ))
        }
        "pipeline._is_neutral_echo_segment" => {
            json!(is_neutral_echo_segment(
                &tokens(arg(call, 0)?)?,
                &strings(call, 1)?
            ))
        }
        "pipeline._is_read_only_pipeline_stage" => {
            only_keywords(call, &["raw_parts", "cwd", "base_cwd"])?;
            let (stage, parts) = (tokens(arg(call, 0)?)?, strings(call, 1)?);
            let raw: Option<Vec<String>> = keyword(call, "raw_parts", None)?;
            let cwd: Option<String> = keyword(call, "cwd", None)?;
            let base: Option<PathBuf> =
                keyword::<Option<String>>(call, "base_cwd", None)?.map(PathBuf::from);
            json!(with_inputs(|inputs| is_read_only_pipeline_stage(
                &stage,
                &parts,
                raw.as_deref(),
                cwd.as_deref(),
                base.as_deref(),
                inputs
            ))?)
        }
        // metadata
        "metadata._path_is_unresolved" => {
            json!(path_is_unresolved(
                &word(call, 0)?,
                optional(call, 1)?.as_deref()
            ))
        }
        "metadata._unknown_write_metadata" => Value::Object(unknown_write_metadata()),
        // stdin
        "shell_stdin.shell_stdin_arguments" => {
            let current = segment(arg(call, 0)?)?;
            let previous = match arg(call, 1)? {
                Value::Null => None,
                value => Some(segment(value)?),
            };
            let scanned = scan(arg(call, 2)?)?;
            // Python keys raw words by token identity; the rows give none.
            if arg(call, 3)?.as_object().is_none_or(|raw| !raw.is_empty()) {
                return Err("raw words need identity keys".into());
            }
            let (replaced, values) =
                shell_stdin_arguments(&current, previous.as_ref(), &scanned, &[]);
            let raw: Map<String, Value> = replaced
                .iter()
                .enumerate()
                .filter_map(|(index, item)| {
                    item.raw.clone().map(|raw| (index.to_string(), json!(raw)))
                })
                .collect();
            json!([
                tokens_json(
                    &replaced
                        .into_iter()
                        .map(|item| item.token)
                        .collect::<Vec<_>>()
                ),
                values,
                raw
            ])
        }
        other => return Err(format!("unrouted pair 6 entry {other}")),
    })
}

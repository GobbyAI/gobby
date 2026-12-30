//! Canonical tool metadata and the merge of classified shell segments
//! (`_normalization_metadata.py`).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::commands::{
    loop_binding_variable_is_stable, loop_header_words_are_literal, plain_loop_binding_reference,
    shell_loop_binding_disqualifications, shell_segment_preserves_loop_binding,
};
use super::navigation::{Navigation, ReadScope, SourceRead};
use super::path_scope::READ_OPERAND_PATHS;
use super::sed::sed_write_paths;
use super::segments::{SegmentKind, ShellSegmentMetadata, truthy};
use super::shell::contains_unexpanded_shell_reference;

const NAVIGATION_ACTION: &str = "canonical_code_navigation_action";
const NAVIGATION_BROAD: &str = "canonical_code_navigation_broad";
const NAVIGATION_SEGMENTS: &str = "canonical_code_navigation_segments";
const PENDING_READS: &str = "_canonical_pending_source_reads";
const DEFERRED_READ: &str = "_canonical_deferred_source_read";
const SCOPE_UNKNOWN: &str = "_canonical_repo_mutation_scope_unknown";
const RESOLVED_BY_LOOP: &str = "_canonical_repo_mutation_scope_resolved_by_loop_binding";
const NAVIGATION_SCOPE_PATHS: &str = "_canonical_code_navigation_scope_paths";

/// `_PendingSourceRead`: a nested source read kept private until an enclosing binding
/// proves its operands.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PendingSourceRead {
    pub(crate) paths: Vec<String>,
    pub(crate) words: Vec<String>,
    pub(crate) raw_words: Vec<String>,
    pub(crate) root: Option<String>,
    pub(crate) scope: Map<String, Value>,
    pub(crate) binding_preserved: bool,
}

impl PendingSourceRead {
    /// The record as it travels in segment metadata.
    pub(crate) fn to_value(&self) -> Value {
        json!({
            "paths": self.paths,
            "words": self.words,
            "raw_words": self.raw_words,
            "root": self.root,
            "scope": self.scope,
            "binding_preserved": self.binding_preserved,
        })
    }

    /// A record read back from segment metadata; `None` when it is not one.
    pub(crate) fn from_value(value: &Value) -> Option<Self> {
        let record = value.as_object()?;
        Some(Self {
            paths: strings(record.get("paths")),
            words: strings(record.get("words")),
            raw_words: strings(record.get("raw_words")),
            root: record.get("root").and_then(Value::as_str).map(str::to_owned),
            scope: record.get("scope")?.as_object()?.clone(),
            binding_preserved: record.get("binding_preserved").is_some_and(truthy),
        })
    }
}

/// The string items of a JSON list; anything else reads as empty, like `.get(key, ())`.
pub(crate) fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// `list(dict.fromkeys(items))`.
pub(crate) fn dedupe(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

fn push_unique(list: &mut Vec<String>, item: &str) {
    if !list.iter().any(|existing| existing == item) {
        list.push(item.to_owned());
    }
}

/// A segment's `extra` when Python would read it as truthy.
fn present(item: &ShellSegmentMetadata) -> Option<&Map<String, Value>> {
    item.extra.as_ref().filter(|extra| !extra.is_empty())
}

fn flag(extra: &Map<String, Value>, key: &str) -> bool {
    extra.get(key).is_some_and(truthy)
}

fn read_scope(value: Option<&Value>) -> ReadScope {
    match value.and_then(Value::as_str) {
        Some("line_range") => ReadScope::LineRange,
        Some("byte_range") => ReadScope::ByteRange,
        _ => ReadScope::FullFile,
    }
}

/// `item.navigation_paths or item.paths`.
fn navigation_or_paths(item: &ShellSegmentMetadata) -> &[String] {
    if item.navigation_paths.is_empty() {
        &item.paths
    } else {
        &item.navigation_paths
    }
}

/// `_segment_command_is_known` (:30).
fn segment_command_is_known(item: &ShellSegmentMetadata) -> bool {
    item.kind != SegmentKind::Execute
        || item.repo_mutation
        || item.neutral_setup
        || item.read_only_pipeline_filter
        || item.extra_flag(NAVIGATION_ACTION)
}

/// `_navigation_prefix_preserves_binding` (:40).
fn navigation_prefix_preserves_binding(prefix: &[ShellSegmentMetadata], variable: &str) -> bool {
    let mut start = 0;
    for (index, item) in prefix.iter().enumerate() {
        let header = item.loop_binding_variable.as_deref() == Some(variable)
            && !item.paths.is_empty()
            && loop_header_words_are_literal(&item.shell_words, &item.shell_raw_words);
        if header || item.assignment_bindings.iter().any(|(name, _)| name == variable) {
            start = index + 1;
        }
    }
    prefix[start..].iter().all(|item| {
        shell_segment_preserves_loop_binding(
            &item.shell_words,
            variable,
            segment_command_is_known(item),
        )
    })
}

type Bindings = BTreeMap<String, Vec<String>>;

/// `_resolve_pending_source_read` (:59): a published navigation segment, or the record
/// still pending under the enclosing bindings.
fn resolve_pending_source_read(
    record: &PendingSourceRead,
    bindings: &Bindings,
    prefix: &[ShellSegmentMetadata],
    disqualified: &BTreeSet<String>,
    navigation: &mut dyn Navigation,
) -> (Option<Map<String, Value>>, Option<PendingSourceRead>) {
    let mut paths = Vec::new();
    let mut preserved = record.binding_preserved;
    let mut unresolved = false;
    let mut bound_operand = false;
    for path in &record.paths {
        let reference = plain_loop_binding_reference(path, &record.words, &record.raw_words);
        match reference.and_then(|(variable, suffix)| {
            bindings.get(&variable).map(|values| (variable, suffix, values))
        }) {
            Some((variable, suffix, values)) => {
                bound_operand = true;
                paths.extend(values.iter().map(|value| format!("{value}{suffix}")));
                preserved &= !disqualified.contains(&variable)
                    && navigation_prefix_preserves_binding(prefix, &variable);
            }
            None => {
                paths.push(path.clone());
                unresolved |= path_is_unresolved(path, record.root.as_deref());
            }
        }
    }
    let scope = &record.scope;
    if bound_operand && !preserved {
        let mut segment = scope.clone();
        segment.insert("canonical_file_paths".into(), json!(record.paths));
        return (Some(segment), None);
    }
    let found = navigation.source_read(
        &paths,
        SourceRead {
            line_count: scope.get("canonical_source_line_count").and_then(Value::as_u64),
            byte_count: scope.get("canonical_source_byte_count").and_then(Value::as_u64),
            read_scope: read_scope(scope.get("canonical_source_read_scope")),
            defer_unresolved: false,
        },
    );
    if !found.is_empty() {
        // A possible intervening rebind cannot inherit short-file/ignored-path exemptions.
        let mut segment = found;
        for key in [
            "_canonical_source_read_output_channels",
            "canonical_code_navigation_script_execution",
        ] {
            if let Some(value) = scope.get(key) {
                segment.insert(key.into(), value.clone());
            }
        }
        let published = if preserved { paths } else { record.paths.clone() };
        segment.insert("canonical_file_paths".into(), json!(published));
        return (Some(segment), None);
    }
    if unresolved {
        preserved &= record.paths.iter().all(|path| {
            plain_loop_binding_reference(path, &record.words, &record.raw_words).is_none_or(
                |(variable, _)| {
                    !disqualified.contains(&variable)
                        && navigation_prefix_preserves_binding(prefix, &variable)
                },
            )
        });
        let pending = PendingSourceRead {
            binding_preserved: preserved,
            ..record.clone()
        };
        return (None, Some(pending));
    }
    (None, None)
}

/// Whether `path` still holds a shell expansion once a literal `root` prefix is removed.
pub(crate) fn path_is_unresolved(path: &str, root: Option<&str>) -> bool {
    let root = root.filter(|root| !root.is_empty());
    if root == Some(path) {
        return false;
    }
    let path = match root {
        Some(root) => path
            .strip_prefix(&format!("{}/", root.trim_end_matches('/')))
            .unwrap_or(path),
        None => path,
    };
    contains_unexpanded_shell_reference(path)
}

/// Fail closed when shell parsing cannot resolve a mutation's scope: the canonical tool
/// metadata of a low-confidence repository write of unknown scope.
pub(crate) fn unknown_write_metadata() -> Map<String, Value> {
    let mut extra = Map::new();
    extra.insert(
        "canonical_repo_mutation_scope_unknown".into(),
        Value::Bool(true),
    );
    build_canonical_tool_metadata("write", &[], &[], true, "low", Some(extra))
}

/// `_build_canonical_tool_metadata` (:132).
pub(crate) fn build_canonical_tool_metadata(
    kind: &str,
    paths: &[String],
    write_paths: &[String],
    repo_mutation: bool,
    confidence: &str,
    extra: Option<Map<String, Value>>,
) -> Map<String, Value> {
    let mut data = Map::new();
    data.insert("canonical_tool_kind".into(), json!(kind));
    data.insert("canonical_tool_confidence".into(), json!(confidence));
    if let Some(first) = paths.first() {
        data.insert("canonical_file_paths".into(), json!(paths));
        data.insert("canonical_file_path".into(), json!(first));
    }
    if let Some(first) = write_paths.first() {
        data.insert("canonical_write_file_paths".into(), json!(write_paths));
        data.insert("canonical_write_file_path".into(), json!(first));
    }
    if repo_mutation {
        data.insert("canonical_repo_mutation".into(), Value::Bool(true));
    }
    data.extend(extra.unwrap_or_default());
    data
}

/// `_without_code_index_navigation` (:159).
pub(crate) fn without_code_index_navigation(extra: Option<&Map<String, Value>>) -> Map<String, Value> {
    let mut data = extra.cloned().unwrap_or_default();
    data.remove("canonical_code_index_navigation");
    data.remove("canonical_code_index_command");
    data
}

fn action(extra: &Map<String, Value>) -> Option<&str> {
    extra.get(NAVIGATION_ACTION).and_then(Value::as_str)
}

/// `_merge_code_navigation_extra` (:168).
fn merge_code_navigation_extra(metadata: &[&ShellSegmentMetadata]) -> Map<String, Value> {
    let extras: Vec<&Map<String, Value>> = metadata.iter().filter_map(|item| present(item)).collect();
    let mut merged = Map::new();
    for extra in &extras {
        merged.extend(extra.iter().map(|(key, value)| (key.clone(), value.clone())));
    }
    for key in [
        "canonical_git_force_checkout_roots",
        "canonical_git_sequencer_scope_paths",
        "canonical_git_operation_roots",
        "canonical_git_mutation_cwds",
    ] {
        let values: Vec<Value> = extras
            .iter()
            .filter_map(|extra| extra.get(key).and_then(Value::as_array))
            .flatten()
            .cloned()
            .collect();
        if !values.is_empty() {
            let mut unique: Vec<Value> = Vec::new();
            for value in values {
                if !unique.contains(&value) {
                    unique.push(value);
                }
            }
            merged.insert(key.into(), Value::Array(unique));
        }
    }
    let broad: Vec<&Value> = extras.iter().filter_map(|extra| extra.get(NAVIGATION_BROAD)).collect();
    let any_broad = broad.iter().any(|value| truthy(value));
    if extras.iter().any(|extra| action(extra) == Some("search")) {
        merged.insert(NAVIGATION_ACTION.into(), json!("search"));
        merged.insert(
            NAVIGATION_BROAD.into(),
            json!(if broad.is_empty() { true } else { any_broad }),
        );
        let searches: Vec<_> = extras
            .iter()
            .filter(|extra| action(extra) == Some("search"))
            .collect();
        if searches
            .iter()
            .all(|extra| flag(extra, "canonical_search_revision_scoped"))
        {
            merged.insert("canonical_search_revision_scoped".into(), Value::Bool(true));
        } else {
            merged.remove("canonical_search_revision_scoped");
        }
    } else if extras.iter().any(|extra| action(extra) == Some("read")) {
        merged.insert(NAVIGATION_ACTION.into(), json!("read"));
        if !broad.is_empty() {
            merged.insert(NAVIGATION_BROAD.into(), json!(any_broad));
        }
    }
    merged
}

/// `_gate_rewritable_scripts` (:213): invalidate file-backed evidence when another
/// segment may write. A body is classified as it reads now; any other write in the
/// command, before it, beside it in a pipeline or on a later loop pass, may rewrite it.
pub(crate) fn gate_rewritable_scripts(
    metadata: Vec<ShellSegmentMetadata>,
) -> Vec<ShellSegmentMetadata> {
    let writes: Vec<bool> = metadata
        .iter()
        .map(|item| !item.proven_read_only() || !item.write_paths.is_empty())
        .collect();
    metadata
        .into_iter()
        .enumerate()
        .map(|(index, mut item)| {
            let other_writes = writes
                .iter()
                .enumerate()
                .any(|(other, &write)| write && other != index);
            if let Some(extra) = item.extra.as_mut().filter(|extra| !extra.is_empty())
                && other_writes
            {
                if flag(extra, "canonical_script_bodies") {
                    extra.insert("canonical_script_execution".into(), Value::Bool(true));
                }
                if flag(extra, "_canonical_patch_input_paths") {
                    extra.insert(SCOPE_UNKNOWN.into(), Value::Bool(true));
                }
            }
            item
        })
        .collect()
}

/// `_loop_bound_sed_program_is_inert` (:243).
fn loop_bound_sed_program_is_inert(item: &ShellSegmentMetadata, loop_bindings: &Bindings) -> bool {
    let Some(program) = item
        .extra
        .as_ref()
        .and_then(|extra| extra.get("_canonical_sed_bsd_program"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    let Some((variable, suffix)) =
        plain_loop_binding_reference(program, &item.shell_words, &item.shell_raw_words)
    else {
        return false;
    };
    loop_bindings.get(&variable).is_some_and(|values| {
        values
            .iter()
            .all(|bound| sed_write_paths(&format!("{bound}{suffix}"), true) == (Vec::new(), false))
    })
}

/// Resolve `path` through a live loop binding: the bound values with the suffix.
fn bound_values(item: &ShellSegmentMetadata, path: &str, bindings: &Bindings) -> Option<Vec<String>> {
    let (variable, suffix) =
        plain_loop_binding_reference(path, &item.shell_words, &item.shell_raw_words)?;
    bindings
        .get(&variable)
        .map(|values| values.iter().map(|value| format!("{value}{suffix}")).collect())
}

/// Everything the segment merge accumulates across segments.
#[derive(Default)]
struct Merge {
    paths: Vec<String>,
    mutation_paths: Vec<String>,
    read_operand_paths: Vec<String>,
    target_paths: Vec<String>,
    edit_paths: Vec<String>,
    dirty_edit_paths: Vec<String>,
    write_paths: Vec<String>,
    tree_paths: Vec<String>,
    tree_cwds: BTreeMap<String, Vec<String>>,
    unresolved_execution_paths: Vec<String>,
    tree_scope_unknown: bool,
    mutation_scope_unknown: bool,
    unresolved_by_loop: bool,
    saw_unexpanded_mutation_path: bool,
    navigation_scope_unknown: bool,
    navigation_scope_paths: Vec<String>,
    navigation_segments: Vec<Value>,
    pending_reads: Vec<PendingSourceRead>,
}

/// `_merge_shell_segment_metadata` (:259).
pub(crate) fn merge_shell_segment_metadata(
    metadata: &[ShellSegmentMetadata],
    navigation: &mut dyn Navigation,
) -> Map<String, Value> {
    let active: Vec<&ShellSegmentMetadata> = metadata
        .iter()
        .filter(|item| !item.neutral_setup && !item.read_only_pipeline_filter)
        .collect();
    if active.is_empty() {
        let mut extra = Map::new();
        let read_only = metadata.iter().all(ShellSegmentMetadata::proven_read_only);
        extra.insert("canonical_read_only".into(), json!(read_only));
        return build_canonical_tool_metadata("execute", &[], &[], false, "high", Some(extra));
    }
    let mut merge = Merge::default();
    let mut loop_bindings = Bindings::new();
    let disqualified: BTreeSet<String> = metadata
        .iter()
        .flat_map(|item| shell_loop_binding_disqualifications(&item.shell_words))
        .collect();
    for (index, item) in metadata.iter().enumerate() {
        let prefix = &metadata[..=index];
        let incoming = loop_bindings.clone();
        let known = segment_command_is_known(item);
        loop_bindings
            .retain(|variable, _| shell_segment_preserves_loop_binding(&item.shell_words, variable, known));
        if let Some(variable) = &item.loop_binding_variable {
            if !disqualified.contains(variable)
                && !item.paths.is_empty()
                && loop_header_words_are_literal(&item.shell_words, &item.shell_raw_words)
            {
                loop_bindings.insert(variable.clone(), item.paths.clone());
            } else {
                loop_bindings.remove(variable);
            }
        }
        for (variable, value) in &item.assignment_bindings {
            if !disqualified.contains(variable) && loop_binding_variable_is_stable(variable) {
                loop_bindings.insert(variable.clone(), vec![value.clone()]);
            }
        }
        merge_navigation(&mut merge, item, prefix, &incoming, &loop_bindings, &disqualified, navigation);
        merge_mutation(&mut merge, item, &loop_bindings);
    }
    finish(merge, metadata, &active)
}

/// The navigation half of one segment's merge (:331-385).
fn merge_navigation(
    merge: &mut Merge,
    item: &ShellSegmentMetadata,
    prefix: &[ShellSegmentMetadata],
    incoming: &Bindings,
    loop_bindings: &Bindings,
    disqualified: &BTreeSet<String>,
    navigation: &mut dyn Navigation,
) {
    let Some(extra) = present(item) else {
        return;
    };
    let quiet = item.neutral_setup || item.read_only_pipeline_filter;
    if !quiet {
        let mut records: Vec<PendingSourceRead> = extra
            .get(PENDING_READS)
            .and_then(Value::as_array)
            .map(|records| records.iter().filter_map(PendingSourceRead::from_value).collect())
            .unwrap_or_default();
        if let Some(deferred) = extra.get(DEFERRED_READ).filter(|value| truthy(value)) {
            records.push(PendingSourceRead {
                paths: navigation_or_paths(item).to_vec(),
                words: item.shell_words.clone(),
                raw_words: item.shell_raw_words.clone(),
                root: item.literal_path_root.clone(),
                scope: deferred.as_object().cloned().unwrap_or_default(),
                binding_preserved: true,
            });
        }
        let mut bindings = incoming.clone();
        bindings.extend(loop_bindings.iter().map(|(key, value)| (key.clone(), value.clone())));
        for record in &records {
            let (segment, pending) =
                resolve_pending_source_read(record, &bindings, prefix, disqualified, navigation);
            merge.navigation_segments.extend(segment.map(Value::Object));
            merge.pending_reads.extend(pending);
        }
        if flag(extra, NAVIGATION_SEGMENTS) {
            let segments = extra.get(NAVIGATION_SEGMENTS).and_then(Value::as_array);
            merge.navigation_segments.extend(segments.into_iter().flatten().cloned());
        } else if flag(extra, NAVIGATION_ACTION) {
            let mut paths = Vec::new();
            for path in navigation_or_paths(item) {
                match bound_values(item, path, loop_bindings) {
                    Some(values) => paths.extend(values),
                    None => paths.push(path.clone()),
                }
            }
            let mut segment = extra.clone();
            segment.insert("canonical_file_paths".into(), json!(paths));
            merge.navigation_segments.push(Value::Object(segment));
        }
    }
    if !flag(extra, NAVIGATION_ACTION) {
        return;
    }
    let root = item.literal_path_root.as_deref();
    for path in strings(extra.get(NAVIGATION_SCOPE_PATHS)) {
        if path_is_unresolved(&path, root) {
            merge.navigation_scope_unknown = true;
        } else {
            push_unique(&mut merge.navigation_scope_paths, &path);
        }
    }
    for path in navigation_or_paths(item) {
        if !path_is_unresolved(path, root) {
            continue;
        }
        match bound_values(item, path, loop_bindings) {
            Some(values) => values.iter().for_each(|value| push_unique(&mut merge.paths, value)),
            None => merge.navigation_scope_unknown = true,
        }
    }
}

/// The mutation and write-scope half of one segment's merge (:386-485).
fn merge_mutation(merge: &mut Merge, item: &ShellSegmentMetadata, loop_bindings: &Bindings) {
    let root = item.literal_path_root.as_deref();
    let extra = present(item);
    let item_reads: BTreeSet<String> = strings(extra.and_then(|extra| extra.get(READ_OPERAND_PATHS)))
        .into_iter()
        .collect();
    let unresolved_mutation_paths: Vec<&String> = if item.repo_mutation {
        item.paths
            .iter()
            .filter(|path| path_is_unresolved(path, root) && !item_reads.contains(*path))
            .collect()
    } else {
        Vec::new()
    };
    let opaque_scope = extra.is_some_and(|extra| {
        flag(extra, SCOPE_UNKNOWN)
            && !flag(extra, RESOLVED_BY_LOOP)
            && !loop_bound_sed_program_is_inert(item, loop_bindings)
    });
    if item.repo_mutation && ((item.kind == SegmentKind::Write && item.paths.is_empty()) || opaque_scope) {
        // A sibling's literal paths cannot resolve this segment's opaque write.
        merge.mutation_scope_unknown = true;
        merge.unresolved_by_loop = true;
    }
    let explicit = |key: &str| {
        extra
            .and_then(|extra| extra.get(key))
            .filter(|value| !value.is_null())
            .map(|value| strings(Some(value)))
    };
    let explicit_edit_paths = explicit("canonical_edit_file_paths");
    let explicit_dirty_edit_paths = explicit("canonical_dirty_edit_paths");
    if item.repo_mutation
        && let Some(paths) = &explicit_dirty_edit_paths
    {
        paths.iter().for_each(|path| push_unique(&mut merge.dirty_edit_paths, path));
    }
    let edits = |path: &str| explicit_edit_paths.as_ref().is_none_or(|paths| paths.iter().any(|edit| edit == path));
    if !unresolved_mutation_paths.is_empty() {
        merge.mutation_scope_unknown = true;
        merge.saw_unexpanded_mutation_path = true;
        for path in unresolved_mutation_paths {
            let Some(values) = bound_values(item, path, loop_bindings) else {
                merge.unresolved_by_loop = true;
                continue;
            };
            for resolved in values {
                push_unique(&mut merge.mutation_paths, &resolved);
                if explicit_dirty_edit_paths.is_none() {
                    push_unique(&mut merge.dirty_edit_paths, &resolved);
                }
                if edits(&resolved) {
                    push_unique(&mut merge.edit_paths, &resolved);
                }
            }
        }
    }
    for path in item.paths.iter().filter(|path| !path_is_unresolved(path, root)) {
        push_unique(&mut merge.paths, path);
        if item.repo_mutation {
            if item_reads.contains(path) {
                merge.read_operand_paths.push(path.clone());
            } else {
                merge.target_paths.push(path.clone());
            }
            push_unique(&mut merge.mutation_paths, path);
            if explicit_dirty_edit_paths.is_none() {
                push_unique(&mut merge.dirty_edit_paths, path);
            }
            if edits(path) {
                push_unique(&mut merge.edit_paths, path);
            }
        }
    }
    for path in item.write_paths.iter().filter(|path| !path_is_unresolved(path, root)) {
        push_unique(&mut merge.write_paths, path);
    }
    let Some(extra) = extra else {
        return;
    };
    merge.tree_scope_unknown |= flag(extra, "canonical_tree_write_scope_unknown");
    if let Some(cwds) = extra.get("canonical_tree_write_cwds").and_then(Value::as_object) {
        for (path, cwds) in cwds {
            merge
                .tree_cwds
                .entry(path.clone())
                .or_default()
                .extend(strings(Some(cwds)));
        }
    }
    for (key, scope_paths) in [
        ("canonical_tree_write_paths", &mut merge.tree_paths),
        (
            "canonical_unresolved_execution_paths",
            &mut merge.unresolved_execution_paths,
        ),
    ] {
        for path in strings(extra.get(key)) {
            if !path_is_unresolved(&path, root) {
                scope_paths.push(path);
                continue;
            }
            match bound_values(item, &path, loop_bindings) {
                Some(values) => scope_paths.extend(values),
                // A surrounding loop may bind a nested body's destination.
                None => scope_paths.push(path),
            }
        }
    }
}

/// The merged metadata (:487-574).
fn finish(
    merge: Merge,
    metadata: &[ShellSegmentMetadata],
    active: &[&ShellSegmentMetadata],
) -> Map<String, Value> {
    let pure_gcode_navigation = metadata.iter().any(|item| item.pure_gcode_navigation)
        && metadata.iter().all(|item| {
            item.neutral_setup || item.pure_gcode_navigation || item.read_only_pipeline_filter
        });
    let kind = [SegmentKind::Write, SegmentKind::Search, SegmentKind::Read]
        .into_iter()
        .find(|kind| active.iter().any(|item| item.kind == *kind))
        .unwrap_or(SegmentKind::Execute);
    let mut extra = merge_code_navigation_extra(active);
    let formatter = "canonical_formatter_mutation";
    if active.iter().any(|item| item.extra_flag(formatter))
        && active
            .iter()
            .any(|item| !item.extra_flag(formatter) && !item.proven_read_only())
    {
        extra.insert(
            "canonical_mixed_formatter_mutation".into(),
            Value::Bool(true),
        );
    }
    if !merge.unresolved_execution_paths.is_empty() {
        extra.insert(
            "canonical_unresolved_execution_paths".into(),
            json!(dedupe(merge.unresolved_execution_paths)),
        );
    }
    if !merge.tree_paths.is_empty() {
        extra.insert(
            "canonical_tree_write_paths".into(),
            json!(dedupe(merge.tree_paths.iter().cloned())),
        );
    }
    // Keep cwd paired with its destination through nested shell/loop merges. Once a
    // positive binding resolves the destination, its fallback is unused.
    extra.remove("canonical_tree_write_cwds");
    if !merge.tree_cwds.is_empty() {
        let cwds: Map<String, Value> = merge
            .tree_cwds
            .into_iter()
            .filter(|(path, _)| merge.tree_paths.contains(path))
            .map(|(path, cwds)| (path, json!(dedupe(cwds))))
            .collect();
        extra.insert("canonical_tree_write_cwds".into(), Value::Object(cwds));
    }
    if merge.tree_scope_unknown {
        extra.insert("canonical_tree_write_scope_unknown".into(), Value::Bool(true));
    }
    // A read beside an opaque execution is not a read-only shell program.
    let read_only = metadata.iter().all(ShellSegmentMetadata::proven_read_only);
    extra.insert("canonical_read_only".into(), json!(read_only));
    if extra.contains_key("canonical_edit_file_paths") {
        // Scope-only segments authorize the command without claiming a directory.
        extra.insert("canonical_edit_file_paths".into(), json!(merge.edit_paths));
    }
    if extra.contains_key("canonical_dirty_edit_paths") {
        extra.insert("canonical_dirty_edit_paths".into(), json!(merge.dirty_edit_paths));
    }
    extra.remove(DEFERRED_READ);
    extra.remove(PENDING_READS);
    if !merge.pending_reads.is_empty() {
        let records = merge.pending_reads.iter().map(PendingSourceRead::to_value).collect();
        extra.insert(PENDING_READS.into(), Value::Array(records));
    }
    extra.insert(
        NAVIGATION_SEGMENTS.into(),
        Value::Array(merge.navigation_segments),
    );
    if !pure_gcode_navigation {
        extra = without_code_index_navigation(Some(&extra));
    }
    // Every level's classified script bodies, which a single extra would overwrite.
    let script_bodies: BTreeSet<String> = active
        .iter()
        .filter_map(|item| present(item))
        .flat_map(|extra| strings(extra.get("canonical_script_bodies")))
        .collect();
    if !script_bodies.is_empty() {
        extra.insert("canonical_script_bodies".into(), json!(script_bodies));
    }
    let write = kind == SegmentKind::Write;
    if merge.mutation_scope_unknown && write {
        extra.insert(SCOPE_UNKNOWN.into(), Value::Bool(true));
    }
    extra.remove(READ_OPERAND_PATHS);
    let reads: Vec<String> = merge
        .read_operand_paths
        .iter()
        .filter(|path| !merge.target_paths.contains(path))
        .cloned()
        .collect();
    if write && !reads.is_empty() {
        extra.insert(READ_OPERAND_PATHS.into(), json!(dedupe(reads)));
    }
    if active.iter().any(|item| item.unverified_write_scope) {
        extra.insert("_canonical_repo_mutation_scope_unverified".into(), Value::Bool(true));
    }
    if merge.saw_unexpanded_mutation_path && !merge.unresolved_by_loop {
        extra.insert(RESOLVED_BY_LOOP.into(), Value::Bool(true));
    } else if merge.mutation_scope_unknown {
        extra.remove(RESOLVED_BY_LOOP);
    }
    if merge.navigation_scope_paths.is_empty() {
        extra.remove(NAVIGATION_SCOPE_PATHS);
    } else {
        extra.insert(NAVIGATION_SCOPE_PATHS.into(), json!(merge.navigation_scope_paths));
    }
    if merge.navigation_scope_unknown {
        extra.insert("_canonical_code_navigation_scope_unknown".into(), Value::Bool(true));
    }
    // Only paths proved to belong to mutating segments are published. A live loop binding
    // promotes its header paths into that set when the body references the variable. An
    // empty mutation set is not a licence to relax: path scope treats it as unknown.
    let effective = if write { &merge.mutation_paths } else { &merge.paths };
    let confidence = if active.iter().any(|item| item.confidence == super::segments::Confidence::Low) {
        "low"
    } else {
        "high"
    };
    build_canonical_tool_metadata(
        kind.as_str(),
        effective,
        &merge.write_paths,
        active.iter().any(|item| item.repo_mutation),
        confidence,
        Some(extra),
    )
}

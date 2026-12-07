//! The pair 6 route table and replay path for the segment-classification modules.
//!
//! `fixture::ROUTES` keeps the lexical inventory and its 141-row pin. This second table
//! routes every row of the pair 6 modules: rows pair 6 replays, rows RULE-N2 owns and
//! rows pair 8 owns. The pair 6 replay accepts filesystem `setup`, the `{repo}` root and
//! the Python constructors these rows use; the classifiers stay crate-private, so the
//! entry dispatch comes from the crate's unit tests.

use super::normalize_support::entry::Outcome;
use super::normalize_support::fixture::{Call, Construct, Corpus, Route, Vector, route};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path};

const PREFIX: &str = "gobby.hooks.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pair6Route {
    Pair6,
    RuleN2,
    Pair8,
}

/// Every entry of the pair 6 modules with its owner and pinned row count.
const PAIR6_ROUTES: &[(&str, Pair6Route, usize)] = &[
    (
        "_normalization_archives._option_directories",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_archives._other_archive_destinations",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_archives._unzip_destination",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_archives.classify_archive_command",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_archives.classify_ditto_command",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_base_commands._classify_for_loop_header",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_base_commands._count_only_reader",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_base_commands._formatter_mutates",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_base_commands._names_uv_project_variable",
        Pair6Route::Pair8,
        2,
    ),
    (
        "_normalization_base_commands._uv_lockfile_targets",
        Pair6Route::Pair8,
        2,
    ),
    (
        "_normalization_base_commands._uv_project_is_proven",
        Pair6Route::Pair8,
        2,
    ),
    (
        "_normalization_base_commands.apply_uv_project_redirect",
        Pair6Route::Pair8,
        2,
    ),
    (
        "_normalization_base_commands.classify_base_command",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_base_commands.execution_context_is_read_only",
        Pair6Route::Pair6,
        3,
    ),
    (
        "_normalization_base_commands.unresolved_execution_metadata",
        Pair6Route::Pair6,
        4,
    ),
    (
        "_normalization_base_commands.unwrap_execution_command",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_base_commands.xargs_reader",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_bindings._literal_assignment_bindings",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_bindings._literal_assignment_values",
        Pair6Route::Pair6,
        3,
    ),
    (
        "_normalization_bindings._loop_binding_variable_is_stable",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_bindings._loop_header_words_are_literal",
        Pair6Route::Pair6,
        3,
    ),
    (
        "_normalization_bindings._plain_loop_binding_reference",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_bindings._raw_shell_word_is_literal",
        Pair6Route::Pair6,
        3,
    ),
    (
        "_normalization_bindings._shell_loop_binding_disqualifications",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_bindings._shell_option_setup",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_bindings._shell_segment_preserves_loop_binding",
        Pair6Route::Pair6,
        3,
    ),
    (
        "_normalization_compound.case_arm_tokens",
        Pair6Route::Pair6,
        1,
    ),
    (
        "_normalization_compound.case_pattern_process_bodies",
        Pair6Route::Pair6,
        1,
    ),
    (
        "_normalization_compound.command_substitution_bodies",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_compound.heredoc_substitution_bodies",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_compound.process_substitution_bodies",
        Pair6Route::Pair6,
        1,
    ),
    (
        "_normalization_compound.scan_function_program",
        Pair6Route::Pair6,
        3,
    ),
    (
        "_normalization_compound.shell_function_bodies",
        Pair6Route::Pair6,
        3,
    ),
    ("_normalization_env._prefix", Pair6Route::Pair6, 2),
    ("_normalization_env._utility_command", Pair6Route::Pair6, 3),
    ("_normalization_env.env_command", Pair6Route::Pair6, 2),
    (
        "_normalization_env.env_directory_operands",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_env.strip_shell_wrappers",
        Pair6Route::Pair6,
        4,
    ),
    (
        "_normalization_file_commands.classify_file_command",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_interpreter_segments._classify_stdin_python",
        Pair6Route::RuleN2,
        3,
    ),
    (
        "_normalization_interpreter_segments._python_write_segment",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_metadata._build_canonical_tool_metadata",
        Pair6Route::RuleN2,
        2,
    ),
    (
        "_normalization_metadata._gate_rewritable_scripts",
        Pair6Route::RuleN2,
        2,
    ),
    (
        "_normalization_metadata._merge_shell_segment_metadata",
        Pair6Route::RuleN2,
        2,
    ),
    (
        "_normalization_metadata._path_is_unresolved",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_metadata._unknown_write_metadata",
        Pair6Route::Pair6,
        1,
    ),
    (
        "_normalization_metadata._without_code_index_navigation",
        Pair6Route::RuleN2,
        2,
    ),
    (
        "_normalization_operands._curl_output_paths",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_operands._file_command_operands",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_operands._file_transfer_paths",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_operands._find_has_mutation_predicate",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_operands._git_add_positional_args_after",
        Pair6Route::Pair8,
        2,
    ),
    (
        "_normalization_operands._git_grep_is_revision_scoped",
        Pair6Route::Pair8,
        2,
    ),
    (
        "_normalization_operands._git_restore_positional_args_after",
        Pair6Route::Pair8,
        2,
    ),
    (
        "_normalization_operands._grep_is_recursive",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_operands._resolve_long_option",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_operands._search_command_paths",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_operands._search_has_pattern_option",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_operands._search_value_options",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_operands._shell_positional_args_after",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_operands._sort_output_paths",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_operands._tar_extract_paths",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_operands._truncate_positional_paths",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_operands.rg_preprocessor",
        Pair6Route::Pair6,
        2,
    ),
    ("_normalization_patch._patch_options", Pair6Route::Pair6, 2),
    (
        "_normalization_patch._single_unified_diff",
        Pair6Route::Pair6,
        2,
    ),
    ("_normalization_patch.classify_patch", Pair6Route::Pair6, 2),
    (
        "_normalization_paths._append_unique_path",
        Pair6Route::Pair6,
        3,
    ),
    (
        "_normalization_paths._compact_tool_name",
        Pair6Route::RuleN2,
        2,
    ),
    (
        "_normalization_paths._extract_apply_patch_text",
        Pair6Route::RuleN2,
        2,
    ),
    (
        "_normalization_paths._extract_change_path",
        Pair6Route::RuleN2,
        2,
    ),
    (
        "_normalization_paths._extract_tool_input_paths",
        Pair6Route::RuleN2,
        2,
    ),
    (
        "_normalization_paths._is_structured_file_mutation",
        Pair6Route::RuleN2,
        2,
    ),
    (
        "_normalization_paths._normalize_apply_patch_input",
        Pair6Route::RuleN2,
        2,
    ),
    (
        "_normalization_paths._normalize_file_change_input",
        Pair6Route::RuleN2,
        2,
    ),
    (
        "_normalization_paths._parse_apply_patch_paths",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_paths._setdefault_tool_input_paths",
        Pair6Route::RuleN2,
        2,
    ),
    (
        "_normalization_paths._structured_write_paths",
        Pair6Route::RuleN2,
        2,
    ),
    (
        "_normalization_paths.extract_structured_mutation_paths",
        Pair6Route::RuleN2,
        2,
    ),
    (
        "_normalization_pipeline._interpreter_reads_program_from_stdin",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_pipeline._is_neutral_echo_segment",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_pipeline._is_read_only_pipeline_stage",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_pipeline._stdin_program_interpreter",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_redirects._extract_redirection_paths",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_redirects.extract_redirection_paths",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_redirects.has_mutating_output_redirection",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_redirects.is_benign_redirect_target",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_redirects.redirect_source_read_metadata",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_redirects.source_output_destinations",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_redirects.tee_output_channels",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_sed.classify_sed_segment",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_segments._bound_pipeline_reads",
        Pair6Route::RuleN2,
        2,
    ),
    (
        "_normalization_segments._mark_pipeline_read_escape",
        Pair6Route::Pair6,
        2,
    ),
    (
        "_normalization_segments._pipeline_filter_output_line_bound",
        Pair6Route::RuleN2,
        3,
    ),
    (
        "_normalization_segments._split_shell_segments",
        Pair6Route::Pair6,
        2,
    ),
];

/// Rows routed by exact id, overriding their entry's owner. Each id must match exactly
/// one corpus row of a pair 6 entry.
const PAIR6_ID_ROUTES: &[(&str, Pair6Route)] = &[
    // `git push` needs pair 8's Git classification; green 8 replays this row. Until
    // then green 6 must give the command an unresolved outcome, never a write.
    (
        "contrast-_normalization_base_commands.classify_base_command",
        Pair6Route::Pair8,
    ),
    // Both expectations come from RULE-N2's code navigation, which reaches pair 6 only
    // through the `Navigation` trait (normalize/navigation.rs).
    (
        "realistic-hooks._normalization_base_commands._count_only_reader",
        Pair6Route::RuleN2,
    ),
    (
        "contrast-_normalization_base_commands._count_only_reader",
        Pair6Route::RuleN2,
    ),
];

const PAIR6_ROWS: usize = 148;
const PAIR8_ROWS: usize = 15;
const RULE_N2_ROWS: usize = 38;
/// Rows of the two lexical entries `fixture::ROUTES` sends to pair 6.
const LEXICAL_ROWS: usize = 5;
/// Pair 6 rows of `OPERAND_MODULES`, replayed by their own driver.
const OPERAND_ROWS: usize = 46;
const OPERAND_MODULES: [&str; 4] = [
    "_normalization_operands",
    "_normalization_archives",
    "_normalization_patch",
    "_normalization_sed",
];

/// The corpus modules pair 6 owns. Pinned by hand, so a module that loses every route
/// still has its rows checked against the route table.
const PAIR6_MODULES: [&str; 15] = [
    "_normalization_archives",
    "_normalization_base_commands",
    "_normalization_bindings",
    "_normalization_compound",
    "_normalization_env",
    "_normalization_file_commands",
    "_normalization_interpreter_segments",
    "_normalization_metadata",
    "_normalization_operands",
    "_normalization_patch",
    "_normalization_paths",
    "_normalization_pipeline",
    "_normalization_redirects",
    "_normalization_sed",
    "_normalization_segments",
];

/// The other `_normalization_*` corpus modules, owned by other pairs. A new corpus
/// module is in neither list and fails the inventory until someone routes it.
const OTHER_NORMALIZATION_MODULES: [&str; 10] = [
    "_normalization_apply_rewrite",
    "_normalization_canonical",
    "_normalization_git",
    "_normalization_git_apply",
    "_normalization_mcp",
    "_normalization_notifications",
    "_normalization_shell",
    "_normalization_shell_stdin",
    "_normalization_tool_input",
    "_normalization_tools",
];

fn module(name: &str) -> Option<&str> {
    name.split_once('.').map(|(module, _)| module)
}

/// The owner of a row of a pair 6 module, or `None` for a row outside them.
pub fn pair6_route(vector: &Vector) -> Option<Pair6Route> {
    let name = vector.entry.strip_prefix(PREFIX)?;
    let owner = PAIR6_ROUTES
        .iter()
        .find_map(|&(entry, owner, _)| (entry == name).then_some(owner))?;
    Some(
        PAIR6_ID_ROUTES
            .iter()
            .find_map(|&(id, owner)| (id == vector.id).then_some(owner))
            .unwrap_or(owner),
    )
}

/// Whether pair 6 replays `vector`, through either route table.
pub fn replayed_by_pair6(vector: &Vector) -> bool {
    pair6_route(vector) == Some(Pair6Route::Pair6) || route(&vector.entry) == Some(Route::Pair6)
}

pub fn verify_pair6_inventory(corpus: &Corpus) {
    let modules = BTreeSet::from(PAIR6_MODULES);
    let corpus_modules: BTreeSet<_> = corpus
        .vectors
        .iter()
        .filter_map(|vector| module(vector.entry.strip_prefix(PREFIX)?))
        .filter(|module| module.starts_with("_normalization_"))
        .collect();
    let known: BTreeSet<_> = PAIR6_MODULES
        .into_iter()
        .chain(OTHER_NORMALIZATION_MODULES)
        .collect();
    assert_eq!(
        corpus_modules, known,
        "corpus normalization modules changed"
    );
    let mut entries = BTreeSet::new();
    for &(entry, _, _) in PAIR6_ROUTES {
        assert!(entries.insert(entry), "{entry}: duplicate pair 6 route");
        assert!(
            module(entry).is_some_and(|module| modules.contains(module)),
            "{entry}: route outside the pinned pair 6 modules"
        );
    }
    let mut ids = BTreeSet::new();
    for &(id, owner) in PAIR6_ID_ROUTES {
        assert!(ids.insert(id), "{id}: duplicate id route");
        let base = corpus
            .vectors
            .iter()
            .find(|vector| vector.id == id)
            .and_then(|vector| vector.entry.strip_prefix(PREFIX))
            .and_then(|name| {
                PAIR6_ROUTES
                    .iter()
                    .find_map(|&(entry, owner, _)| (entry == name).then_some(owner))
            });
        assert!(
            base.is_some_and(|base| base != owner),
            "{id}: an id route must change the owner of a routed pair 6 row"
        );
    }
    let mut seen = BTreeSet::new();
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut owners: BTreeMap<Pair6Route, usize> = BTreeMap::new();
    let mut overridden: BTreeMap<&str, usize> = BTreeMap::new();
    for vector in &corpus.vectors {
        let Some(name) = vector.entry.strip_prefix(PREFIX) else {
            continue;
        };
        let in_pair6 = PAIR6_ROUTES.iter().any(|&(entry, _, _)| entry == name);
        let in_lexical = route(&vector.entry).is_some();
        assert!(
            !(in_pair6 && in_lexical),
            "{}: entry is in both route tables",
            vector.id
        );
        if !module(name).is_some_and(|module| modules.contains(module)) {
            continue;
        }
        assert!(
            in_pair6,
            "{}: pair 6 module entry is in neither table",
            vector.id
        );
        assert!(
            seen.insert(vector.id.as_str()),
            "{}: duplicate pair 6 corpus id",
            vector.id
        );
        *counts.entry(name).or_insert(0) += 1;
        let owner = pair6_route(vector).expect("routed pair 6 entry");
        *owners.entry(owner).or_insert(0) += 1;
        if let Some(&(id, _)) = PAIR6_ID_ROUTES.iter().find(|&&(id, _)| id == vector.id) {
            *overridden.entry(id).or_insert(0) += 1;
        }
    }
    let expected: BTreeMap<_, _> = PAIR6_ROUTES
        .iter()
        .map(|&(entry, _, count)| (entry, count))
        .collect();
    assert_eq!(counts, expected, "pair 6 entry inventory changed");
    for &(id, _) in PAIR6_ID_ROUTES {
        assert_eq!(
            overridden.get(id),
            Some(&1),
            "id route {id} must match exactly one pair 6 row"
        );
    }
    let pinned = BTreeMap::from([
        (Pair6Route::Pair6, PAIR6_ROWS),
        (Pair6Route::Pair8, PAIR8_ROWS),
        (Pair6Route::RuleN2, RULE_N2_ROWS),
    ]);
    assert_eq!(owners, pinned, "pair 6 owner pins changed");
}

/// A row's temporary checkout; `root` is canonical so `{repo}` matches resolved paths.
pub struct Checkout {
    _temp: Option<tempfile::TempDir>,
    pub root: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Setup {
    #[serde(default)]
    git_repo: bool,
    files: BTreeMap<String, Value>,
    #[serde(default)]
    symlinks: BTreeMap<String, String>,
}

fn checkout(vector: &Vector) -> Result<Checkout, String> {
    let Some(setup) = vector.extra.get("setup") else {
        return Ok(Checkout {
            _temp: None,
            root: None,
        });
    };
    let setup: Setup = serde_json::from_value(setup.clone()).map_err(|err| err.to_string())?;
    // Pair 6 classifiers read files only; no row needs Git metadata, so none is made.
    let _ = setup.git_repo;
    let temp = tempfile::tempdir().map_err(|err| err.to_string())?;
    let root = fs::canonicalize(temp.path()).map_err(|err| err.to_string())?;
    for (name, content) in &setup.files {
        let text = match content {
            Value::String(text) => text.clone(),
            Value::Object(spec) => {
                let unit = spec.get("repeat").and_then(Value::as_str);
                let count = spec.get("count").and_then(Value::as_u64);
                match (unit, count.and_then(|count| usize::try_from(count).ok())) {
                    (Some(unit), Some(count)) => unit.repeat(count),
                    _ => return Err(format!("unsupported setup file {name}")),
                }
            }
            _ => return Err(format!("unsupported setup file {name}")),
        };
        let relative = Path::new(name);
        if relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(format!("setup file {name} must stay under the checkout"));
        }
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        fs::write(&path, text).map_err(|err| err.to_string())?;
    }
    #[cfg(not(unix))]
    if !setup.symlinks.is_empty() {
        return Err("fixture symlinks require Unix".into());
    }
    #[cfg(unix)]
    for (name, target) in &setup.symlinks {
        let name = Path::new(name);
        let target = Path::new(target);
        let strictly_relative = |path: &Path| {
            !path.as_os_str().is_empty()
                && path
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
        };
        if !strictly_relative(name) || !strictly_relative(target) {
            return Err("fixture link names and targets must remain inside the checkout".into());
        }
        let link = root.join(name);
        let parent = link.parent().ok_or("fixture link has no parent")?;
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        let destination = fs::canonicalize(parent.join(target)).map_err(|err| err.to_string())?;
        if !destination.starts_with(&root) {
            return Err("fixture link resolves outside the checkout".into());
        }
        std::os::unix::fs::symlink(target, link).map_err(|err| err.to_string())?;
    }
    let root = root
        .to_str()
        .ok_or("temporary root is not UTF-8")?
        .to_owned();
    Ok(Checkout {
        _temp: Some(temp),
        root: Some(root),
    })
}

#[cfg(unix)]
#[test]
fn fixture_symlink_rejects_outside_target() {
    let vector: Vector = serde_json::from_value(json!({
        "id": "synthetic-link-fixture",
        "entry": "synthetic.fixture",
        "expect": null,
        "setup": {"files": {}, "symlinks": {"file.link": "../unrelated"}},
    }))
    .expect("valid fixture schema");
    assert!(checkout(&vector).is_err());
}

/// Absolute directories that rows with a checkout name outside it. Each is rebased under
/// the temporary root, in input and expectation alike, so no replay probes the host disk.
const HOST_DIRECTORIES: [&str; 1] = ["/worktree"];

fn rebase_host(text: &str, root: &str) -> String {
    for directory in HOST_DIRECTORIES {
        if text == directory
            || text
                .strip_prefix(directory)
                .is_some_and(|rest| rest.starts_with('/'))
        {
            return format!("{root}{text}");
        }
    }
    text.replace("{repo}", root)
}

/// Replace `{repo}` in every string, keys included.
fn substitute(value: &Value, root: Option<&str>) -> Value {
    let Some(root) = root else {
        return value.clone();
    };
    match value {
        Value::String(text) => Value::String(rebase_host(text, root)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| substitute(item, Some(root)))
                .collect(),
        ),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, item)| (key.replace("{repo}", root), substitute(item, Some(root))))
                .collect::<Map<_, _>>(),
        ),
        other => other.clone(),
    }
}

fn token(value: &Value) -> Outcome {
    let word = value
        .get("value")
        .and_then(Value::as_str)
        .ok_or("token has no value")?;
    let quoted = value
        .get("quoted")
        .map_or(Some(false), Value::as_bool)
        .ok_or("invalid quote flag")?;
    Ok(json!({"value": word, "quoted": quoted}))
}

/// The JSON a Python constructor stands for. The dispatcher knows each argument's type.
fn construct(spec: &Construct, root: Option<&str>) -> Outcome {
    match spec.class.as_str() {
        "gobby.hooks._normalization_shell.ShellToken" => match (&spec.data, &spec.items) {
            (Some(value), None) => token(value),
            (None, Some(items)) => items
                .iter()
                .map(token)
                .collect::<Result<_, _>>()
                .map(Value::Array),
            _ => Err("token needs exactly one constructor source".into()),
        },
        "pathlib.Path" => match spec.args.as_deref() {
            Some([Value::String(path)]) => Ok(substitute(&Value::String(path.clone()), root)),
            _ => Err("pathlib.Path needs one string argument".into()),
        },
        "gobby.hooks._normalization_segments._ShellSegmentMetadata"
        | "gobby.hooks._normalization_segments._ShellSegment"
        | "gobby.hooks._python_pipeline_classifier._PythonMutationEvidence" => {
            match (&spec.data, &spec.items, &spec.args) {
                (Some(value), None, None) => Ok(substitute(value, root)),
                (None, Some(items), None) => Ok(substitute(&Value::Array(items.clone()), root)),
                _ => Err(format!("{} needs data or items", spec.class)),
            }
        }
        other => Err(format!("unsupported constructor {other}")),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Derived {
    entry: String,
    #[serde(default)]
    args: Vec<Value>,
    #[serde(default)]
    kwargs: BTreeMap<String, Value>,
    #[serde(default)]
    pick: Vec<Value>,
}

/// Resolve a derived argument through `dispatch`, which serves any routed entry.
fn resolve(value: &Value, dispatch: &dyn Fn(&str, &Call) -> Outcome) -> Outcome {
    let Some(spec) = value.get("from") else {
        return Ok(value.clone());
    };
    if value.as_object().is_none_or(|fields| fields.len() != 1) {
        return Err("malformed derived argument".into());
    }
    let spec: Derived = serde_json::from_value(spec.clone()).map_err(|err| err.to_string())?;
    let call = resolve_call(
        &Call {
            args: spec.args,
            kwargs: spec.kwargs,
        },
        dispatch,
    )?;
    let value = dispatch(&spec.entry, &call)?;
    let mut picked = &value;
    for step in &spec.pick {
        picked = if let Some(field) = step.as_str() {
            picked.get(field)
        } else if let Some(index) = step.as_u64().and_then(|index| usize::try_from(index).ok()) {
            picked.get(index)
        } else {
            None
        }
        .ok_or("derived pick did not resolve")?;
    }
    Ok(picked.clone())
}

fn resolve_call(call: &Call, dispatch: &dyn Fn(&str, &Call) -> Outcome) -> Result<Call, String> {
    Ok(Call {
        args: call
            .args
            .iter()
            .map(|value| resolve(value, dispatch))
            .collect::<Result<_, _>>()?,
        kwargs: call
            .kwargs
            .iter()
            .map(|(name, value)| Ok((name.clone(), resolve(value, dispatch)?)))
            .collect::<Result<BTreeMap<_, _>, String>>()?,
    })
}

/// Replay one row: build its checkout, substitute `{repo}`, resolve derived arguments and
/// constructors, then compare against the substituted expectation.
pub fn replay_pair6(
    vector: &Vector,
    dispatch: &dyn Fn(&str, &Call) -> Outcome,
) -> Result<bool, String> {
    if let Some(key) = vector
        .extra
        .keys()
        .find(|&key| key != "metadata" && key != "setup")
    {
        return Err(format!("unsupported fixture field {key}"));
    }
    let checkout = checkout(vector)?;
    let root = checkout.root.as_deref();
    let input = Call {
        args: vector
            .input
            .args
            .iter()
            .map(|value| substitute(value, root))
            .collect(),
        kwargs: vector
            .input
            .kwargs
            .iter()
            .map(|(name, value)| (name.clone(), substitute(value, root)))
            .collect(),
    };
    let mut call = resolve_call(&input, dispatch)?;
    for spec in &vector.construct {
        let value = call
            .args
            .get_mut(spec.index)
            .ok_or("construct index out of range")?;
        *value = construct(spec, root)?;
    }
    Ok(dispatch(&vector.entry, &call)? == substitute(&vector.expect, root))
}

/// Whether `vector` belongs to the operand, archive, patch and sed replay.
fn operand_row(vector: &Vector) -> bool {
    vector
        .entry
        .strip_prefix(PREFIX)
        .and_then(module)
        .is_some_and(|module| OPERAND_MODULES.contains(&module))
}

/// Replay the pair 6 rows of one driver: the operand, archive, patch and sed rows when
/// `operands` is set, otherwise every other row pair 6 owns, lexical entries included.
/// `dispatch` serves public, lexical and pair 6 entries.
pub fn assert_pair6_rows(
    vectors: &[Vector],
    operands: bool,
    dispatch: &dyn Fn(&str, &Call) -> Outcome,
) {
    let mut differences = Vec::new();
    let mut visited = 0;
    for vector in vectors
        .iter()
        .filter(|vector| replayed_by_pair6(vector) && operand_row(vector) == operands)
    {
        visited += 1;
        match replay_pair6(vector, dispatch) {
            Ok(true) => {}
            Ok(false) => differences.push(format!("{}: result differs from Python", vector.id)),
            Err(error) => differences.push(format!("{}: {error}", vector.id)),
        }
    }
    let expected = if operands {
        OPERAND_ROWS
    } else {
        PAIR6_ROWS + LEXICAL_ROWS - OPERAND_ROWS
    };
    assert_eq!(visited, expected, "pair 6 driver row count changed");
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

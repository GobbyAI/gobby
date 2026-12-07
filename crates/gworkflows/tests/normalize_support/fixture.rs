use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const PREFIX: &str = "gobby.hooks.";
const CORPUS: &str = include_str!("../../../../tests/contracts/rules/normalize_vectors.json");
const KNOWN_BAD: &str = include_str!("../../../../tests/contracts/rules_known_bad.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Public,
    Private,
    Pair6,
    RuleN2,
}

const ROUTES: &[(&str, Route, usize)] = &[
    ("_ansi_c._digits", Route::Private, 2),
    ("_ansi_c._zsh_modified", Route::Private, 2),
    ("_ansi_c.decode_ansi_c_escape", Route::Private, 2),
    ("_ansi_c.opens_ansi_c_quote", Route::Private, 2),
    ("_case_syntax._balanced_parens_end", Route::Private, 2),
    ("_case_syntax._word_end", Route::Private, 2),
    ("_case_syntax._word_expansion_end", Route::Private, 2),
    ("_case_syntax.case_pattern_end", Route::Private, 2),
    ("_case_syntax.pid_parameter_end", Route::Private, 2),
    ("_normalization_shell._apply_cd", Route::RuleN2, 3),
    (
        "_normalization_shell._cached_substitution_end",
        Route::Private,
        2,
    ),
    ("_normalization_shell._compound_word_end", Route::Private, 2),
    (
        "_normalization_shell._contains_unexpanded_shell_reference",
        Route::Private,
        2,
    ),
    (
        "_normalization_shell._double_bracket_end",
        Route::Private,
        2,
    ),
    (
        "_normalization_shell._find_substitution_end",
        Route::Private,
        2,
    ),
    ("_normalization_shell._get_command_text", Route::RuleN2, 2),
    (
        "_normalization_shell._input_redirection_paths",
        Route::Private,
        2,
    ),
    ("_normalization_shell._is_env_assignment", Route::Private, 2),
    ("_normalization_shell._join_cwd", Route::RuleN2, 2),
    ("_normalization_shell._literal_cd_target", Route::RuleN2, 2),
    ("_normalization_shell._looks_file_like", Route::Private, 2),
    ("_normalization_shell._looks_path_target", Route::Private, 2),
    (
        "_normalization_shell._quoted_substitution_close",
        Route::Private,
        2,
    ),
    ("_normalization_shell._quoted_tilde_word", Route::Private, 2),
    (
        "_normalization_shell._rebase_navigation_shell_paths",
        Route::RuleN2,
        3,
    ),
    ("_normalization_shell._rebase_shell_path", Route::RuleN2, 3),
    ("_normalization_shell._rebase_shell_paths", Route::RuleN2, 3),
    (
        "_normalization_shell._shell_positional_args",
        Route::Private,
        2,
    ),
    ("_normalization_shell._skip_heredocs", Route::Private, 2),
    (
        "_normalization_shell._strip_shell_wrappers",
        Route::Pair6,
        4,
    ),
    ("_normalization_shell._substitution_end", Route::Private, 3),
    (
        "_normalization_shell._substitution_output_redirects",
        Route::Private,
        2,
    ),
    ("_normalization_shell.backtick_body", Route::Private, 3),
    (
        "_normalization_shell.canonicalize_shell_tool_name",
        Route::RuleN2,
        2,
    ),
    (
        "_normalization_shell.extract_heredoc_bodies",
        Route::Public,
        2,
    ),
    (
        "_normalization_shell.has_shell_input_redirection",
        Route::Private,
        2,
    ),
    (
        "_normalization_shell.is_dynamic_program_word",
        Route::Private,
        2,
    ),
    (
        "_normalization_shell.is_fd_duplication_token",
        Route::Private,
        5,
    ),
    (
        "_normalization_shell.is_shell_input_redirection_token",
        Route::Private,
        5,
    ),
    (
        "_normalization_shell.is_shell_output_redirection_token",
        Route::Private,
        5,
    ),
    ("_normalization_shell.is_shell_tool", Route::RuleN2, 2),
    (
        "_normalization_shell.is_unquoted_shell_control_token",
        Route::Private,
        7,
    ),
    ("_normalization_shell.scan_shell_command", Route::Public, 2),
    ("_normalization_shell.shell_token_values", Route::Private, 2),
    (
        "_normalization_shell.strip_input_redirections",
        Route::Private,
        2,
    ),
    (
        "_normalization_shell.strip_output_redirections",
        Route::Private,
        2,
    ),
    (
        "_normalization_shell.tokenize_shell_command",
        Route::Public,
        2,
    ),
    (
        "_normalization_shell_stdin._literal_printf",
        Route::Private,
        2,
    ),
    (
        "_normalization_shell_stdin._safe_stdin_options",
        Route::Private,
        2,
    ),
    (
        "_normalization_shell_stdin.shell_stdin_arguments",
        Route::Pair6,
        1,
    ),
    ("_provider_shell_syntax._group_spans", Route::Private, 2),
    ("_provider_shell_syntax._prepare", Route::Private, 2),
    ("_shell_execution_words._split_env_argv", Route::Private, 2),
    ("_shell_execution_words._unwrap", Route::Private, 2),
    (
        "_shell_execution_words.option_word_count",
        Route::Private,
        2,
    ),
    (
        "_shell_syntax._compound_comparison_operators",
        Route::Private,
        2,
    ),
    (
        "_shell_syntax._scan_unquoted_shell_operator",
        Route::Private,
        3,
    ),
    ("_shell_syntax.joined_prefix_end", Route::Private, 2),
    ("_shell_syntax.skip_line_continuations", Route::Private, 3),
];

#[derive(Deserialize)]
pub struct Corpus {
    pub schema_version: u64,
    pub layer: String,
    pub vectors: Vec<Vector>,
}

#[derive(Deserialize)]
pub struct Vector {
    pub id: String,
    pub entry: String,
    #[serde(default)]
    pub input: Call,
    #[serde(default)]
    pub construct: Vec<Construct>,
    pub expect: Value,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    #[serde(default)]
    pub args: Vec<Value>,
    #[serde(default)]
    pub kwargs: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Construct {
    pub index: usize,
    pub class: String,
    pub data: Option<Value>,
    pub args: Option<Vec<Value>>,
    pub items: Option<Vec<Value>>,
}

pub fn load() -> Corpus {
    serde_json::from_str(CORPUS).expect("schema-v1 normalization corpus")
}

pub fn route(full_name: &str) -> Option<Route> {
    let name = full_name.strip_prefix(PREFIX)?;
    ROUTES
        .iter()
        .find_map(|&(entry, owner, _)| (entry == name).then_some(owner))
}

pub fn verify_inventory(corpus: &Corpus) {
    assert_eq!(corpus.schema_version, 1);
    assert_eq!(corpus.layer, "rules");

    let modules: BTreeSet<_> = ROUTES
        .iter()
        .filter_map(|&(entry, _, _)| entry.split_once('.').map(|(module, _)| module))
        .collect();
    let mut counts = BTreeMap::new();
    let mut ids = BTreeSet::new();
    for vector in &corpus.vectors {
        let Some(name) = vector.entry.strip_prefix(PREFIX) else {
            continue;
        };
        if !name
            .split_once('.')
            .is_some_and(|(module, _)| modules.contains(module))
        {
            continue;
        }
        assert!(
            route(&vector.entry).is_some(),
            "{}: unmapped lexical entry",
            vector.id
        );
        assert!(
            ids.insert(vector.id.as_str()),
            "duplicate lexical row {}",
            vector.id
        );
        *counts.entry(name).or_insert(0) += 1;
    }
    let expected: BTreeMap<_, _> = ROUTES
        .iter()
        .map(|&(entry, _, count)| (entry, count))
        .collect();
    assert_eq!(counts, expected, "lexical entry inventory changed");
    assert_eq!(ids.len(), 141);
    assert!(ids.contains("entry-scan_shell_command"));
    assert!(ids.contains("required-gobby.hooks._normalization_shell_stdin.shell_stdin_arguments"));
    assert_eq!(
        route("gobby.hooks._normalization_shell_stdin.shell_stdin_arguments"),
        Some(Route::Pair6)
    );
}

// Pair 4 has no tagged D18 fields. A newly tagged owned entry requires field-wise
// application of its `correct` value before any recorded expectation is replayed.
pub fn verify_known_bad_ownership() {
    let corpus: Value = serde_json::from_str(KNOWN_BAD).expect("known-bad corpus");
    let rows = corpus["rows"].as_array().expect("known-bad rows");
    for row in rows {
        let entry = row["entry"].as_str().expect("known-bad entry");
        assert!(
            !matches!(route(entry), Some(Route::Public | Route::Private)),
            "apply the D18 correct field before replaying {}",
            row["id"],
        );
    }
}

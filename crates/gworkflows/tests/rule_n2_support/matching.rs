use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};
use gobby_workflows::matching::command_probes;
use gobby_workflows::matching::patterns::{CompiledPattern, PatternRuntimeError, compile};
use gobby_workflows::matching::selectors::{
    RuleFacts, binds_named_definition, is_mandatory_rule, resolve_rules_for_agent,
    rule_matches_agent,
};
use serde_json::{Value, json};

use crate::rule_n2_support::Handler;

const HANDLERS: &[(&str, Handler)] = &[
    ("command_matching", |row| {
        command_probes::command_matching(row).expect("command matching row")
    }),
    ("command_environment", |row| {
        command_probes::command_environment(row).expect("command environment row")
    }),
    ("rule_matches_agent", rule_matches_agent_row),
    ("resolve_rules_for_agent", resolve_rules_row),
    ("is_mandatory_rule", is_mandatory_row),
    ("binds_named_definition", binds_named_row),
    ("fixed_regex", |probe| {
        gobby_workflows::normalize::regex_probes::fixed_regex(probe).expect("fixed regex probe")
    }),
];
type Search = fn(&CompiledPattern, &str) -> Result<bool, PatternRuntimeError>;
type MatchWithSearch = fn(&Value, Search) -> Value;
const MATCH_WITH_SEARCH: Option<MatchWithSearch> = Some(|request, search| {
    command_probes::match_with_search(request, search).expect("match request")
});
type ExactWordForm = fn(&CompiledPattern, &str) -> bool;
const EXACT_WORD_FORM: Option<ExactWordForm> = Some(CompiledPattern::uses_exact_word_form);

/// The validated, normalized agent body, as `AgentDefinitionBody.model_validate` reads it.
fn agent_body(raw: &Value) -> Value {
    AgentDefinitionBody::validate(raw.clone(), InputMode::IgnoreExtras)
        .expect("valid agent definition")
        .normalized()
        .clone()
}

/// A rule row's selector facts: name, source, tags and definition JSON.
fn rule_tags(row: &Value) -> Vec<String> {
    row["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|tag| tag.as_str().expect("rule tag").to_owned())
        .collect()
}

fn rule_facts<'a>(row: &'a Value, tags: &'a [String], definition: &'a Value) -> RuleFacts<'a> {
    RuleFacts {
        name: row["name"].as_str().expect("rule name"),
        source: row["source"].as_str().unwrap_or("installed"),
        tags,
        definition,
    }
}

fn rule_matches_agent_row(row: &Value) -> Value {
    let agent = agent_body(&row["construct"][0]["data"]);
    let rule = &row["construct"][1]["data"];
    let tags = rule_tags(rule);
    Value::Bool(rule_matches_agent(
        &agent,
        &rule_facts(rule, &tags, &rule["definition_json"]),
    ))
}

/// `{"agent": body, "rules": [row]}`: `resolve_rules_for_agent`'s names, sorted. The body is
/// read as stored, so it carries every selector field (`workflows.rules`, `rule_selectors`).
fn resolve_rules_row(request: &Value) -> Value {
    let rows = request["rules"].as_array().expect("rule rows");
    let tags: Vec<Vec<String>> = rows.iter().map(rule_tags).collect();
    let rules: Vec<RuleFacts<'_>> = rows
        .iter()
        .zip(&tags)
        .map(|(row, tags)| rule_facts(row, tags, &row["definition_json"]))
        .collect();
    json!(resolve_rules_for_agent(&request["agent"], &rules))
}

/// `{"rule": row}`: `is_mandatory_rule`.
fn is_mandatory_row(request: &Value) -> Value {
    let rule = &request["rule"];
    let tags = rule_tags(rule);
    Value::Bool(is_mandatory_rule(&rule_facts(
        rule,
        &tags,
        &rule["definition_json"],
    )))
}

/// `{"agent_type": name or null}`: `binds_named_definition`.
fn binds_named_row(request: &Value) -> Value {
    Value::Bool(binds_named_definition(request["agent_type"].as_str()))
}

const MATCH_ENTRY: &str = "gobby.workflows.engine.command_matching.command_patterns_match";
const SELECTOR_ENTRY: &str = "gobby.workflows.selectors.rule_matches_agent";

fn require_handler(entry: &str) -> Handler {
    HANDLERS
        .iter()
        .find_map(|(name, handler)| (*name == entry).then_some(*handler))
        .unwrap_or_else(|| panic!("missing RULE-N2 matching handler: {entry}"))
}

fn frozen_rows() -> Vec<Value> {
    let mut fixture: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/rules/normalize_vectors.json"
    ))
    .expect("normalization oracle");
    std::mem::take(fixture["vectors"].as_array_mut().expect("vector array"))
}

fn matching_fixture() -> Value {
    serde_json::from_str(include_str!("../fixtures/rule_n2/matching.json"))
        .expect("CPython matching fixture")
}

fn observe_row(run: Handler, row: &Value) -> Value {
    run(&json!({
        "entry": row["entry"],
        "input": row["input"],
        "construct": row["construct"],
        "scan_budget": row["scan_budget"],
    }))
}

#[test]
fn command_vectors_equal() {
    let run = require_handler("command_matching");
    let rows = frozen_rows();
    let named = [
        "entry-executable_command_subjects",
        "contrast-command_matching.executable_command_subjects",
        "contrast-command_matching._selector_subjects",
        "contrast-command_matching.mask_quoted_spans",
        "contrast-command_matching._mask_quoted_command_boundaries",
        "contrast-command_matching._resolve_substitutions",
        "contrast-command_matching_heredoc.classify_heredoc_execution",
        "contrast-command_matching_heredoc.heredoc_free_text",
        "realistic-workflows.engine.command_matching_uv._uv_run_argvs",
    ];
    let comparisons: Vec<_> = rows
        .iter()
        .filter(|row| row["entry"] == MATCH_ENTRY || named.iter().any(|id| row["id"] == *id))
        .collect();
    assert_eq!(
        comparisons.len(),
        276 + named.len(),
        "frozen match and subject rows"
    );
    for row in comparisons {
        assert_eq!(observe_row(run, row), row["expect"], "{}", row["id"]);
    }

    let fixture = matching_fixture();
    let controls = fixture["command"].as_array().expect("command controls");
    assert_eq!(controls.len(), 50);
    for row in controls {
        assert_eq!(
            observe_row(run, row),
            *native_or_python(row),
            "{}",
            row["id"]
        );
    }
}

/// A declared divergence's native value, else the CPython recording.
fn native_or_python(row: &Value) -> &Value {
    row.get("native")
        .map_or(&row["expect"], |native| &native["expect"])
}

/// D48 form: the lane's copy of the waiver entries its rows cite. The entries move to
/// docs/contracts/parity-waivers.json in the activation commit of their surface.
pub(crate) fn waiver_ids() -> Vec<String> {
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/rule_n2/waivers.json")).expect("waivers");
    fixture["waivers"]
        .as_array()
        .expect("waiver entries")
        .iter()
        .map(|entry| entry["id"].as_str().expect("waiver id").to_owned())
        .collect()
}

#[test]
fn native_divergences_cite_a_waiver() {
    let waivers = waiver_ids();
    let fixture = matching_fixture();
    let divergent: Vec<_> = fixture["command"]
        .as_array()
        .expect("command controls")
        .iter()
        .filter_map(|row| row.get("native").map(|native| (row, native)))
        .collect();
    assert_eq!(divergent.len(), 27, "declared native divergences");
    for (row, native) in divergent {
        assert_ne!(native["expect"], row["expect"], "{}", row["id"]);
        let waiver = native["waiver"].as_str().expect("waiver id");
        assert!(
            waivers.iter().any(|id| id == waiver),
            "{}: {waiver}",
            row["id"]
        );
    }
}

/// Every launch-data-flow row at once, so one unread row does not hide the others.
#[test]
fn data_flow_rows_read_natively() {
    let run = require_handler("command_matching");
    let fixture = matching_fixture();
    let rows: Vec<_> = fixture["command"]
        .as_array()
        .expect("command controls")
        .iter()
        .filter(|row| {
            row["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("launch-data-flow-"))
        })
        .collect();
    assert_eq!(rows.len(), 4, "data-flow rows");
    let unread: Vec<_> = rows
        .iter()
        .filter(|row| observe_row(run, row) != Value::Bool(true))
        .map(|row| &row["id"])
        .collect();
    assert!(unread.is_empty(), "unread data-flow rows: {unread:?}");
}

/// The commands whose native reading is not `expected`.
fn data_flow_mismatches<'a>(commands: &[&'a str], expected: bool) -> Vec<&'a str> {
    let run = require_handler("command_matching");
    commands
        .iter()
        .copied()
        .filter(|command| {
            let row = json!({
                "entry": MATCH_ENTRY,
                "input": {"args": [command], "kwargs": {"pattern": "^gem push x$"}},
            });
            observe_row(run, &row) != Value::Bool(expected)
        })
        .collect()
}

/// A sibling spelling of each launch-data-flow row.
#[test]
fn data_flow_siblings_read_natively() {
    let unread = data_flow_mismatches(
        &[
            r#"echo 'gem push x' | sh -c "$(cat -)""#,
            r#"echo 'gem push x' | while IFS= read -r line; do eval "$line"; done"#,
            r#"coproc FEED { sh; }; echo 'gem push x' >&"${FEED[1]}""#,
            "echo 'gem push x' | xargs -I{} sh -c '{}'",
        ],
        true,
    );
    assert!(unread.is_empty(), "unread siblings: {unread:#?}");
}

/// The same flows fed by a redirect, through a second name, or from inside another list.
#[test]
fn data_flow_sources_read_natively() {
    let unread = data_flow_mismatches(
        &[
            r#"while read l; do eval "$l"; done <<< 'gem push x'"#,
            r#"while read l; do eval "$l"; done < <(echo 'gem push x')"#,
            "while read l; do eval \"$l\"; done <<'EOF'\ngem push x\nEOF",
            r#"read l <<< 'gem push x'; eval "$l""#,
            r#"printf 'true\ngem push x\n' | while read a b; do $a $b; done"#,
            r#"echo 'gem push x' | { x=$(cat); sh -c "$x"; }"#,
            r#"echo 'gem push x' | while read l; do echo "$l" | sh; done"#,
            r#"echo 'gem push x' | tee >(eval "$(cat)")"#,
            r#"for n in 1; do echo 'gem push x' | while read l; do eval "$l"; done; done"#,
            "coproc sh; echo 'gem push x' 1>&${COPROC[1]}",
            r#"echo "'gem push x'" | xargs sh -c"#,
            "printf 'true\\ngem push x\\n' | xargs -d '\\n' -n1 sh -c",
            r#"echo 'gem push x' | while read l; do echo "$l" | xargs -0 sh -c; done"#,
            r#"echo 'gem push x' | while read l; do xargs sh -c "$l"; done"#,
            "echo 'gem push x; : __gobby_text' | xargs -0 sh -c",
        ],
        true,
    );
    assert!(unread.is_empty(), "unread sources: {unread:#?}");
}

/// A flow past its bound matches any pattern, as a wrapper past the depth bound does.
#[test]
fn data_flow_past_its_bound_matches() {
    let lines = |count: usize| -> String { (0..count).map(|n| format!("true {n}\n")).collect() };
    let command = |count| {
        format!(
            "while read l; do eval \"$l\"; done <<'EOF'\n{}EOF",
            lines(count)
        )
    };
    let (within, past) = (command(8), command(4097));
    assert!(data_flow_mismatches(&[&within], false).is_empty(), "within");
    assert!(data_flow_mismatches(&[&past], true).is_empty(), "past");

    // Few scripts, each long: only the work bound can refuse these operands.
    let operands = |count| {
        format!(
            "xargs -I{{}} sh -c 'true {{}} {}' <<'EOF'\n{}EOF",
            "x".repeat(16 * 1024),
            lines(count)
        )
    };
    let (within, past) = (operands(8), operands(300));
    assert!(
        data_flow_mismatches(&[&within], false).is_empty(),
        "operands within"
    );
    assert!(
        data_flow_mismatches(&[&past], true).is_empty(),
        "operands past"
    );

    // A format reused for each argument prints far more than the command holds.
    let reused = |count| {
        format!(
            "printf '%s{}' {}| cat",
            "x".repeat(1024),
            "true ".repeat(count)
        )
    };
    let (within, past) = (reused(8), reused(5000));
    assert!(
        data_flow_mismatches(&[&within], false).is_empty(),
        "format within"
    );
    assert!(
        data_flow_mismatches(&[&past], true).is_empty(),
        "format past"
    );
}

/// Fed text that enters a command list the scanner cannot read matches any pattern. The same
/// list with no fed text keeps its answer.
#[test]
fn data_flow_into_an_unreadable_list_matches() {
    let unreadable = r#"sh -c 'echo "'"#;
    // The Python reading already refuses the piped form; only the flow reading sees this one.
    let fed = format!("{unreadable} <<< true");
    assert!(
        data_flow_mismatches(&[unreadable], false).is_empty(),
        "unfed"
    );
    assert!(data_flow_mismatches(&[&fed], true).is_empty(), "fed");
}

/// The shape of each launch-data-flow row where no shell runs the text.
#[test]
fn data_flow_near_misses_stay_unmatched() {
    let matched = data_flow_mismatches(
        &[
            r#"echo 'gem push x' | eval "$(true)""#,
            r#"echo 'gem push x' | echo "$(cat)""#,
            r#"echo 'gem push x' | while read l; do echo "$l"; done"#,
            r#"echo 'gem push x' | while read l; do sh -c "$other"; done"#,
            "coproc cat; echo 'gem push x' >&${COPROC[1]}",
            "coproc sh; echo 'gem push x' >&2",
            "echo 'gem push x' | xargs -0 echo",
            "echo 'gem push x' | xargs -0 sh -c true",
        ],
        false,
    );
    assert!(matched.is_empty(), "matched near misses: {matched:#?}");
}

#[test]
fn command_environment_vectors_equal() {
    let run = require_handler("command_environment");
    let rows = frozen_rows();
    let relevant: Vec<_> = rows
        .iter()
        .filter(|row| {
            row["entry"].as_str().is_some_and(|entry| {
                entry.starts_with("gobby.workflows.engine.command_environment.")
                    || entry.starts_with("gobby.workflows.engine.command_matching_variables.")
            })
        })
        .collect();
    assert_eq!(relevant.len(), 14);
    for row in relevant {
        assert_eq!(observe_row(run, row), row["expect"], "{}", row["id"]);
    }
    let fixture = matching_fixture();
    let controls = fixture["environment"]
        .as_array()
        .expect("environment controls");
    assert_eq!(controls.len(), 8);
    for row in controls {
        assert_eq!(observe_row(run, row), row["expect"], "{}", row["id"]);
    }
}

#[test]
fn rule_matches_agent_vectors_equal() {
    let run = require_handler("rule_matches_agent");
    let rows = frozen_rows();
    let relevant: Vec<_> = rows
        .iter()
        .filter(|row| row["entry"] == SELECTOR_ENTRY)
        .collect();
    for required in [
        "entry-rule_matches_agent",
        "domain-selectors.rule_matches_agent-scoped",
    ] {
        assert!(
            relevant.iter().any(|row| row["id"] == required),
            "{required}"
        );
    }
    for row in relevant {
        assert_eq!(observe_row(run, row), row["expect"], "{}", row["id"]);
    }
}

fn selector_fixture() -> Value {
    serde_json::from_str(include_str!("../fixtures/rule_n2/selectors.json"))
        .expect("CPython selector fixture")
}

#[test]
fn selector_preserves_mandatory_and_empty() {
    let fixture = selector_fixture();
    let rows = fixture["rows"].as_array().expect("selector rows");
    assert_eq!(rows.len(), 20, "recorded selector rows");
    for row in rows {
        let handler = row["handler"].as_str().expect("row handler");
        assert_eq!(
            require_handler(handler)(&row["request"]),
            row["expect"],
            "{}",
            row["id"]
        );
    }
}

#[test]
fn command_past_wrapper_depth_matches_block_without_exemption() {
    let run = require_handler("command_matching");
    let fixture = matching_fixture();
    let rows = fixture["depth"].as_array().expect("wrapper depth controls");
    assert_eq!(
        rows.len(),
        8,
        "depth 8 and 9 each have subject, match and exemption probes"
    );
    for row in rows {
        assert_eq!(observe_row(run, row), row["expect"], "{}", row["id"]);
    }
}

#[test]
fn fixed_regex_python_parity() {
    let run = require_handler("fixed_regex");
    let fixture = matching_fixture();
    assert_eq!(fixture["python"], "3.14.3");
    let patterns = fixture["fixed_regex"]
        .as_array()
        .expect("fixed regex probes");
    assert_eq!(patterns.len(), 53, "fixed regex and flag inventory");
    // Every probe of every pattern runs; a probe the handler rejects (it panics) is a
    // mismatch of its pattern, never a skip.
    let mut mismatches = Vec::new();
    for pattern in patterns {
        let id = pattern["id"].as_str().expect("fixed regex ID");
        let probes = pattern["probes"].as_array().expect("fixed regex contrasts");
        assert!(probes.iter().any(|probe| probe["matched"] == true), "{id}");
        assert!(probes.iter().any(|probe| probe["matched"] == false), "{id}");
        let agrees = probes.iter().all(|probe| {
            std::panic::catch_unwind(|| run(&json!({"id": id, "subject": probe["subject"]})))
                .is_ok_and(|observed| observed == probe["matched"])
        });
        if !agrees {
            mismatches.push(id);
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

fn exhaust_fallback(pattern: &CompiledPattern, subject: &str) -> Result<bool, PatternRuntimeError> {
    pattern.search_with_injected_fallback_error(
        subject,
        fancy_regex::Error::RuntimeError(fancy_regex::RuntimeError::BacktrackLimitExceeded),
    )
}

#[test]
fn fallback_exhaustion_preserves_block_and_denies_exemption() {
    let run = MATCH_WITH_SEARCH.expect("missing RULE-N2 command matcher search seam");
    let fallback = r"^(?=printf)printf";
    let fallback_miss = r"^(?=echo)echo";
    let command = "printf sample";
    let ordinary = [
        ("positive", json!([fallback]), Value::Null, true, false),
        ("negated", json!([fallback]), Value::Null, false, false),
        (
            "any",
            json!([fallback_miss, "^printf"]),
            Value::Null,
            true,
            false,
        ),
        (
            "exemption",
            json!(["^printf"]),
            json!(fallback),
            false,
            true,
        ),
    ];
    for (operation, patterns, not_pattern, matches, exempted) in ordinary {
        let request = json!({
            "command": command, "operation": operation,
            "patterns": patterns, "not_pattern": not_pattern,
        });
        assert_eq!(
            run(&request, CompiledPattern::search),
            json!({
                "result": {"matched": matches}, "blocks": matches,
                "allows": matches, "exempted": exempted,
            }),
            "{operation} ordinary control"
        );
        assert_eq!(
            run(&request, exhaust_fallback),
            json!({
                "result": {"error": "backtrack_limit"}, "blocks": true,
                "allows": false, "exempted": false,
            }),
            "{operation} exhausted fallback"
        );
    }
}

/// A user pattern's `$` reads as Python's: before a final newline, in the block and the
/// exemption direction, on both engines.
#[test]
fn user_pattern_end_anchor_matches_python() {
    let run = require_handler("command_matching");
    let fixture = matching_fixture();
    let rows = fixture["end_anchor"].as_array().expect("end-anchor rows");
    assert_eq!(rows.len(), 17, "recorded end-anchor rows");
    // A row whose pattern the handler rejects (it panics) is a mismatch, never a skip.
    let mismatches: Vec<&str> = rows
        .iter()
        .filter(|row| {
            !std::panic::catch_unwind(|| observe_row(run, row))
                .is_ok_and(|observed| observed == row["expect"])
        })
        .map(|row| row["id"].as_str().expect("row id"))
        .collect();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// Capture spans in UTF-8 bytes: unchanged without a final newline, ending before one.
#[test]
fn end_anchor_capture_spans_match_python() {
    let fixture = matching_fixture();
    let rows = fixture["end_anchor_spans"]
        .as_array()
        .expect("end-anchor span rows");
    assert_eq!(rows.len(), 9, "recorded end-anchor span rows");
    let mut mismatches = Vec::new();
    for row in rows {
        let id = row["id"].as_str().expect("row id");
        let Ok(pattern) = compile(row["pattern"].as_str().expect("pattern")) else {
            mismatches.push(id);
            continue;
        };
        let spans = pattern
            .captures_at(row["subject"].as_str().expect("subject"), 0)
            .expect("search completes")
            .map(|captures| {
                (0..=pattern.group_count())
                    .map(|group| {
                        captures
                            .span(group)
                            .map(|span| json!([span.start, span.end]))
                    })
                    .collect::<Vec<_>>()
            });
        if json!(spans) != row["spans"] {
            mismatches.push(id);
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// A refused pattern fails closed through the matcher, as a runtime error does: it blocks as
/// the pattern and never exempts as the exemption pattern.
#[test]
fn refused_backreference_blocks_and_never_exempts() {
    let run = MATCH_WITH_SEARCH.expect("missing RULE-N2 command matcher search seam");
    let refused = r"(?i)^printf (k)\1$";
    for (operation, patterns, not_pattern) in [
        ("positive", json!([refused]), Value::Null),
        ("exemption", json!(["^printf"]), json!(refused)),
    ] {
        let request = json!({
            "command": "printf kK", "operation": operation,
            "patterns": patterns, "not_pattern": not_pattern,
        });
        assert_eq!(
            run(&request, CompiledPattern::search),
            json!({
                "result": {"error": "case_insensitive_backreference"}, "blocks": true,
                "allows": false, "exempted": false,
            }),
            "{operation}"
        );
    }
}

/// A pattern with a word dual form (\b or \B, or \w or \W in a bracket class inside an
/// IGNORECASE scope) takes the exact form only on a subject holding a code point that re and
/// the native engine read differently. An all-ASCII subject and a pattern with no dual form
/// stay on the native form.
#[test]
fn exact_word_form_only_for_divergent_subjects() {
    let uses_exact = EXACT_WORD_FORM.expect("missing RULE-N2 exact word form seam");
    for (pattern, subject, exact) in [
        (r"^printf a\b", "printf a\u{b2}", true),
        (r"^printf a\B", "printf a\u{301}", true),
        (r"^printf a\b", "printf a\u{203f}", true),
        (r"^printf a\B", "printf a\u{200d}", true),
        (r"^printf a\b", "printf a b\u{b2}", true),
        (r"(?i)^printf [\w]$", "printf \u{345}", true),
        (r"(?i)^printf [\W]$", "printf \u{345}", true),
        (r"^printf a\b", "printf ab", false),
        (r"^printf a\B", "printf a b", false),
        (r"(?i)^printf [\w]$", "printf k", false),
        (r"^printf a\b", "printf a\u{e9}", false),
        (r"^printf \d$", "printf \u{b2}", false),
        (r"^printf a", "printf a\u{301}", false),
        (r"^printf X\w$", "printf X\u{b2}", false),
        (r"^printf [\w]$", "printf \u{345}", false),
    ] {
        let compiled = compile(pattern).expect("pattern compiles");
        assert_eq!(
            uses_exact(&compiled, subject),
            exact,
            "{pattern} on {subject:?}"
        );
    }
}

/// CPython's recorded `\w` set as inclusive code point ranges. The recorder refuses a
/// recording where `(?i)[\w]` or `(?i)[^\W]` differs from `\w`, or `(?i)[\W]` or
/// `(?i)[^\w]` from its complement, so the one set covers the folded classes too.
fn recorded_word_ranges() -> Vec<(u32, u32)> {
    let fixture = matching_fixture();
    let word_set = &fixture["word_set"][0];
    assert_eq!(word_set["unidata_version"], "16.0.0");
    assert_eq!(word_set["folded_classes_equal_word"], true);
    let bound = |value: &Value| {
        u32::try_from(value.as_u64().expect("code point")).expect("code point fits")
    };
    let ranges: Vec<(u32, u32)> = word_set["ranges"]
        .as_array()
        .expect("word ranges")
        .iter()
        .map(|range| (bound(&range[0]), bound(&range[1])))
        .collect();
    assert_eq!(ranges.len(), 771, "recorded word ranges");
    ranges
}

fn in_ranges(ranges: &[(u32, u32)], code: u32) -> bool {
    let index = ranges.partition_point(|&(_, end)| end < code);
    ranges.get(index).is_some_and(|&(start, _)| start <= code)
}

fn first_mismatches(mismatches: &[String]) -> String {
    format!(
        "{} mismatches, first: {}",
        mismatches.len(),
        mismatches
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join(" ")
    )
}

/// The exact word form is chosen on exactly the code points where CPython's recorded `\w`
/// and the native engine's `\w` differ, for a boundary and for an IGNORECASE word class.
#[test]
fn exact_word_form_covers_the_recorded_divergence() {
    let uses_exact = EXACT_WORD_FORM.expect("missing RULE-N2 exact word form seam");
    let ranges = recorded_word_ranges();
    let python_word = |code: u32| in_ranges(&ranges, code);
    let native_word = regex::Regex::new(r"\A\w\z").expect("native word class");
    let boundary = compile(r"^a\b").expect("boundary pattern compiles");
    let folded_class = compile(r"(?i)^[\w]$").expect("folded class pattern compiles");
    let mut divergent = 0_usize;
    let mut mismatches = Vec::new();
    for point in (0..=0x10_FFFF).filter_map(char::from_u32) {
        let code = u32::from(point);
        let single = point.to_string();
        let differs = python_word(code) != native_word.is_match(&single);
        divergent += usize::from(differs);
        if uses_exact(&boundary, &format!("a{point}")) != differs
            || uses_exact(&folded_class, &single) != differs
        {
            mismatches.push(format!("U+{code:04X}"));
        }
    }
    assert_eq!(
        divergent, 3557,
        "code points where the two word classes differ"
    );
    assert!(mismatches.is_empty(), "{}", first_mismatches(&mismatches));
}

/// Each folded word class, positive or negated, reads every code point as CPython's
/// recorded set does, so no fold partner of a divergent code point joins a class natively.
#[test]
fn folded_word_classes_match_the_recorded_set() {
    let ranges = recorded_word_ranges();
    let mut mismatches = Vec::new();
    for (pattern, reads_word) in [
        (r"(?i)^[\w]$", true),
        (r"(?i)^[^\W]$", true),
        (r"(?i)^[\W]$", false),
        (r"(?i)^[^\w]$", false),
    ] {
        let compiled = compile(pattern).expect("folded class pattern compiles");
        for point in (0..=0x10_FFFF).filter_map(char::from_u32) {
            let code = u32::from(point);
            let expected = in_ranges(&ranges, code) == reads_word;
            let observed = compiled
                .search(&point.to_string())
                .expect("search completes");
            if observed != expected {
                mismatches.push(format!("{pattern}:U+{code:04X}"));
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", first_mismatches(&mismatches));
}

/// The exact word form fails closed past the backtrack limit, as the fallback engine does:
/// the block holds and the exemption is denied.
#[test]
fn exact_word_form_exhaustion_preserves_block_and_denies_exemption() {
    let run = MATCH_WITH_SEARCH.expect("missing RULE-N2 command matcher search seam");
    let exact = r"^printf a\b";
    let command = "printf a\u{b2}";
    for (operation, patterns, not_pattern, matches) in [
        ("positive", json!([exact]), Value::Null, false),
        ("exemption", json!(["^printf"]), json!(exact), true),
    ] {
        let request = json!({
            "command": command, "operation": operation,
            "patterns": patterns, "not_pattern": not_pattern,
        });
        assert_eq!(
            run(&request, CompiledPattern::search),
            json!({
                "result": {"matched": matches}, "blocks": matches,
                "allows": matches, "exempted": false,
            }),
            "{operation} ordinary control"
        );
        assert_eq!(
            run(&request, exhaust_fallback),
            json!({
                "result": {"error": "backtrack_limit"}, "blocks": true,
                "allows": false, "exempted": false,
            }),
            "{operation} exhausted exact form"
        );
    }
}

/// A user pattern reads Unicode classes, case folding and verbose mode as stdlib re does,
/// one or more rows per audited regex category, in the block and the exemption direction.
#[test]
fn user_pattern_regex_categories_match_python() {
    let run = require_handler("command_matching");
    let fixture = matching_fixture();
    let rows = fixture["regex_categories"]
        .as_array()
        .expect("regex category rows");
    assert_eq!(rows.len(), 157, "recorded regex category rows");
    let refused = rows
        .iter()
        .filter(|row| row.get("native").is_some())
        .count();
    assert_eq!(refused, 10, "case-insensitive backreference refusals");
    let waivers = waiver_ids();
    // A row whose pattern the handler rejects (it panics) is a mismatch, never a skip.
    let mismatches: Vec<&str> = rows
        .iter()
        .filter(|row| match row.get("native") {
            Some(native) => !refuses_case_insensitive_backreference(row, native, &waivers),
            None => !std::panic::catch_unwind(|| observe_row(run, row))
                .is_ok_and(|observed| observed == row["expect"]),
        })
        .map(|row| row["id"].as_str().expect("row id"))
        .collect();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// A native refusal row cites its waiver. Compiling the row's backreference pattern (its
/// exemption pattern when it has one) fails with an error that names the reason, and the
/// command_patterns_match entry returns that refusal, never a match or non-match value. The
/// row's native expect is the declared refusal code, checked here as declared.
fn refuses_case_insensitive_backreference(row: &Value, native: &Value, waivers: &[String]) -> bool {
    const REASON: &str = "case-insensitive backreference";
    let kwargs = &row["input"]["kwargs"];
    let pattern = kwargs
        .get("not_pattern")
        .unwrap_or(&kwargs["pattern"])
        .as_str()
        .expect("backreference pattern");
    let entry = command_probes::command_matching(&json!({
        "entry": row["entry"],
        "input": row["input"],
        "construct": row["construct"],
        "scan_budget": row["scan_budget"],
    }));
    native["expect"] == json!({"error": "case_insensitive_backreference"})
        && native["waiver"] == "rule-engine.command-match.case-insensitive-backreference"
        && waivers.iter().any(|id| *id == native["waiver"])
        && compile(pattern).is_err_and(|error| error.to_string().contains(REASON))
        && entry.is_err_and(|error| error.contains(REASON))
}

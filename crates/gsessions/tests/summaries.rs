use gobby_sessions::analyzer::{HandoffContext, extract_handoff_context};
use gobby_sessions::analyzer_turns::analyzer_turns;
use gobby_sessions::summary_context::{source_context_hash, transcript_sections};
use gobby_sessions::summary_format::{
    SummaryPromptError, format_structured_context, format_turns_for_llm, format_unresolved_errors,
    render_summary_prompt,
};
use gobby_sessions::transcripts::parser::CliFormat;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

const INPUTS: &str = include_str!("fixtures/summaries/inputs.json");
// Captured from the Python 3.14.3 analyzer, formatter, renderer and source hash, except
// `sections_by_rule`. Python's `format_turns_for_llm` loses the role and text of most records in
// both transcript sections, so those values are written by hand from this rule:
// - Recent turns: take the records after the last clear, strip injected context, and leave out
//   Codex instruction dumps. Claude records are used as they are; other formats go through
//   `analyzer_turns`. Keep the last 80 turns, then 24,000 characters.
// - Last messages: the last two pairs of user and assistant text, with injected context stripped.
// - Each turn prints as `[Turn N - role]: text`, with Python's text for thinking, tool calls and
//   tool results. An empty result is left out. A turn without text is skipped but still counted.
const EXPECTED: &str = include_str!("fixtures/summaries/expected.json");

fn fixtures() -> serde_json::Result<(Value, Value)> {
    Ok((
        serde_json::from_str(INPUTS)?,
        serde_json::from_str(EXPECTED)?,
    ))
}

fn fixture_array(value: &Value) -> &[Value] {
    value.as_array().expect("fixture array")
}

fn pairs<'a>(
    inputs: &'a Value,
    expected: &'a Value,
    key: &str,
) -> impl Iterator<Item = (&'a Value, &'a Value)> {
    let inputs = fixture_array(&inputs[key]);
    let expected = fixture_array(&expected[key]);
    assert_eq!(inputs.len(), expected.len(), "{key} fixture count");
    inputs.iter().zip(expected)
}

fn fixture_text(value: &Value) -> &str {
    value.as_str().expect("fixture string")
}

fn cli_format(source: &str) -> CliFormat {
    match source {
        "claude" => CliFormat::Claude,
        "codex" => CliFormat::Codex,
        "droid" => CliFormat::Droid,
        "grok" => CliFormat::Grok,
        "agy" => CliFormat::Agy,
        _ => panic!("unknown fixture source {source}"),
    }
}

#[test]
fn summary_analyzer_matches_python() -> serde_json::Result<()> {
    let (inputs, expected) = fixtures()?;
    for (case, oracle) in pairs(&inputs, &expected, "analyzer") {
        let source = cli_format(fixture_text(&case["source"]));
        let label = fixture_text(&case["label"]);
        let records = fixture_array(&case["records"]);
        let adapted;
        let turns = if source == CliFormat::Claude {
            records
        } else {
            adapted = analyzer_turns(source, records);
            assert_eq!(
                adapted.as_slice(),
                fixture_array(&oracle["turns"]),
                "{label}"
            );
            &adapted
        };
        let context = extract_handoff_context(turns, case["initial_goal"].as_str());
        assert_eq!(serde_json::to_value(context)?, oracle["context"], "{label}");
    }
    Ok(())
}

#[test]
fn summary_sections_keep_role_and_text() -> serde_json::Result<()> {
    let (inputs, expected) = fixtures()?;
    for (case, oracle) in pairs(&inputs, &expected, "sections_by_rule") {
        let source = cli_format(fixture_text(&case["source"]));
        let label = fixture_text(&case["label"]);
        let sections = transcript_sections(source, fixture_array(&case["records"]));
        assert_eq!(
            sections.transcript_summary,
            fixture_text(&oracle["transcript_summary"]),
            "{label}"
        );
        assert_eq!(
            sections.last_messages,
            fixture_text(&oracle["last_messages"]),
            "{label}"
        );
    }
    Ok(())
}

fn context_field<T: Default + DeserializeOwned>(case: &Value, name: &str) -> serde_json::Result<T> {
    case.get(name).map_or_else(
        || Ok(T::default()),
        |value| serde_json::from_value(value.clone()),
    )
}

#[test]
fn summary_formatting_matches_python() -> serde_json::Result<()> {
    let (inputs, expected) = fixtures()?;
    for (turns, oracle) in pairs(&inputs, &expected, "turn_formats") {
        assert_eq!(
            format_turns_for_llm(fixture_array(turns)),
            fixture_text(oracle)
        );
    }
    for (case, oracle) in pairs(&inputs, &expected, "structured") {
        let context = HandoffContext {
            active_gobby_task: context_field(case, "active_gobby_task")?,
            task_progress: context_field(case, "task_progress")?,
            files_modified: context_field(case, "files_modified")?,
            git_commits: context_field(case, "git_commits")?,
            git_status: context_field(case, "git_status")?,
            initial_goal: context_field(case, "initial_goal")?,
            recent_activity: context_field(case, "recent_activity")?,
            key_decisions: context_field(case, "key_decisions")?,
            unresolved_errors: context_field(case, "unresolved_errors")?,
            active_worktree: context_field(case, "active_worktree")?,
        };
        assert_eq!(format_structured_context(&context), fixture_text(oracle));
    }
    for (records, oracle) in pairs(&inputs, &expected, "errors") {
        assert_eq!(
            format_unresolved_errors(fixture_array(records)),
            fixture_text(oracle)
        );
    }
    Ok(())
}

#[test]
fn summary_prompt_subset_is_exact() -> serde_json::Result<()> {
    let (inputs, expected) = fixtures()?;
    let path = "synthetic/summary.md";
    let empty = Map::new();
    for (case, oracle) in pairs(&inputs, &expected, "prompts") {
        let template = fixture_text(&case["template"]);
        let context = case["context"].as_object().unwrap_or(&empty);
        let expected_result = match fixture_text(&oracle["kind"]) {
            "ok" => Ok(fixture_text(&oracle["value"]).to_owned()),
            "empty" => Err(SummaryPromptError::Empty),
            "missing_placeholder" => Err(SummaryPromptError::MissingPlaceholder(
                fixture_text(&oracle["value"]).to_owned(),
            )),
            "format" => Err(SummaryPromptError::Format(
                fixture_text(&oracle["value"]).to_owned(),
            )),
            // `unsupported_python_renders` marks successful Python cases refused under
            // the approved prompt subset in .gobby/plans/sessions-family.md section 4.1.
            "unsupported" | "unsupported_python_renders" => {
                Err(SummaryPromptError::UnsupportedTemplate {
                    path: path.to_owned(),
                })
            }
            kind => panic!("unknown prompt expectation {kind}"),
        };
        assert_eq!(
            render_summary_prompt(path, template, context),
            expected_result,
            "{template:?}"
        );
    }
    Ok(())
}

#[test]
fn summary_source_hash_matches_python() -> serde_json::Result<()> {
    let (inputs, expected) = fixtures()?;
    for (case, oracle) in pairs(&inputs, &expected, "hashes") {
        assert_eq!(
            source_context_hash(
                case["last_assistant_content"].as_str(),
                fixture_text(&case["prompt_template"]),
                &case["summary_context"],
            ),
            fixture_text(oracle),
        );
    }
    Ok(())
}

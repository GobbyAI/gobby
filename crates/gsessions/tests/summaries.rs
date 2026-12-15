use std::convert::Infallible;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, ensure};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, Response, request::Parts};
use gobby_core::admission::{Admission, Caller};
use gobby_core::daemon_git::DaemonGit;
use gobby_core::domain_error::DomainError;
use gobby_core::family::{
    ConfigEpoch, ContextParts, Extensions, FamilyContext, FramePublisher, PublishRefused,
    config_channel,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_sessions::analyzer::{HandoffContext, extract_handoff_context};
use gobby_sessions::analyzer_turns::analyzer_turns;
use gobby_sessions::ports::{
    DefinitionCapabilities, SummaryJoinObserver, SummaryJoinPort, SummaryModel,
    SummaryModelFailure, SummaryModelPort, SummaryModelRequest,
};
use gobby_sessions::summary_context::{
    SummaryInput, SummarySource, build_summary_context, first_user_goal, source_context_hash,
    transcript_sections,
};
use gobby_sessions::summary_format::{
    SummaryPromptError, format_structured_context, format_turns_for_llm, format_unresolved_errors,
    render_summary_prompt,
};
use gobby_sessions::summary_git::enrich_git_context;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_sessions::transcripts::parser::CliFormat;
use gobby_sessions::{SESSIONS, SessionServices, SessionsHost};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

#[path = "support/git.rs"]
mod git_support;
mod support;

use git_support::{git, git_environment};
use support::{MACHINE, PROJECT, SESSION, USER, with_fixture, with_session};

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

fn user(text: &str) -> Value {
    json!({"type": "user", "message": {"role": "user", "content": text}})
}

#[test]
fn first_user_goal_reads_only_what_it_needs() -> Result<()> {
    let transcript = |records: &[Value]| {
        let lines: Vec<_> = records.iter().map(|record| format!("{record}\n")).collect();
        lines.concat().into_bytes()
    };
    let result = json!({"type": "user", "message": {"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "call", "content": "Not a goal"}
    ]}});
    let reply = json!({"type": "assistant", "message": {"role": "assistant", "content": [
        {"type": "text", "text": "Not a goal either"}
    ]}});
    let goal = user("  Build a sample report \n");

    // `_scan_first_user_goal` in src/gobby/sessions/summary_transcripts.py stops at the first user
    // text, so it never decodes the line after it.
    let mut claude = transcript(&[reply, result, user("  "), goal.clone(), user("Later")]);
    claude.extend(b"\xff\n");
    assert_eq!(
        first_user_goal(CliFormat::Claude, claude.as_slice(), 20)?.as_deref(),
        Some("Build a sample report")
    );
    let codex = transcript(&[json!({"type": "response_item", "payload": {
        "type": "message", "role": "user",
        "content": [{"type": "input_text", "text": "Inspect a synthetic report"}]
    }})]);
    assert_eq!(
        first_user_goal(CliFormat::Codex, codex.as_slice(), 20)?.as_deref(),
        Some("Inspect a synthetic report")
    );

    // The limit counts every line, blank ones included.
    let late = [b"\n\n".as_slice(), &transcript(std::slice::from_ref(&goal))].concat();
    assert_eq!(
        first_user_goal(CliFormat::Claude, late.as_slice(), 2)?,
        None
    );
    assert!(first_user_goal(CliFormat::Claude, late.as_slice(), 3)?.is_some());

    let broken = [b"\xff\n".as_slice(), &transcript(&[goal])].concat();
    assert!(first_user_goal(CliFormat::Claude, broken.as_slice(), 20).is_err());
    Ok(())
}

/// An assistant record that edits `files`.
fn edits<S: AsRef<str>>(text: &str, files: &[S]) -> Value {
    let calls = files.iter().enumerate().map(|(index, file)| {
        json!({
            "type": "tool_use",
            "id": format!("call-{index}"),
            "name": "Edit",
            "input": {"file_path": file.as_ref()},
        })
    });
    let content: Vec<_> = std::iter::once(json!({"type": "text", "text": text}))
        .chain(calls)
        .collect();
    json!({"type": "assistant", "message": {"role": "assistant", "content": content}})
}

/// A repository whose one commit holds `notes.txt`.
fn repository(path: &Path) -> Result<()> {
    fs::create_dir(path)?;
    git(path, &["init", "-q"], None)?;
    fs::write(path.join("notes.txt"), "one\ntwo\n")?;
    git(path, &["add", "."], None)?;
    git(path, &["commit", "-qm", "base files"], None)?;
    Ok(())
}

async fn build(
    pool: &Pool,
    source: &str,
    records: &[Value],
    initial_goal: Option<&str>,
    workspace: &Path,
) -> Result<SummarySource, DomainError> {
    let git = DaemonGit::with_environment(git_environment());
    let input = SummaryInput {
        session_id: SESSION,
        source,
        records,
        initial_goal,
        workspace,
    };
    build_summary_context(pool, &git, input).await
}

async fn seed_summary_records(pool: &Pool) -> Result<()> {
    pool.get()
        .await?
        .batch_execute(&format!(
            r#"UPDATE session_variables
             SET variables = variables || '{{"open_tool_errors": [
                 {{"tool": "Read", "target_key": "src/example.txt", "error": "Synthetic failure",
                   "first_at": "2026-01-02T03:04:05Z", "last_at": "2026-01-02T03:04:05Z", "count": 2}},
                 {{"tool": "Malformed fixture"}}
             ]}}'
             WHERE session_id = '{SESSION}';

             INSERT INTO tasks (id, project_id, seq_num, title, description)
             VALUES ('3a000000-0000-4000-8000-000000000001', '{PROJECT}', 7, 'Third note',
                     'First line' || chr(10) || repeat('é', 110)),
                    ('3b000000-0000-4000-8000-000000000001', '{PROJECT}', 8, 'Fourth note',
                     repeat('x', 120)),
                    ('3c000000-0000-4000-8000-000000000001', '{PROJECT}', NULL, 'Old cleanup', NULL);
             UPDATE tasks SET closed_at = '2026-01-03 00:00:00+00', closed_reason = 'done'
             WHERE id = '3c000000-0000-4000-8000-000000000001';
             INSERT INTO task_dependencies (task_id, depends_on, dep_type)
             VALUES ('3a000000-0000-4000-8000-000000000001',
                     '3c000000-0000-4000-8000-000000000001', 'blocks');
             INSERT INTO task_dependencies (task_id, depends_on, dep_type)
             VALUES ('3a000000-0000-4000-8000-000000000001',
                     '3b000000-0000-4000-8000-000000000001', 'blocks');
             INSERT INTO session_tasks (session_id, task_id, action, created_at)
             VALUES ('{SESSION}', '3b000000-0000-4000-8000-000000000001', 'worked_on',
                     '2026-01-01 00:00:00+00'),
                    ('{SESSION}', '3a000000-0000-4000-8000-000000000001', 'worked_on',
                     '2026-01-02 00:00:00+00'),
                    ('{SESSION}', '3c000000-0000-4000-8000-000000000001', 'closed',
                     '2026-01-03 00:00:00+00');

             INSERT INTO memories
                 (id, project_id, source_session_id, memory_type, content, tags, created_at)
             VALUES ('4a000000-0000-4000-8000-000000000001', '{PROJECT}', NULL, 'fact',
                     'of no session', NULL, '2026-02-02 00:00:00+00'),
                    ('4a000000-0000-4000-8000-000000000002', '{PROJECT}', '{SESSION}', 'preference',
                     '  padded note ', '["beta", "alpha"]', '2026-02-01 05:00:00+00'),
                    ('4a000000-0000-4000-8000-000000000003', '{PROJECT}', '{SESSION}', 'fact',
                     repeat('é', 201), '[]', '2026-02-01 04:00:00+00'),
                    ('4a000000-0000-4000-8000-000000000004', '{PROJECT}', '{SESSION}', 'pattern',
                     repeat('y', 200), NULL, '2026-02-01 03:00:00+00'),
                    ('4a000000-0000-4000-8000-000000000005', '{PROJECT}', '{SESSION}', 'context',
                     'deleted later', '["gone"]', '2026-02-01 02:00:00+00'),
                    ('4a000000-0000-4000-8000-000000000006', '{PROJECT}', '{SESSION}', 'fact',
                     'same time, lower id', NULL, '2026-02-01 01:00:00+00'),
                    ('4a000000-0000-4000-8000-000000000007', '{PROJECT}', '{SESSION}', 'fact',
                     'same time, higher id', NULL, '2026-02-01 01:00:00+00');
             UPDATE memories SET deleted_at = '2026-02-03 00:00:00+00'
             WHERE id = '4a000000-0000-4000-8000-000000000005';
             INSERT INTO memories (id, project_id, source_session_id, content, created_at)
             SELECT gen_random_uuid(), '{PROJECT}', '{SESSION}', 'filler ' || n,
                    timestamptz '2026-01-31 00:00:00+00' - n * interval '1 hour'
             FROM generate_series(1, 15) AS n;"#
        ))
        .await?;
    Ok(())
}

/// Expected values follow src/gobby/sessions/summary_context.py, workspace_context.py beside it
/// and src/gobby/workflows/git_utils.py. The transcript sections follow the rule above `EXPECTED`,
/// and memories with equal times come newest id first.
#[test]
fn summary_context_and_analyzer_match_python() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let repo = folder.path().join("repo");
    fs::create_dir(&repo)?;
    let commit = |message: &str, date: &str| {
        git(&repo, &["add", "."], None)?;
        git(&repo, &["commit", "-qm", message], Some(date))?;
        git(&repo, &["rev-parse", "HEAD"], None)
    };
    git(&repo, &["init", "-q"], None)?;
    fs::write(repo.join("notes.txt"), "one\n")?;
    fs::write(repo.join("a.txt"), "alpha\n")?;
    fs::write(repo.join("old.txt"), "moved text\n")?;
    let base = commit("base files", "2026-01-01T00:00:00Z")?;
    fs::write(repo.join("a.txt"), "beta\n")?;
    commit("only another file", "2026-01-02T00:00:00Z")?;
    fs::write(repo.join("notes.txt"), "one\ntwo\n")?;
    let second = commit("notes | second", "2026-01-03T00:00:00Z")?;
    // The session does not edit a.txt. Read as a pattern, `[ab].txt` would match it.
    fs::write(repo.join("a.txt"), "gamma\n")?;
    fs::write(repo.join("[ab].txt"), "new\n")?;
    fs::write(repo.join("notes.txt"), "one\ntwo\nthree\n")?;
    fs::write(repo.join("-x.txt"), "dash\n")?;
    git(&repo, &["add", "--", "-x.txt"], None)?;
    git(&repo, &["mv", "old.txt", "new.txt"], None)?;

    let outside = folder.path().join("outside.txt");
    let outside = outside.to_str().expect("UTF-8 temporary path");
    let files = [
        "notes.txt",
        "-x.txt",
        "[ab].txt",
        "old.txt",
        "new.txt",
        outside,
    ];
    let records = [
        user("Add a third note\nKeep it short"),
        edits("Decided to add one line.", &files),
        json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call-0", "content": "done"}
        ]}}),
        json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "text", "text": "The note is in place."}
        ]}}),
    ];

    let source = with_session("active", async |pool| {
        seed_summary_records(&pool).await?;
        Ok(build(&pool, "claude", &records, Some("Keep notes"), &repo).await?)
    })?;

    let status = "A  -x.txt\nR  new.txt\n M notes.txt\n?? [ab].txt";
    let structured_context = format!(
        "Original Goal: Keep notes\n\n\
         Unresolved Tool Errors:\n\
         - error_id: error-833316f5 | tool: Read | target: src/example.txt | \
         error preview: Synthetic failure | \
         full error: get_variable(name=\"open_tool_errors\", session_id=<current>), \
         then select the record by error_id=\"error-833316f5\" | count: 2\n\n\
         Files Modified:\n  - -x.txt\n  - {outside}\n  - [ab].txt\n  - new.txt\n  - notes.txt\n  \
         - old.txt\n\n\
         Recent Commits:\n  - {} notes | second\n  - {} base files\n\n\
         Recent Activity:\n  - Edit: notes.txt\n  - Edit: -x.txt\n  - Edit: [ab].txt\n  \
         - Edit: old.txt\n  - Edit: new.txt\n  - Edit: {outside}\n\n\
         Key Decisions:\n  - Decided to add one line.",
        &second[..7],
        &base[..7],
    );
    let claimed_tasks = format!(
        "- 3c000000 [closed] Old cleanup\n\
         - #7 [open] Third note\n  First line {}...\n  Blocked by: 3c000000, 3b000000\n\
         - #8 [open] Fourth note\n  {}",
        "é".repeat(109),
        "x".repeat(120),
    );
    let mut session_memories = vec![
        "- [preference] padded note (tags: beta, alpha)".to_owned(),
        format!("- [fact] {}...", "é".repeat(197)),
        format!("- [pattern] {}", "y".repeat(200)),
        "- [context] deleted later (tags: gone)".to_owned(),
        "- [fact] same time, higher id".to_owned(),
        "- [fact] same time, lower id".to_owned(),
    ];
    session_memories.extend((1..=14).map(|n| format!("- [fact] filler {n}")));
    assert_eq!(
        source.context,
        json!({
            "transcript_summary": "[Turn 1 - user]: Add a third note\nKeep it short\n\n\
                [Turn 2 - assistant]: Decided to add one line. [Tool: Edit] [Tool: Edit] \
                [Tool: Edit] [Tool: Edit] [Tool: Edit] [Tool: Edit]\n\n\
                [Turn 3 - user]: [Result: done]\n\n\
                [Turn 4 - assistant]: The note is in place.",
            "last_messages": "[Turn 1 - user]: Add a third note\nKeep it short\n\n\
                [Turn 2 - assistant]: Decided to add one line.\n\n\
                [Turn 3 - assistant]: The note is in place.",
            "git_status": status,
            "file_changes": "Modified/Deleted:\n\
                A\t-x.txt\nR100\told.txt\tnew.txt\nM\tnotes.txt\n\n\
                Untracked:\n[ab].txt",
            "git_diff_summary": "### Diff Summary\n```\n\
                -x.txt             | 1 +\n \
                old.txt => new.txt | 0\n \
                notes.txt          | 1 +\n \
                3 files changed, 2 insertions(+)\n```\n\n\
                ### Actual Changes\n```diff\n\
                diff --git a/-x.txt b/-x.txt\n\
                new file mode 100644\n\
                index 0000000..a2544f7\n\
                --- /dev/null\n\
                +++ b/-x.txt\n\
                @@ -0,0 +1 @@\n\
                +dash\n\
                diff --git a/old.txt b/new.txt\n\
                similarity index 100%\n\
                rename from old.txt\n\
                rename to new.txt\n\
                diff --git a/notes.txt b/notes.txt\n\
                index 814f4a4..4cb29ea 100644\n\
                --- a/notes.txt\n\
                +++ b/notes.txt\n\
                @@ -1,2 +1,3 @@\n \
                one\n \
                two\n\
                +three\n```",
            "structured_context": structured_context,
            "claimed_tasks": claimed_tasks,
            "session_memories": session_memories.join("\n"),
            "external_id": "32000000-000",
            "session_id": "32000000-0000-4000-8000-000000000001",
            "session_source": "claude",
            "project_path": repo.to_str(),
        })
    );
    assert_eq!(source.handoff.git_status, status);
    assert_eq!(
        source.handoff.git_commits,
        [
            json!({"hash": second, "message": "notes | second"}),
            json!({"hash": base, "message": "base files"}),
        ]
    );
    assert_eq!(
        source.handoff.unresolved_errors,
        [json!({
            "error_id": "error-833316f5",
            "tool": "Read",
            "target_key": "src/example.txt",
            "error": "Synthetic failure",
            "first_at": "2026-01-02T03:04:05+00:00",
            "last_at": "2026-01-02T03:04:05+00:00",
            "count": 2,
        })]
    );
    Ok(())
}

#[test]
fn summary_without_edits_has_no_git_state() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let repo = folder.path().join("repo");
    repository(&repo)?;
    fs::write(repo.join("notes.txt"), "changed\n")?;
    let item = |payload: Value| json!({"type": "response_item", "payload": payload});
    let records = [
        item(json!({"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "Inspect a synthetic report"}]})),
        item(
            json!({"type": "function_call", "name": "Bash", "call_id": "commit",
            "arguments": "{\"command\":\"git commit -m 'sample'\"}"}),
        ),
        item(json!({"type": "function_call_output", "call_id": "commit",
            "output": "[example b2c3d4e] sample"})),
    ];

    let source = with_session("active", async |pool| {
        Ok(build(&pool, "codex", &records, None, &repo).await?)
    })?;

    assert_eq!(
        source.context["structured_context"],
        "Original Goal: Inspect a synthetic report\n\n\
         Recent Activity:\n  - Ran: git commit -m 'sample'"
    );
    for key in [
        "git_status",
        "file_changes",
        "git_diff_summary",
        "claimed_tasks",
        "session_memories",
    ] {
        assert_eq!(source.context[key], "", "{key}");
    }
    // Only the prompt leaves out the commits the transcript shows.
    assert_eq!(source.handoff.git_commits.len(), 1);
    Ok(())
}

/// What the summary says about Git when the session edited `files` in `workspace`.
struct GitCase {
    label: &'static str,
    workspace: PathBuf,
    files: Vec<String>,
    status: String,
    changes: String,
    diff: String,
}

#[test]
fn summary_git_state_follows_the_workspace() -> Result<()> {
    let folder = tempfile::tempdir()?;
    // Python names the resolved path in its messages.
    let resolved = folder.path().canonicalize()?;
    let repo = |name: &str| -> Result<PathBuf> {
        let path = folder.path().join(name);
        repository(&path)?;
        Ok(path)
    };
    let clean = repo("clean")?;
    let dirty = repo("dirty")?;
    fs::write(dirty.join("notes.txt"), "one\ntwo\nthree\n")?;
    let nested = dirty.join("nested");
    fs::create_dir(&nested)?;
    let restored = repo("restored")?;
    fs::write(restored.join("notes.txt"), "staged\n")?;
    git(&restored, &["add", "."], None)?;
    fs::write(restored.join("notes.txt"), "one\ntwo\n")?;
    let long = repo("long")?;
    fs::write(long.join("notes.txt"), format!("{}\n", "é".repeat(9_000)))?;
    let long_id = git(&long, &["hash-object", "--", "notes.txt"], None)?;
    let plain = folder.path().join("plain");
    fs::create_dir(&plain)?;
    let unborn = folder.path().join("unborn");
    fs::create_dir(&unborn)?;
    git(&unborn, &["init", "-q"], None)?;

    let text = |path: PathBuf| path.to_str().expect("UTF-8 temporary path").to_owned();
    let notes = || vec!["notes.txt".to_owned()];
    let unavailable = |reason: &str, name: &str| {
        let path = resolved.join(name);
        format!(
            "[git context unavailable: session workspace {reason}: {}]",
            path.display()
        )
    };
    let gone = unavailable("no longer exists", "gone");
    let not_git = unavailable("is not a git repository", "plain");
    let dirty_diff = "### Diff Summary\n```\n\
        notes.txt | 1 +\n \
        1 file changed, 1 insertion(+)\n```\n\n\
        ### Actual Changes\n```diff\n\
        diff --git a/notes.txt b/notes.txt\n\
        index 814f4a4..4cb29ea 100644\n\
        --- a/notes.txt\n\
        +++ b/notes.txt\n\
        @@ -1,2 +1,3 @@\n \
        one\n \
        two\n\
        +three\n```";
    // The diff has 122 characters before the first `é`, so 9,122 in all.
    let long_diff = format!(
        "### Diff Summary\n```\n\
         notes.txt | 3 +--\n \
         1 file changed, 1 insertion(+), 2 deletions(-)\n```\n\n\
         ### Actual Changes\n```diff\n\
         diff --git a/notes.txt b/notes.txt\n\
         index 814f4a4..{} 100644\n\
         --- a/notes.txt\n\
         +++ b/notes.txt\n\
         @@ -1,2 +1 @@\n\
         -one\n\
         -two\n\
         +{}\n\n... (truncated, 1122 chars omitted)\n```",
        &long_id[..7],
        "é".repeat(7_878),
    );
    let cases = [
        GitCase {
            label: "clean",
            workspace: clean,
            files: notes(),
            status: String::new(),
            changes: "No changes".into(),
            diff: String::new(),
        },
        GitCase {
            label: "absolute path in the workspace",
            workspace: dirty.clone(),
            files: vec![text(dirty.join("notes.txt"))],
            status: " M notes.txt".into(),
            changes: "Modified/Deleted:\nM\tnotes.txt".into(),
            diff: dirty_diff.into(),
        },
        // Python reads the empty path list as no limit and sends the whole workspace's diff.
        GitCase {
            label: "every path outside the workspace",
            workspace: dirty.clone(),
            files: vec![text(folder.path().join("outside.txt"))],
            status: String::new(),
            changes: String::new(),
            diff: String::new(),
        },
        // Git accepts these paths, because the repository is larger than the workspace.
        GitCase {
            label: "parent folder of the workspace",
            workspace: nested.clone(),
            files: vec!["../notes.txt".into(), text(nested.join("../notes.txt"))],
            status: String::new(),
            changes: String::new(),
            diff: String::new(),
        },
        GitCase {
            label: "parent folder inside the workspace",
            workspace: dirty,
            files: vec!["nested/../notes.txt".into()],
            status: " M notes.txt".into(),
            changes: "Modified/Deleted:\nM\tnotes.txt".into(),
            diff: dirty_diff.into(),
        },
        GitCase {
            label: "staged, then restored on disk",
            workspace: restored,
            files: notes(),
            status: "MM notes.txt".into(),
            changes: "No changes".into(),
            diff: "### Diff Summary\n```\n\
                notes.txt | 3 +--\n \
                1 file changed, 1 insertion(+), 2 deletions(-)\n```\n\n\
                ### Actual Changes\n```diff\n\
                diff --git a/notes.txt b/notes.txt\n\
                index 814f4a4..19d9cc8 100644\n\
                --- a/notes.txt\n\
                +++ b/notes.txt\n\
                @@ -1,2 +1 @@\n\
                -one\n\
                -two\n\
                +staged\n```"
                .into(),
        },
        GitCase {
            label: "long diff",
            workspace: long,
            files: notes(),
            status: " M notes.txt".into(),
            changes: "Modified/Deleted:\nM\tnotes.txt".into(),
            diff: long_diff,
        },
        GitCase {
            label: "missing workspace",
            workspace: folder.path().join("gone"),
            files: notes(),
            status: gone.clone(),
            changes: gone,
            diff: String::new(),
        },
        GitCase {
            label: "not a repository",
            workspace: plain,
            files: notes(),
            status: not_git.clone(),
            changes: not_git,
            diff: String::new(),
        },
    ];

    with_session("active", async |pool| {
        for case in &cases {
            let records = [edits("Edit", &case.files)];
            let source = build(&pool, "claude", &records, None, &case.workspace).await?;
            let sections = ["git_status", "file_changes", "git_diff_summary"]
                .map(|key| source.context[key].as_str());
            let expected =
                [&case.status, &case.changes, &case.diff].map(|text| Some(text.as_str()));
            assert_eq!(sections, expected, "{}", case.label);
            assert_eq!(source.handoff.git_status, case.status, "{}", case.label);
        }
        // Without a first commit there is no HEAD to compare with, and Python raises.
        let records = [edits("Edit", &notes())];
        let source = build(&pool, "claude", &records, None, &unborn).await;
        assert!(source.is_err());
        Ok(())
    })
}

#[tokio::test]
async fn failed_git_status_is_named_in_the_handoff() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let repo = folder.path().join("repo");
    repository(&repo)?;
    let head = git(&repo, &["rev-parse", "HEAD"], None)?;
    fs::write(repo.join(".git/index"), "not an index")?;
    let mut handoff = HandoffContext {
        files_modified: vec!["notes.txt".into()],
        ..HandoffContext::default()
    };

    let daemon_git = DaemonGit::with_environment(git_environment());
    enrich_git_context(&daemon_git, &mut handoff, &repo).await;

    let status = &handoff.git_status;
    assert!(
        status.starts_with("[git status unavailable: fatal: ") && status.ends_with(']'),
        "{status}"
    );
    assert_eq!(
        handoff.git_commits,
        [json!({"hash": head, "message": "base files"})]
    );
    Ok(())
}

/// Python drops a tasks or memories section it cannot read. It does not guard the tool errors.
#[test]
fn unreadable_summary_rows_leave_their_sections_empty() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let records = [user("Inspect a synthetic report")];
    // The pool's role does not own the tables.
    let rename = async |url: &str, table: &str| -> Result<()> {
        let url = url.to_owned();
        let sql = format!("ALTER TABLE {table} RENAME TO {table}_away");
        tokio::task::spawn_blocking(move || -> Result<()> {
            Ok(connect_readwrite_without_grant(&url)?.batch_execute(&sql)?)
        })
        .await?
    };
    with_fixture("active", async |pool, url| {
        rename(url, "session_tasks").await?;
        rename(url, "memories").await?;
        let source = build(&pool, "claude", &records, None, folder.path()).await?;
        assert_eq!(source.context["claimed_tasks"], "");
        assert_eq!(source.context["session_memories"], "");

        rename(url, "session_variables").await?;
        let source = build(&pool, "claude", &records, None, folder.path()).await;
        assert!(source.is_err());
        Ok(())
    })
}

// ---- HTTP POST /api/sessions/{session_id}/generate-summary (plan 4.1.1) ----

const CORPUS: &str = include_str!("../../../tests/contracts/sessions_3b/cases/public.json");
const HANDOFF_SESSION: &str = "c1ede3b0-69d6-5f16-895c-ea578bfecd77";
const JOIN_SESSION: &str = "58100000-0000-4000-9000-000000000010";
const UNKNOWN_SESSION: &str = "1d537516-8921-57b7-8fc2-58838361b188";
const PROVIDER_SESSION: &str = "58100000-0000-4000-9000-0000000000a1";
const CORRUPT_SESSION: &str = "58100000-0000-4000-9000-0000000000a2";
const UNSUPPORTED_SESSION: &str = "58100000-0000-4000-9000-0000000000a3";
const UNREADABLE_SESSION: &str = "58100000-0000-4000-9000-0000000000a4";

/// Declared divergence, held in this lane until activation (D84; ruling d7ea56dd): the waiver id
/// and decision anchor are assigned in the activation commit.
struct DeclaredDivergence {
    case: &'static str,
    python_status: u64,
    candidate: &'static str,
}

const PROVIDER_FAILURE: DeclaredDivergence = DeclaredDivergence {
    case: "generate_summary.provider_failure",
    python_status: 422,
    candidate: "candidate_response",
};
const SOURCE_EXCEPTION: DeclaredDivergence = DeclaredDivergence {
    case: "generate_summary.source_exception",
    python_status: 422,
    candidate: "candidate_response",
};
const ROUTE_SOURCE_EXCEPTION: DeclaredDivergence = DeclaredDivergence {
    case: "generate_summary.route_source_exception",
    python_status: 422,
    candidate: "candidate_response",
};

/// A daemon home that is also the user's home, so Claude transcripts live under
/// `.claude/projects`. Its `machine_id` names the support machine, so seeded sessions are local.
struct RouteHome(PathBuf);

impl RouteHome {
    fn new() -> Result<Self> {
        let root = std::env::temp_dir().join(format!("session-summaries-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        let home = Self(root);
        fs::write(home.0.join("machine_id"), MACHINE.to_string())?;
        fs::create_dir_all(home.transcript(""))?;
        Ok(home)
    }

    fn transcript(&self, name: &str) -> PathBuf {
        self.0.join(".claude/projects").join(name)
    }

    fn transcripts(&self, pool: &Arc<Pool>) -> TranscriptHost {
        TranscriptHost::new(Arc::clone(pool), self.0.clone()).with_user_home(self.0.clone())
    }
}

impl Drop for RouteHome {
    fn drop(&mut self) {
        let locked = self.transcript("locked");
        let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o755));
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
struct RouteHost(Option<SessionServices>);

impl SessionsHost for RouteHost {
    fn session_services(&self) -> Option<SessionServices> {
        self.0.clone()
    }

    fn definitions(&self) -> Option<Arc<dyn DefinitionCapabilities>> {
        None
    }

    fn presents_recovery_key(&self, _parts: &Parts) -> bool {
        false
    }
}

struct SilentPublisher;

impl FramePublisher for SilentPublisher {
    fn publish_frames(&self, _filter: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        Ok(())
    }
}

/// What the doubled model does with each call.
enum Script {
    /// Answer `Failed`, as a provider error does.
    Fail,
    /// Signal `entered`, wait until `release` reads true, then answer `markdown`.
    Answer {
        markdown: String,
        entered: Arc<Notify>,
        release: watch::Receiver<bool>,
    },
}

/// A synthetic text model that records every request it receives.
struct ModelDouble {
    calls: Mutex<Vec<SummaryModelRequest>>,
    script: Script,
}

impl ModelDouble {
    fn new(script: Script) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            script,
        })
    }

    fn calls(&self) -> Vec<SummaryModelRequest> {
        self.calls.lock().expect("model call log").clone()
    }
}

impl SummaryModel for ModelDouble {
    fn generate(
        &self,
        request: SummaryModelRequest,
    ) -> BoxFut<'_, Result<String, SummaryModelFailure>> {
        self.calls.lock().expect("model call log").push(request);
        Box::pin(async move {
            match &self.script {
                Script::Fail => Err(SummaryModelFailure::Failed),
                Script::Answer {
                    markdown,
                    entered,
                    release,
                } => {
                    entered.notify_one();
                    let mut release = release.clone();
                    let _ = release.wait_for(|open| *open).await;
                    Ok(markdown.clone())
                }
            }
        })
    }
}

/// Wakes the test when the route attaches a request to a running generation.
struct JoinProbe(Arc<Notify>);

impl SummaryJoinObserver for JoinProbe {
    fn attached(&self, _session_id: &str) {
        self.0.notify_one();
    }
}

struct ModelForward(Arc<ModelDouble>);

impl SummaryModel for ModelForward {
    fn generate(
        &self,
        request: SummaryModelRequest,
    ) -> BoxFut<'_, Result<String, SummaryModelFailure>> {
        self.0.generate(request)
    }
}

fn route_services(
    pool: &Arc<Pool>,
    home: &RouteHome,
    model: Option<Arc<ModelDouble>>,
    attached: Option<Arc<Notify>>,
) -> RouteHost {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    extensions.insert(home.transcripts(pool));
    if let Some(model) = model {
        extensions.insert(SummaryModelPort(Arc::new(ModelForward(model))));
    }
    if let Some(attached) = attached {
        extensions.insert(SummaryJoinPort(Arc::new(JoinProbe(attached))));
    }
    let context = FamilyContext::new(ContextParts {
        publisher: Arc::new(SilentPublisher),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(pool)),
        config,
        home: home.0.clone(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    RouteHost(SessionServices::from_context(&context))
}

fn route(host: RouteHost) -> Router {
    let router: Router<RouteHost> = SESSIONS.router();
    router.with_state(host)
}

fn route_caller() -> Caller {
    Caller::ApiKey {
        user_id: USER.to_string(),
        machine_id: MACHINE.to_string(),
        key_id: "synthetic-summary-caller".into(),
    }
}

/// POST without a body, as the Python route takes. An empty response body reads as null.
async fn post(router: &Router, id: &str) -> Result<(u16, Value)> {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{id}/generate-summary"))
        .extension(Admission::Admitted(route_caller()))
        .body(Body::empty())?;
    invoke_route(router.clone(), request).await
}

async fn invoke_route<S>(mut service: S, request: Request<Body>) -> Result<(u16, Value)>
where
    S: axum::ServiceExt<Request<Body>, Response = Response<Body>, Error = Infallible>,
{
    let response = service.call(request).await?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, body))
}

fn recorded(corpus: &Value, case: &str, field: &str) -> (u16, Value) {
    let record = &corpus[case][field];
    let status =
        u16::try_from(record["status"].as_u64().expect("recorded status")).expect("HTTP status");
    (status, record["body"].clone())
}

/// Python's elapsed time is masked in the corpus; a native answer must carry a number there.
fn mask_elapsed(answer: &mut (u16, Value)) {
    if answer.1["response_time_ms"].is_u64() {
        answer.1["response_time_ms"] = json!("<elapsed>");
    }
}

fn is_source_hash(value: &Value) -> bool {
    value.as_str().is_some_and(|hash| {
        hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn assert_divergence(corpus: &Value, divergence: &DeclaredDivergence, actual: &(u16, Value)) {
    let case = &corpus[divergence.case];
    assert_eq!(
        case["response"]["status"].as_u64(),
        Some(divergence.python_status)
    );
    let candidate = &case[divergence.candidate];
    let expected = (
        u16::try_from(candidate["status"].as_u64().expect("candidate status"))
            .expect("HTTP status"),
        candidate["body"].clone(),
    );
    assert_eq!(actual, &expected, "{}", divergence.case);
}

async fn seed_route_session(
    pool: &Pool,
    id: &str,
    seq: i32,
    source: &str,
    status: &str,
    transcript: Option<&Path>,
) -> Result<()> {
    let id = Uuid::parse_str(id)?;
    let transcript = transcript.map(|path| path.to_str().expect("fixture path is UTF-8"));
    pool.get()
        .await?
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, transcript_path)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            &[&id, &id.to_string(), &MACHINE, &source, &PROJECT, &seq, &status, &transcript],
        )
        .await?;
    Ok(())
}

/// The delivered clear handoff and the summary columns `generate_summary.no_body` starts from.
async fn seed_delivered_handoff(pool: &Pool, corpus: &Value) -> Result<()> {
    let case = &corpus["generate_summary.no_body"];
    let fixture = &case["fixture"]["delivered_handoff"];
    let before = &case["effects"][0]["before"];
    let after_markdown = case["effects"][0]["after"]["summary_markdown"]
        .as_str()
        .expect("recorded summary markdown");
    // Python appends the evidence sections to the authored handoff's rendered markdown.
    let (rendered, _) = after_markdown
        .split_once("\n\n## Active Task")
        .expect("recorded evidence sections");
    let session = Uuid::parse_str(HANDOFF_SESSION)?;
    let handoff = Uuid::parse_str(fixture["id"].as_str().expect("handoff id"))?;
    let continuation = Uuid::parse_str(
        fixture["continuation_session_id"]
            .as_str()
            .expect("continuation session"),
    )?;
    let text = |value: &Value| value.as_str().expect("fixture text").to_owned();
    let client = pool.get().await?;
    client
        .execute(
            "UPDATE sessions SET summary_path = $2, summary_markdown = $3,
                 summary_generation_mode = $4, summary_source_context_hash = $5,
                 summary_generated_at = '2026-01-01T00:00:00Z'
             WHERE id = $1",
            &[
                &session,
                &text(&before["summary_path"]),
                &text(&before["summary_markdown"]),
                &text(&before["summary_generation_mode"]),
                &text(&before["summary_source_context_hash"]),
            ],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_handoffs (id, session_id, current_state, next_steps_json,
                 key_decisions_json, rendered_markdown, content_sha256, authored_at)
             VALUES ($1, $2, $3, $4::text::jsonb, $5::text::jsonb, $6, $7, now())",
            &[
                &handoff,
                &session,
                &text(&fixture["current_state"]),
                &fixture["next_steps"].to_string(),
                &fixture["key_decisions"].to_string(),
                &rendered,
                &text(&fixture["content_sha256"]),
            ],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_handoff_deliveries (handoff_id, attempt_id, boundary_kind,
                 continuation_session_id)
             VALUES ($1, $2, $3, $4)",
            &[
                &handoff,
                &text(&fixture["attempt_id"]),
                &text(&fixture["boundary_kind"]),
                &continuation,
            ],
        )
        .await?;
    Ok(())
}

async fn summary_state(pool: &Pool, id: &str) -> Result<Value> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT summary_path, summary_markdown, summary_generation_mode,
                 summary_source_context_hash, summary_generated_at IS NOT NULL
             FROM sessions WHERE id = $1",
            &[&Uuid::parse_str(id)?],
        )
        .await?;
    Ok(json!({
        "summary_path": row.get::<_, Option<String>>(0),
        "summary_markdown": row.get::<_, Option<String>>(1),
        "summary_generation_mode": row.get::<_, Option<String>>(2),
        "summary_source_context_hash": row.get::<_, Option<String>>(3),
        "has_generated_at": row.get::<_, bool>(4),
    }))
}

fn claude_line(index: usize, role: &str, text: &str) -> Value {
    let content = if role == "user" {
        json!(text)
    } else {
        json!([{"type": "text", "text": text}])
    };
    json!({"type": role, "uuid": format!("synthetic-{}", index + 1),
        "timestamp": format!("2026-01-01T00:00:0{index}Z"),
        "message": {"role": role, "content": content}})
}

/// A complete Claude transcript whose first user message gives the initial goal.
fn write_transcript(path: &Path) -> Result<()> {
    let lines = [
        claude_line(0, "user", "Record a summary from the same session route."),
        claude_line(
            1,
            "assistant",
            "Reviewed a synthetic transcript and recorded its outcome.",
        ),
    ];
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    fs::write(path, text)?;
    Ok(())
}

/// A transcript whose second, newline-terminated record does not decode, at byte 36.
/// Python raises `TranscriptReadError(path, 36)` for it (`decode_transcript_record`).
fn write_corrupt_transcript(path: &Path) -> Result<()> {
    let mut first = String::from(r#"{"type":"summary","pad":""#);
    while first.len() < 33 {
        first.push('x');
    }
    first.push_str("\"}\n");
    ensure!(first.len() == 36, "the first record ends at byte 36");
    let tail = claude_line(2, "user", "A record after the corrupt one.");
    fs::write(path, format!("{first}not json\n{tail}\n"))?;
    Ok(())
}

/// Every Python answer of the route, with the doubled model and Sessions' real pipeline.
#[test]
fn generate_summary_route_matches_python() -> Result<()> {
    let corpus: Value = serde_json::from_str(CORPUS)?;
    let home = RouteHome::new()?;
    with_session("active", async |pool| {
        let pool = Arc::new(pool);

        // 503: no Sessions service at all.
        let mut answer = post(&route(RouteHost(None)), JOIN_SESSION).await?;
        mask_elapsed(&mut answer);
        assert_eq!(
            answer,
            recorded(&corpus, "generate_summary.no_service", "response")
        );

        // 503 without a model. Not recorded in the corpus: the text is Python's
        // `generate_session_summary` answer when `llm_service` is None (analytics.py).
        let without_model = route(route_services(&pool, &home, None, None));
        assert_eq!(
            post(&without_model, JOIN_SESSION).await?,
            (503, json!({"detail": "LLM service not available"}))
        );

        // 404 for a session that does not exist.
        let idle = ModelDouble::new(Script::Fail);
        let router = route(route_services(&pool, &home, Some(Arc::clone(&idle)), None));
        assert_eq!(
            post(&router, UNKNOWN_SESSION).await?,
            recorded(&corpus, "generate_summary.unknown_session", "response")
        );

        // 200: an expired session with a delivered clear handoff summarizes the handoff
        // without a model call and stores it.
        seed_route_session(&pool, HANDOFF_SESSION, 20, "claude", "expired", None).await?;
        seed_delivered_handoff(&pool, &corpus).await?;
        let mut answer = post(&router, HANDOFF_SESSION).await?;
        mask_elapsed(&mut answer);
        assert_eq!(
            answer,
            recorded(&corpus, "generate_summary.no_body", "response")
        );
        assert_eq!(
            summary_state(&pool, HANDOFF_SESSION).await?,
            corpus["generate_summary.no_body"]["effects"][0]["after"]
        );

        // 422: the provider fails once.
        let provider = home.transcript("provider.jsonl");
        write_transcript(&provider)?;
        seed_route_session(
            &pool,
            PROVIDER_SESSION,
            21,
            "claude",
            "active",
            Some(&provider),
        )
        .await?;
        let failing = ModelDouble::new(Script::Fail);
        let failing_router = route(route_services(
            &pool,
            &home,
            Some(Arc::clone(&failing)),
            None,
        ));
        let answer = post(&failing_router, PROVIDER_SESSION).await?;
        assert_divergence(&corpus, &PROVIDER_FAILURE, &answer);
        assert_eq!(
            failing.calls().len(),
            1,
            "one model call for the failed provider"
        );

        // 422: a corrupt transcript record.
        let corrupt = home.transcript("corrupt.jsonl");
        write_corrupt_transcript(&corrupt)?;
        seed_route_session(
            &pool,
            CORRUPT_SESSION,
            22,
            "claude",
            "active",
            Some(&corrupt),
        )
        .await?;
        let answer = post(&router, CORRUPT_SESSION).await?;
        assert_divergence(&corpus, &SOURCE_EXCEPTION, &answer);

        // 422: a source no transcript parser serves. Python's `get_parser` raises
        // "Unsupported transcript source: 'synthetic'".
        let unsupported = home.transcript("unsupported.jsonl");
        write_transcript(&unsupported)?;
        seed_route_session(
            &pool,
            UNSUPPORTED_SESSION,
            23,
            "synthetic",
            "active",
            Some(&unsupported),
        )
        .await?;
        let answer = post(&router, UNSUPPORTED_SESSION).await?;
        assert_divergence(&corpus, &ROUTE_SOURCE_EXCEPTION, &answer);

        // 500: the transcript cannot be inspected. Python's `_summary_source_exists`
        // propagates the PermissionError from `stat`, which the route masks as a 500.
        let locked = home.transcript("locked");
        fs::create_dir(&locked)?;
        let unreadable = locked.join("unreadable.jsonl");
        write_transcript(&unreadable)?;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))?;
        seed_route_session(
            &pool,
            UNREADABLE_SESSION,
            24,
            "claude",
            "active",
            Some(&unreadable),
        )
        .await?;
        let answer = post(&router, UNREADABLE_SESSION).await;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755))?;
        assert_eq!(
            answer?,
            recorded(&corpus, "generate_summary.internal_error", "response")
        );
        assert!(
            idle.calls().is_empty(),
            "no model call before the source is read"
        );

        // 200 twice: a second request while the first is generating joins it.
        let markdown =
            corpus["generate_summary.concurrent_join"]["response"]["body"]["summary_markdown"]
                .as_str()
                .expect("recorded markdown")
                .to_owned();
        let entered = Arc::new(Notify::new());
        let (release, gate) = watch::channel(false);
        let joined = ModelDouble::new(Script::Answer {
            markdown: markdown.clone(),
            entered: Arc::clone(&entered),
            release: gate,
        });
        let join = home.transcript("join.jsonl");
        write_transcript(&join)?;
        seed_route_session(&pool, JOIN_SESSION, 25, "claude", "active", Some(&join)).await?;
        let attached = Arc::new(Notify::new());
        let join_router = route(route_services(
            &pool,
            &home,
            Some(Arc::clone(&joined)),
            Some(Arc::clone(&attached)),
        ));
        // Both waits are bounded so a missing signal fails the test instead of hanging it; the
        // model is released either way so the first request can finish.
        let (first, (model_entered, second, joined_in_flight)) =
            tokio::join!(post(&join_router, JOIN_SESSION), async {
                let model_entered =
                    tokio::time::timeout(Duration::from_secs(10), entered.notified())
                        .await
                        .is_ok();
                let (second, joined_in_flight) =
                    tokio::join!(post(&join_router, JOIN_SESSION), async {
                        let attached =
                            tokio::time::timeout(Duration::from_secs(10), attached.notified())
                                .await
                                .is_ok();
                        let _ = release.send(true);
                        attached
                    });
                (model_entered, second, joined_in_flight)
            });
        assert!(model_entered, "the first request reaches the model");
        assert!(
            joined_in_flight,
            "the second request attaches to the running generation"
        );
        let (first, second) = (first?, second?);
        let hash_of = |answer: &(u16, Value)| answer.1["result"]["source_context_hash"].clone();
        assert_eq!(
            hash_of(&first),
            hash_of(&second),
            "both requests answer the same source hash"
        );
        let corpus_hash = &corpus["generate_summary.concurrent_join"]["response"]["body"]["result"]
            ["source_context_hash"];
        for (mut answer, field) in [(first, "response"), (second, "second_response")] {
            mask_elapsed(&mut answer);
            let hash = &mut answer.1["result"]["source_context_hash"];
            if is_source_hash(hash) {
                *hash = corpus_hash.clone();
            }
            assert_eq!(
                answer,
                recorded(&corpus, "generate_summary.concurrent_join", field)
            );
        }
        let calls = joined.calls();
        assert_eq!(calls.len(), 1, "the joined request shares one generation");
        assert_eq!(
            summary_state(&pool, JOIN_SESSION).await?["summary_markdown"],
            json!(markdown)
        );

        for call in [idle.calls(), failing.calls(), calls].concat() {
            assert_eq!(call.caller, "sessions.summary");
        }
        Ok(())
    })
}

//! The usage ledger and the per-session transcript persist, against the recorded Python
//! cases and against Python itself on the same database.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Duration, SecondsFormat, SubsecRound, Utc};
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::route_family::BoxFut;
use gobby_sessions::transcript_processing::{
    ModelWindows, TranscriptPersist, persist_session_transcript,
};
use gobby_sessions::transcripts::index_sidecar::load_index_sidecar;
use gobby_sessions::transcripts::parser::CliFormat;
use gobby_sessions::usage_ledger::{ReportedRun, TokenEvent, record_batch, upsert_runs};
use serde_json::{Map, Value, json};

#[path = "support/handoff_python.rs"]
mod python;
mod support;

use support::{PROJECT, SESSION, with_fixture, with_session};

const CASES: &str = include_str!("../../../tests/contracts/sessions_3b/cases/jobs.json");

/// One persist by Python. Its window resolver answers from the given table and records what
/// it was asked, and the index sidecar, which belongs to the user's home, is not written.
const PYTHON_PERSIST: &str = r#"
import json
import os
import sys

from gobby.llm import context_windows
from gobby.providers.capabilities.resolve import ContextResolution, ContextSource
from gobby.sessions import transcript_processing
from gobby.sessions.lifecycle import SessionLifecycleManager
from gobby.storage.hub.postgres import PostgresHubDatabase

path, windows = json.loads(sys.argv[1])
asked = set()


class Windows:
    def resolve_context(self, provider, model, *, caller_override=None, route_override=None):
        if route_override:
            return ContextResolution(route_override, ContextSource.ROUTE_OVERRIDE)
        asked.add((provider, model))
        window = windows.get(f"{provider}/{model}")
        source = ContextSource.UNKNOWN if window is None else ContextSource.PROVIDER_MATRIX
        return ContextResolution(window, source)


context_windows._get_capability_resolver = lambda db=None: Windows()
transcript_processing.rebuild_and_persist_index = lambda *args, **kwargs: None
db = PostgresHubDatabase(os.environ["DATABASE_URL"])
try:
    db.open()
    manager = SessionLifecycleManager(db, lambda: None)
    changes = []
    manager.session_manager._notify_session_change = lambda event, _: changes.append(event)
    events = manager._persist_session_transcript(os.environ["SES2_FIXTURE_SESSION"], path)
    answer = {
        "activity_line_changed": "session_activity_line_changed" in changes,
        "token_events": events,
        "asked": sorted(asked),
    }
    print(json.dumps(answer, default=lambda value: value.isoformat()))
finally:
    db.close()
"#;

/// Everything a persist may change. `last_activity` is reduced to whether it moved.
const STATE: &str = "SELECT jsonb_build_object(
    'session', (SELECT jsonb_build_object(
        'model', model, 'context_window', context_window,
        'usage', jsonb_build_array(usage_input_tokens, usage_output_tokens,
            usage_cache_creation_tokens, usage_cache_read_tokens),
        'context', jsonb_build_array(context_used_tokens, context_usage_ratio,
            context_usage_source, context_usage_confidence, context_usage_updated_at IS NULL),
        'last_call', jsonb_build_array(last_prompt_input_tokens,
            last_prompt_uncached_input_tokens, last_prompt_cache_read_tokens,
            last_prompt_cache_creation_tokens, last_completion_output_tokens),
        'counts', jsonb_build_array(message_count, turn_count, tool_call_count),
        'last_assistant_content', last_assistant_content,
        'active', last_activity > '2020-01-01Z') FROM sessions WHERE id = $1),
    'events', (SELECT COALESCE(jsonb_agg(to_jsonb(e) - 'id' - 'created_at' ORDER BY e.id), '[]')
        FROM token_events e WHERE session_id = $1),
    'runs', (SELECT COALESCE(jsonb_agg(to_jsonb(r) - 'cost_amount'
            || jsonb_build_object('cost', trim_scale(cost_amount)::text) ORDER BY run_key), '[]')
        FROM session_reported_usage r WHERE session_id = $1))";

struct Case {
    source: &'static str,
    model: Option<&'static str>,
    context_window: Option<i32>,
    /// Files beside each other in one folder; the first is the transcript.
    files: Vec<(&'static str, String)>,
    /// The resolver's answers, keyed `provider/model`.
    windows: BTreeMap<String, i32>,
}

/// A scripted lookup that records every question.
struct Windows<'a> {
    answers: &'a BTreeMap<String, i32>,
    asked: Mutex<BTreeSet<(String, String)>>,
}

impl ModelWindows for Windows<'_> {
    fn context_window<'a>(&'a self, provider: &'a str, model: &'a str) -> BoxFut<'a, Option<i32>> {
        self.asked
            .lock()
            .unwrap()
            .insert((provider.to_owned(), model.to_owned()));
        Box::pin(async move { self.answers.get(&format!("{provider}/{model}")).copied() })
    }
}

fn lines(records: &[Value]) -> String {
    records.iter().map(|record| format!("{record}\n")).collect()
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn claude_call(id: &str, at: DateTime<Utc>, model: &str, text: &str, usage: Value) -> Value {
    json!({"type": "assistant", "uuid": format!("line-{id}"), "timestamp": stamp(at),
        "message": {"id": id, "role": "assistant", "model": model,
            "content": [{"type": "text", "text": text}], "usage": usage}})
}

/// A repeated call, a placeholder model, an expired call, two cost readings of one run and a
/// subagent file that ends in a torn line.
fn claude(start: DateTime<Utc>) -> Case {
    let minute = |minutes| start + Duration::minutes(minutes);
    let opus = "claude-opus-4-8";
    let first = json!({"input_tokens": 10, "output_tokens": 2, "cache_read_input_tokens": 5,
        "cache_creation_input_tokens": 3,
        "iterations": [{"type": "message"}, {"type": "tool"}, {"type": "message"}]});
    let cost = |cost: f64, duration: i64| {
        json!({"type": "cost-state", "startTime": start.timestamp_millis(), "totalCostUSD": cost,
            "totalDuration": duration, "totalAPIDuration": 40, "modelUsage": {opus: {"n": 1}}})
    };
    let parent = lines(&[
        json!({"type": "user", "uuid": "line-user", "timestamp": stamp(start),
            "message": {"role": "user", "content": "hi"}}),
        claude_call(
            "msg-old",
            start - Duration::days(200),
            opus,
            "Old.",
            json!({"input_tokens": 900, "output_tokens": 90}),
        ),
        claude_call("msg-1", minute(1), opus, "First.", first.clone()),
        claude_call("msg-1", minute(1), opus, "First again.", first),
        cost(0.25, 1_000),
        claude_call(
            "msg-2",
            minute(2),
            "<synthetic>",
            "Second.",
            json!({"input_tokens": 20, "output_tokens": 4}),
        ),
        cost(0.5, 2_000),
    ]);
    let subagent = lines(&[claude_call(
        "sub-1",
        minute(3),
        "claude-haiku-4-5",
        "Sub.",
        json!({"input_tokens": 100, "output_tokens": 10}),
    )]);
    Case {
        source: "claude",
        model: Some(opus),
        context_window: Some(200_000),
        files: vec![
            ("claude.jsonl", parent),
            (
                "claude/subagents/agent-a1.jsonl",
                format!("{subagent}{{\"type\": \"assis"),
            ),
        ],
        windows: BTreeMap::new(),
    }
}

/// The transcript reports the window of every call.
fn codex(start: DateTime<Utc>) -> Case {
    let call = |minutes, input: i64| {
        json!({"timestamp": stamp(start + Duration::minutes(minutes)), "type": "event_msg",
            "payload": {"type": "token_count", "info": {"model_context_window": 258_400,
                "last_token_usage": {"input_tokens": input, "cached_input_tokens": 400,
                    "output_tokens": 10, "reasoning_output_tokens": 2}}}})
    };
    Case {
        source: "codex",
        model: None,
        context_window: None,
        files: vec![(
            "codex.jsonl",
            lines(&[
                json!({"timestamp": stamp(start), "type": "turn_context",
                    "payload": {"model": "gpt-5.5"}}),
                json!({"timestamp": stamp(start), "type": "response_item",
                    "payload": {"type": "message", "role": "assistant",
                        "content": [{"type": "output_text", "text": "Done."}]}}),
                call(1, 1_000),
                call(2, 1_500),
            ]),
        )],
        windows: BTreeMap::new(),
    }
}

/// The second turn reports a lower occupancy, which the same epoch never lowers to.
fn grok(start: DateTime<Utc>) -> Case {
    let turn = |index: i64, occupancy: i64, incomplete: bool| {
        let at = start + Duration::minutes(index);
        json!({"timestamp": at.timestamp(), "method": "_x.ai/session/update", "params": {
            "sessionId": "grok-session",
            "_meta": {"eventId": format!("grok-{index}"), "modelId": "grok-4",
                "agentTimestampMs": at.timestamp_millis(), "totalTokens": occupancy},
            "update": {"sessionUpdate": "turn_completed", "prompt_id": format!("prompt-{index}"),
                "usage": {"inputTokens": 100, "outputTokens": 20, "cachedReadTokens": 30,
                    "cacheCreationTokens": 10, "modelCalls": 3, "costUsdTicks": 12_345_678_901_i64,
                    "apiDurationMs": 1_500, "modelUsage": {"grok-4": {"n": 1}},
                    "usageIsIncomplete": incomplete}}}})
    };
    Case {
        source: "grok",
        model: Some("grok-4"),
        context_window: None,
        files: vec![(
            "grok.jsonl",
            lines(&[turn(1, 900, false), turn(2, 500, true)]),
        )],
        windows: BTreeMap::from([("grok/grok-4".to_owned(), 256_000)]),
    }
}

/// The run total is in the settings file beside the transcript.
fn droid(start: DateTime<Utc>) -> Case {
    Case {
        source: "droid",
        model: Some("claude-sonnet-5-5[1m]"),
        context_window: Some(200_000),
        files: vec![
            (
                "droid.jsonl",
                lines(&[
                    json!({"type": "session_start", "id": "droid-session"}),
                    json!({"type": "message", "id": "droid-1", "timestamp": stamp(start),
                        "message": {"role": "assistant",
                            "content": [{"type": "text", "text": "Done."}]}}),
                ]),
            ),
            (
                "droid.settings.json",
                json!({"assistantActiveTimeMs": 1_234, "tokenUsage": {"factoryCredits": 42.5,
                    "inputTokens": 70, "outputTokens": 7}})
                .to_string(),
            ),
        ],
        windows: BTreeMap::new(),
    }
}

/// No usage at all, and a Claude model whose window only the Claude provider knows.
fn agy(start: DateTime<Utc>) -> Case {
    Case {
        source: "agy",
        model: Some("claude-opus-4-6 (Thinking)"),
        context_window: None,
        files: vec![(
            "agy.jsonl",
            lines(&[
                json!({"step_index": 1, "source": "USER_EXPLICIT", "type": "USER_INPUT",
                    "status": "DONE", "created_at": stamp(start),
                    "content": "<USER_REQUEST>\nhi\n</USER_REQUEST>"}),
                json!({"step_index": 2, "source": "MODEL", "type": "PLANNER_RESPONSE",
                    "status": "DONE", "created_at": stamp(start), "content": "Done."}),
            ]),
        )],
        windows: BTreeMap::from([("claude/claude-opus-4-6".to_owned(), 200_000)]),
    }
}

/// Writes the files and returns the transcript's path.
fn write_files(folder: &Path, case: &Case, modified: DateTime<Utc>) -> Result<PathBuf> {
    for (name, content) in &case.files {
        let path = folder.join(name);
        fs::create_dir_all(path.parent().context("file without a folder")?)?;
        fs::write(&path, content)?;
        fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(SystemTime::from(modified))?;
    }
    Ok(folder.join(case.files[0].0))
}

/// The session before any persist, with rows a persist must replace (a synthetic row and an
/// unkeyed transcript row) and rows it must keep (an expired one and an archived total).
async fn reset(pool: &Pool, case: &Case, path: &Path, start: DateTime<Utc>) -> Result<()> {
    let client = pool.get().await?;
    client
        .batch_execute(
            "DELETE FROM token_events; DELETE FROM token_event_retention_totals;
             DELETE FROM session_reported_usage;",
        )
        .await?;
    client
        .execute(
            "UPDATE sessions SET source = $2, model = $3, context_window = $4, transcript_path = $5,
                 status = 'expired', created_at = $6, last_activity = '2020-01-01Z',
                 usage_input_tokens = 10, usage_output_tokens = 0, usage_cache_creation_tokens = 0,
                 usage_cache_read_tokens = 0, context_used_tokens = NULL,
                 context_usage_ratio = NULL, context_usage_source = NULL,
                 context_usage_confidence = NULL, context_usage_updated_at = NULL,
                 last_prompt_input_tokens = NULL, last_prompt_uncached_input_tokens = NULL,
                 last_prompt_cache_read_tokens = NULL, last_prompt_cache_creation_tokens = NULL,
                 last_completion_output_tokens = NULL, message_count = 0, turn_count = 0,
                 tool_call_count = 0, last_assistant_content = NULL WHERE id = $1",
            &[
                &SESSION,
                &case.source,
                &case.model,
                &case.context_window,
                &path.to_str().context("transcript path is not UTF-8")?,
                &start,
            ],
        )
        .await?;
    client
        .execute(
            "INSERT INTO token_events (session_id, message_id, source, origin, input_tokens, event_at)
             VALUES ($1, 'seed-synthetic', 'seed', 'backfill', 1000, $2::timestamptz),
                    ($1, NULL, 'seed', 'transcript', 1000, $2),
                    ($1, 'seed-expired', 'seed', 'backfill', 7, $2 - INTERVAL '200 days')",
            &[&SESSION, &start],
        )
        .await?;
    client
        .execute(
            "INSERT INTO token_event_retention_totals (session_id, message_key, input_tokens,
                 output_tokens, cache_creation_tokens, cache_read_tokens)
             VALUES ($1, 'seed-archived', 3, 0, 0, 0)",
            &[&SESSION],
        )
        .await?;
    Ok(())
}

async fn state(pool: &Pool) -> Result<Value> {
    Ok(pool
        .get()
        .await?
        .query_one(STATE, &[&SESSION])
        .await?
        .get(0))
}

/// The stored message ids, with each call count.
fn calls(state: &Value) -> Vec<(Option<&str>, Option<i64>)> {
    state["events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|event| event["source"] != "seed")
        .map(|event| (event["message_id"].as_str(), event["api_calls"].as_i64()))
        .collect()
}

async fn persist(pool: &Pool, case: &Case, root: &Path, path: &Path) -> Result<Value> {
    persist_with_index(pool, case, root, path, tempfile::tempdir()?.path()).await
}

async fn persist_with_index(
    pool: &Pool,
    case: &Case,
    root: &Path,
    path: &Path,
    index_cache: &Path,
) -> Result<Value> {
    let windows = Windows {
        answers: &case.windows,
        asked: Mutex::default(),
    };
    let persisted = persist_session_transcript(
        &TranscriptPersist {
            pool,
            transcript_roots: &[root.to_path_buf()],
            index_cache,
            windows: &windows,
            now: Utc::now(),
        },
        SESSION,
        Some(path),
    )
    .await?;
    let asked = windows.asked.into_inner().unwrap();
    Ok(json!({
        "activity_line_changed": persisted.activity_line_changed,
        "token_events": persisted.token_events,
        "asked": asked,
    }))
}

#[test]
fn usage_ledger_interoperates_with_python() -> Result<()> {
    with_fixture("expired", async |pool, url| {
        let start = (Utc::now() - Duration::days(1)).trunc_subsecs(0);
        let cases = [
            claude(start),
            codex(start),
            grok(start),
            droid(start),
            agy(start),
        ];
        // What Python leaves for every provider, checked before any Rust answer.
        let mut recorded = Vec::new();
        for case in cases {
            let folder = tempfile::tempdir()?;
            let root = folder.path().canonicalize()?;
            let path = write_files(&root, &case, start + Duration::hours(1))?;
            let run = || python::run(url, PYTHON_PERSIST, &json!([path, case.windows]));
            reset(&pool, &case, &path, start).await?;
            let answer = run()?;
            let left = state(&pool).await?;
            recorded.push((case, folder, root, path, answer, left));
        }
        let left = |index: usize| &recorded[index].5;
        assert_eq!(
            calls(left(0)),
            [
                (Some("msg-1"), Some(2)),
                (Some("msg-2"), Some(1)),
                (Some("sub-1"), Some(1)),
            ]
        );
        // 10 + 20 + 100 from the transcript, 7 from the expired row and 3 from the archive.
        assert_eq!(left(0)["session"]["usage"][0], 140);
        assert_eq!(left(0)["runs"][0]["cost"], "0.5");
        assert_eq!(left(1)["session"]["context_window"], 258_400);
        assert_eq!(left(2)["runs"][0]["cost"], "1.2345678901");
        assert_eq!(left(2)["session"]["context"][0], 900);
        assert_eq!(left(3)["runs"][0]["cost"], "42.5");
        assert_eq!(calls(left(4)), []);
        assert_eq!(left(4)["session"]["context_window"], 200_000);
        assert_eq!(left(4)["session"]["usage"][0], 10);

        for (case, _folder, root, path, answer, left) in &recorded {
            let source = case.source;
            reset(&pool, case, path, start).await?;
            let ours = persist(&pool, case, root, path).await?;
            assert_eq!(&ours, answer, "{source}: what is announced and asked");
            assert_eq!(&state(&pool).await?, left, "{source}: what is stored");
            // A replay by either side, as after a first start, adds and changes nothing.
            persist(&pool, case, root, path).await?;
            assert_eq!(&state(&pool).await?, left, "{source}: a replay by Rust");
            python::run(url, PYTHON_PERSIST, &json!([path, case.windows]))?;
            assert_eq!(&state(&pool).await?, left, "{source}: a replay by Python");
        }
        Ok(())
    })
}

#[test]
fn persist_reads_only_a_transcript_inside_its_folders() -> Result<()> {
    with_session("expired", async |pool| {
        let start = (Utc::now() - Duration::days(1)).trunc_subsecs(0);
        let case = claude(start);
        let (folder, elsewhere) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let (root, elsewhere) = (
            folder.path().canonicalize()?,
            elsewhere.path().canonicalize()?,
        );
        let path = write_files(&root, &case, start)?;
        let blank = root.join("blank.jsonl");
        fs::write(&blank, " \n")?;
        reset(&pool, &case, &path, start).await?;
        let before = state(&pool).await?;
        for (root, path) in [
            (&elsewhere, &path),
            (&root, &blank),
            (&root, &root.join("missing.jsonl")),
        ] {
            persist(&pool, &case, root, path).await?;
            assert_eq!(state(&pool).await?, before, "{}", path.display());
        }
        persist(&pool, &case, &root, &path).await?;
        assert_eq!(calls(&state(&pool).await?).len(), 3);
        Ok(())
    })
}

#[test]
fn persist_stores_the_index_and_can_do_without_it() -> Result<()> {
    with_session("expired", async |pool| {
        let start = (Utc::now() - Duration::days(1)).trunc_subsecs(0);
        let case = claude(start);
        let (folder, cache) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let root = folder.path().canonicalize()?;
        let path = write_files(&root, &case, start)?;
        let unusable = cache.path().join("file");
        fs::write(&unusable, "")?;

        reset(&pool, &case, &path, start).await?;
        persist_with_index(&pool, &case, &root, &path, &unusable).await?;
        let stored = state(&pool).await?;
        assert!(!calls(&stored).is_empty(), "usage without an index");

        persist_with_index(&pool, &case, &root, &path, cache.path()).await?;
        let session = SESSION.to_string();
        let index = load_index_sidecar(&path, cache.path(), CliFormat::Claude, &session)?;
        assert!(index.is_some(), "a stored index");
        assert_eq!(state(&pool).await?, stored);
        Ok(())
    })
}

fn event(message_id: Option<&str>, event_at: DateTime<Utc>) -> TokenEvent {
    TokenEvent {
        session_id: SESSION,
        project_id: Some(PROJECT),
        message_id: message_id.map(str::to_owned),
        source: "claude".into(),
        origin: "transcript".into(),
        model: Some("anthropic/claude-opus-4-6-20260101".into()),
        input_tokens: 10,
        output_tokens: 2,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        context_window: None,
        event_at,
        metadata: None,
        api_calls: None,
    }
}

async fn record(pool: &Pool, events: &[TokenEvent], cutoff: DateTime<Utc>) -> Result<Vec<bool>> {
    pool.transaction(None, async |tx: &Transaction<'_>| {
        anyhow::Ok(record_batch(tx, events, cutoff).await?)
    })
    .await
}

async fn stored(pool: &Pool, message_id: &str) -> Result<i64> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM token_events WHERE session_id = $1 AND message_id = $2",
            &[&SESSION, &message_id],
        )
        .await?
        .get(0))
}

#[test]
fn usage_ledger_inserts_each_message_once() -> Result<()> {
    with_session("expired", async |pool| {
        let now = Utc::now().trunc_subsecs(0);
        let cutoff = now - Duration::days(180);
        // The recorded event is past the retention, so neither attempt stores it.
        let cases: Value = serde_json::from_str(CASES)?;
        let case = &cases["processing.usage_ledger_dedupe"];
        let expired = event(
            case["request"]["message_id"].as_str(),
            "2026-01-01T00:00:00Z".parse()?,
        );
        for (effect, key) in [(0, "first_insert"), (1, "duplicate_insert")] {
            let flags = record(&pool, std::slice::from_ref(&expired), cutoff).await?;
            assert_eq!(json!(flags), json!([case["effects"][effect][key]]));
        }
        assert_eq!(
            json!(stored(&pool, "synthetic-event").await?),
            case["effects"][2]["rows"]
        );

        pool.get()
            .await?
            .execute(
                "INSERT INTO token_events (session_id, message_id, source, origin, event_at)
                 VALUES ($1, 'live', 'claude', 'live', $2)",
                &[&SESSION, &now],
            )
            .await?;
        let mut counted = event(Some("fresh"), now);
        counted.api_calls = Some(0);
        counted.metadata = Some(json!({"content_type": "text"}));
        let batch = [
            counted,
            event(Some("fresh"), now),
            event(Some("live"), now),
            event(None, now),
            event(None, now),
            event(Some("boundary"), cutoff),
            event(Some("past"), cutoff - Duration::microseconds(1)),
        ];
        assert_eq!(
            record(&pool, &batch, cutoff).await?,
            [true, false, false, true, true, true, false]
        );
        assert_eq!(
            record(&pool, &batch, cutoff).await?,
            [false, false, false, true, true, false, false]
        );
        let rows: Value = pool
            .get()
            .await?
            .query_one(
                "SELECT jsonb_agg(jsonb_build_array(message_id, model_family, api_calls, metadata)
                     ORDER BY id) FROM token_events WHERE origin = 'transcript'",
                &[],
            )
            .await?
            .get(0);
        let family = "claude-opus-4-6";
        assert_eq!(
            rows,
            json!([
                ["fresh", family, 0, {"content_type": "text"}],
                [null, family, null, null],
                [null, family, null, null],
                ["boundary", family, null, null],
                [null, family, null, null],
                [null, family, null, null],
            ])
        );

        // The repeat is the first event of the second statement.
        let mut many: Vec<_> = (0..500)
            .map(|index| event(Some(&format!("many-{index}")), now))
            .collect();
        many.push(event(Some("many-0"), now));
        let flags = record(&pool, &many, cutoff).await?;
        assert_eq!(flags.iter().filter(|inserted| **inserted).count(), 500);
        assert!(!flags[500]);
        assert_eq!(stored(&pool, "many-0").await?, 1);
        Ok(())
    })
}

#[test]
fn reported_runs_keep_the_newest_reading() -> Result<()> {
    with_session("expired", async |pool| {
        let cases: Value = serde_json::from_str(CASES)?;
        let effects = cases["processing.reported_run_timestamp_gate"]["effects"]
            .as_array()
            .context("recorded readings")?;
        ensure!(effects.len() > 2, "too few recorded readings");
        let at = |effect: &Value, key: &str| -> Result<DateTime<Utc>> {
            Ok(effect[key].as_str().context("recorded time")?.parse()?)
        };
        for effect in effects {
            let run = ReportedRun {
                run_key: "synthetic-run".into(),
                source: "claude".into(),
                cost: Some(("usd", effect["incoming_cost"].as_str().unwrap().into())),
                cost_complete: true,
                api_duration_ms: None,
                wall_duration_ms: Some(0),
                started_at: "2026-01-01T00:00:00Z".parse()?,
                observed_at: at(effect, "incoming_at")?,
                model_usage: Map::new(),
            };
            pool.transaction(None, async |tx: &Transaction<'_>| {
                anyhow::Ok(upsert_runs(tx, SESSION, &[run]).await?)
            })
            .await?;
            let stored = pool
                .get()
                .await?
                .query_opt(
                    "SELECT trim_scale(cost_amount)::text, observed_at, api_duration_ms,
                         wall_duration_ms FROM session_reported_usage WHERE session_id = $1",
                    &[&SESSION],
                )
                .await?
                .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)));
            assert_eq!(
                stored,
                Some((
                    effect["stored_cost"].as_str().unwrap().to_owned(),
                    at(effect, "stored_at")?,
                    None::<i64>,
                    Some(0_i64),
                ))
            );
        }
        Ok(())
    })
}

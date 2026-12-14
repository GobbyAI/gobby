//! `gobby_core::tool_results::store`, pinned to Python's `ToolResultStore.save`,
//! `_chunk_content`, the offloader's `_bounded_intent` and the `tool_result_chunks` BM25
//! search.
//!
//! `tests/contracts/gw2/test_gw2_vectors.py` writes `fixtures/gw2/tool_results_rows.json` by
//! saving each case through Python's real `ToolResultStore.save` on the isolated test hub and
//! reading back the row and chunks Python wrote (ids, the project and timestamps left out),
//! and it asserts the committed file is unchanged. The intents are Python's `_bounded_intent`
//! answers, `max_pg_search_query_chars` is Python's `MAX_PG_SEARCH_QUERY_CHARS`, and each
//! search's `ordinals` are the chunks Python's BM25 search returned, best first.
//!
//! The database cases each run on their own harness database on the isolated test hub, with
//! the embedded schema applied. They never skip: an unset `DATABASE_URL` fails the case.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::future::Future;
use std::sync::LazyLock;
use std::time::Duration;

use gobby_core::config::ConfigSource;
use gobby_core::json::{Json, PYTHON, dumps};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::SchemaRunner;
use gobby_core::tool_results::config::OffloadConfig;
use gobby_core::tool_results::envelope::{
    IntentMatch, ResultForm, build_envelope, serialize_success_result,
};
use gobby_core::tool_results::store::{
    Chunk, MAX_INTENT_CHARS, SaveRequest, StoreError, StoredResult, bounded_intent, chunk_content,
    intent_matches, read_config, save,
};
use gobby_test_support::database::start_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::Value;
use tokio_postgres::{Client, NoTls};

const FIXTURE: &str = include_str!("fixtures/gw2/tool_results_rows.json");
const OFFLOAD_FIXTURE: &str = include_str!("fixtures/gw2/offload.json");

static PARSED: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(FIXTURE).expect("tool_results_rows.json parses"));
static OFFLOAD: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(OFFLOAD_FIXTURE).expect("offload.json parses"));

/// How much of each side a failure message shows; stored contents run to hundreds of
/// characters.
const SHOWN_CHARS: usize = 240;

/// The save case the failure test stores, renames under, and refuses without a project.
const FAILURE_CASE: &str = "line_boundaries_and_hard_split";

fn fixture() -> &'static Value {
    &PARSED
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("fixture value lacks string field {key}: {value}"))
}

fn size(value: &Value, key: &str) -> usize {
    let number = value[key]
        .as_u64()
        .unwrap_or_else(|| panic!("fixture value lacks integer field {key}: {value}"));
    usize::try_from(number).expect("fixture integer fits usize")
}

fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key]
        .as_array()
        .unwrap_or_else(|| panic!("fixture value lacks list field {key}"))
}

fn saves() -> &'static [Value] {
    list(fixture(), "saves")
}

fn save_named(name: &str) -> &'static Value {
    saves()
        .iter()
        .find(|case| case["name"] == name)
        .unwrap_or_else(|| panic!("fixture has no save case {name}"))
}

fn request<'a>(case: &'a Value, project_id: &'a str) -> SaveRequest<'a> {
    let req = &case["request"];
    SaveRequest {
        project_id,
        session_id: req["session_id"].as_str(),
        server_name: text(req, "server_name"),
        tool_name: text(req, "tool_name"),
        content: text(req, "content"),
        content_kind: text(req, "content_kind"),
        total_chars: size(req, "total_chars"),
        chunk_chars: size(case, "chunk_chars"),
    }
}

struct Mismatch<T> {
    name: String,
    expected: T,
    actual: T,
}

fn shown(value: &impl Debug) -> String {
    let full = format!("{value:?}");
    match full.char_indices().nth(SHOWN_CHARS) {
        Some((cut, _)) => format!("{}...", &full[..cut]),
        None => full,
    }
}

/// The failing case names, and the first mismatch spelled out for the assertion message.
struct Failures {
    names: Vec<String>,
    first: String,
}

fn failures<T: Debug>(mismatches: Vec<Mismatch<T>>) -> Failures {
    let first = mismatches
        .first()
        .map(|m| {
            format!(
                "{}: expected {}, got {}",
                m.name,
                shown(&m.expected),
                shown(&m.actual)
            )
        })
        .unwrap_or_default();
    Failures {
        names: mismatches.into_iter().map(|m| m.name).collect(),
        first,
    }
}

fn mismatch<T: PartialEq>(name: &str, expected: T, actual: T) -> Option<Mismatch<T>> {
    (actual != expected).then(|| Mismatch {
        name: name.to_string(),
        expected,
        actual,
    })
}

fn debug(error: &impl Debug) -> String {
    format!("{error:?}")
}

/// A fresh harness database with the embedded schema and one project row, then `body` on an
/// async client and a pool to it. The database is dropped afterwards, or best-effort on a
/// panic.
fn on_hub<F, Fut>(body: F)
where
    F: FnOnce(Client, Pool, String) -> Fut,
    Fut: Future<Output = ()>,
{
    let url = database_url_for_tests().unwrap_or_else(|error| {
        panic!("tool_results_store needs the isolated test hub in DATABASE_URL: {error}")
    });
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .unwrap_or_else(|error| panic!("DATABASE_URL is not the isolated test hub: {error}"));
    let run = start_run_database(&guard)
        .unwrap_or_else(|error| panic!("cannot create a harness database: {error}"));
    let project_id = uuid::Uuid::new_v4().to_string();
    {
        let mut setup = postgres::Client::connect(run.url(), postgres::NoTls)
            .unwrap_or_else(|error| panic!("cannot connect to the harness database: {error}"));
        SchemaRunner::new(&mut setup, "public")
            .map(|runner| {
                runner.with_catalog_lock_wait(
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                )
            })
            .and_then(|mut runner| runner.apply())
            .unwrap_or_else(|error| panic!("the embedded schema does not apply: {error}"));
        setup
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                &[&project_id, &"synthetic-store-project"],
            )
            .unwrap_or_else(|error| panic!("cannot insert the project row: {error}"));
    }
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let (client, connection) = tokio_postgres::connect(run.url(), NoTls)
            .await
            .unwrap_or_else(|error| panic!("cannot connect to the harness database: {error}"));
        let driver = tokio::spawn(connection);
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-tool-results-store-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .unwrap_or_else(|error| panic!("cannot build a pool to the harness database: {error}"));
        body(client, pool, project_id).await;
        let _ = driver.await;
    });
    run.teardown()
        .unwrap_or_else(|error| panic!("cannot drop the harness database: {error}"));
}

async fn count(client: &Client, table: &str) -> i64 {
    client
        .query_one(&format!("SELECT count(*) FROM {table}"), &[])
        .await
        .unwrap_or_else(|error| panic!("cannot count {table}: {error}"))
        .get(0)
}

#[derive(Debug, PartialEq)]
struct RowView {
    project_id: String,
    session_id: Option<String>,
    server_name: String,
    tool_name: String,
    content: String,
    content_kind: String,
    total_chars: i64,
    stored_chars: i32,
}

#[derive(Debug, PartialEq)]
struct ChunkRow {
    ordinal: i32,
    start: i32,
    end: i32,
    text: String,
}

#[derive(Debug, PartialEq)]
struct SavedView {
    stored_chars: usize,
    row: Option<RowView>,
    chunks: Vec<ChunkRow>,
}

fn int32(value: &Value, key: &str) -> i32 {
    i32::try_from(size(value, key)).expect("fixture integer fits i32")
}

fn fixture_chunks(case: &Value) -> Vec<ChunkRow> {
    list(case, "chunks")
        .iter()
        .map(|chunk| ChunkRow {
            ordinal: int32(chunk, "ordinal"),
            start: int32(chunk, "start_offset"),
            end: int32(chunk, "end_offset"),
            text: text(chunk, "content").to_string(),
        })
        .collect()
}

fn expected_saved(case: &Value, project_id: &str) -> SavedView {
    let row = &case["row"];
    SavedView {
        stored_chars: size(row, "stored_chars"),
        row: Some(RowView {
            project_id: project_id.to_string(),
            session_id: row["session_id"].as_str().map(str::to_string),
            server_name: text(row, "server_name").to_string(),
            tool_name: text(row, "tool_name").to_string(),
            content: text(row, "content").to_string(),
            content_kind: text(row, "content_kind").to_string(),
            total_chars: row["total_chars"]
                .as_i64()
                .expect("total_chars is an integer"),
            stored_chars: int32(row, "stored_chars"),
        }),
        chunks: fixture_chunks(case),
    }
}

/// What one `save` wrote: the row and chunks under the returned id.
async fn saved_view(
    client: &Client,
    pool: &Pool,
    req: &SaveRequest<'_>,
) -> Result<SavedView, String> {
    let StoredResult {
        result_id,
        stored_chars,
    } = save(pool, req).await.map_err(|error| debug(&error))?;
    let row = client
        .query_opt(
            "SELECT project_id::text, session_id::text, server_name, tool_name, content, \
             content_kind, total_chars, stored_chars FROM tool_results WHERE id::text = $1",
            &[&result_id],
        )
        .await
        .map_err(|error| error.to_string())?
        .map(|row| RowView {
            project_id: row.get(0),
            session_id: row.get(1),
            server_name: row.get(2),
            tool_name: row.get(3),
            content: row.get(4),
            content_kind: row.get(5),
            total_chars: row.get(6),
            stored_chars: row.get(7),
        });
    let chunks = client
        .query(
            "SELECT ordinal, start_offset, end_offset, content FROM tool_result_chunks \
             WHERE result_id::text = $1 ORDER BY ordinal",
            &[&result_id],
        )
        .await
        .map_err(|error| error.to_string())?
        .iter()
        .map(|row| ChunkRow {
            ordinal: row.get(0),
            start: row.get(1),
            end: row.get(2),
            text: row.get(3),
        })
        .collect();
    Ok(SavedView {
        stored_chars,
        row,
        chunks,
    })
}

#[test]
fn save_writes_the_row_and_chunks_python_writes() {
    on_hub(|client, pool, project_id| async move {
        let mut mismatches = Vec::new();
        for case in saves() {
            let actual = saved_view(&client, &pool, &request(case, &project_id)).await;
            let expected = Ok(expected_saved(case, &project_id));
            mismatches.extend(mismatch(text(case, "name"), expected, actual));
        }
        let failures = failures(mismatches);
        assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
    });
}

#[test]
fn chunk_content_splits_like_python() {
    let mismatches = saves()
        .iter()
        .filter_map(|case| {
            let expected: Vec<Chunk> = list(case, "chunks")
                .iter()
                .map(|chunk| Chunk {
                    start: size(chunk, "start_offset"),
                    end: size(chunk, "end_offset"),
                    text: text(chunk, "content").to_string(),
                })
                .collect();
            let actual =
                chunk_content(text(&case["request"], "content"), size(case, "chunk_chars"));
            mismatch(text(case, "name"), expected, actual)
        })
        .collect();
    let failures = failures(mismatches);
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn bounded_intent_equals_python() {
    let mismatches = list(fixture(), "intents")
        .iter()
        .filter_map(|case| {
            let expected = case["output"].as_str().map(str::to_string);
            let actual = bounded_intent(case["input"].as_str());
            mismatch(text(case, "name"), expected, actual)
        })
        .collect();
    let failures = failures(mismatches);
    assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
}

#[test]
fn intent_bound_is_python_max_pg_search_query_chars() {
    assert_eq!(
        MAX_INTENT_CHARS,
        size(fixture(), "max_pg_search_query_chars")
    );
}

/// Inserts a fixture save's row and chunks directly, so the search runs on Python's rows.
async fn seed(client: &Client, project_id: &str, case: &Value) -> String {
    let result_id = uuid::Uuid::new_v4().to_string();
    let row = &case["row"];
    let total_chars = row["total_chars"]
        .as_i64()
        .expect("total_chars is an integer");
    client
        .execute(
            "INSERT INTO tool_results (id, project_id, session_id, server_name, tool_name, \
             content, content_kind, total_chars, stored_chars) VALUES ($1::text::uuid, \
             $2::text::uuid, $3::text::uuid, $4, $5, $6, $7, $8, $9)",
            &[
                &result_id,
                &project_id,
                &row["session_id"].as_str(),
                &text(row, "server_name"),
                &text(row, "tool_name"),
                &text(row, "content"),
                &text(row, "content_kind"),
                &total_chars,
                &int32(row, "stored_chars"),
            ],
        )
        .await
        .unwrap_or_else(|error| panic!("cannot seed the result row: {error}"));
    for chunk in fixture_chunks(case) {
        client
            .execute(
                "INSERT INTO tool_result_chunks (id, result_id, ordinal, start_offset, \
                 end_offset, content) VALUES (gen_random_uuid(), $1::text::uuid, $2, $3, $4, $5)",
                &[
                    &result_id,
                    &chunk.ordinal,
                    &chunk.start,
                    &chunk.end,
                    &chunk.text,
                ],
            )
            .await
            .unwrap_or_else(|error| panic!("cannot seed a chunk row: {error}"));
    }
    result_id
}

/// The matches as chunk rows, and whether their scores are normalized to the best hit:
/// the first is 1.0 and none rises or reaches zero.
#[derive(Debug, PartialEq)]
struct MatchesView {
    chunks: Vec<ChunkRow>,
    normalized: bool,
}

fn matches_view(found: Result<Vec<IntentMatch>, StoreError>) -> Result<MatchesView, String> {
    let found = found.map_err(|error| debug(&error))?;
    let scores: Vec<f64> = found.iter().map(|hit| hit.score).collect();
    let normalized = scores
        .first()
        .is_none_or(|best| (best - 1.0).abs() < f64::EPSILON)
        && scores.windows(2).all(|pair| pair[0] >= pair[1])
        && scores.iter().all(|score| *score > 0.0);
    let chunks = found
        .into_iter()
        .map(|hit| ChunkRow {
            ordinal: i32::try_from(hit.ordinal).expect("ordinal fits i32"),
            start: i32::try_from(hit.start).expect("offset fits i32"),
            end: i32::try_from(hit.end).expect("offset fits i32"),
            text: hit.text,
        })
        .collect();
    Ok(MatchesView { chunks, normalized })
}

fn chunks_at(case: &Value, ordinals: &[usize]) -> Vec<ChunkRow> {
    let mut chunks = fixture_chunks(case);
    ordinals
        .iter()
        .map(|ordinal| {
            let index = chunks
                .iter()
                .position(|chunk| usize::try_from(chunk.ordinal).ok() == Some(*ordinal))
                .unwrap_or_else(|| panic!("fixture has no chunk {ordinal}"));
            chunks.swap_remove(index)
        })
        .collect()
}

#[test]
fn intent_matches_rank_real_bm25_hits_like_python() {
    on_hub(|client, _pool, project_id| async move {
        let search = &fixture()["intent_search"];
        let corpus = save_named(text(search, "result"));
        let corpus_id = seed(&client, &project_id, corpus).await;
        seed(&client, &project_id, save_named(text(search, "decoy"))).await;
        let chunks_before = count(&client, "tool_result_chunks").await;
        let limit = size(search, "limit");

        let mut mismatches = Vec::new();
        let mut best_needle = Vec::new();
        for case in list(search, "searches") {
            let intent = text(case, "intent");
            let ordinals: Vec<usize> = list(case, "ordinals")
                .iter()
                .map(|ordinal| {
                    usize::try_from(ordinal.as_u64().expect("ordinal is an integer"))
                        .expect("ordinal fits usize")
                })
                .collect();
            if intent == "needle" {
                best_needle = ordinals.iter().copied().take(2).collect();
            }
            let expected = Ok(MatchesView {
                chunks: chunks_at(corpus, &ordinals),
                normalized: true,
            });
            let actual = matches_view(intent_matches(&client, &corpus_id, intent, limit).await);
            mismatches.extend(mismatch(intent, expected, actual));
        }
        let limited = matches_view(intent_matches(&client, &corpus_id, "needle", 2).await);
        let expected_limited = Ok(MatchesView {
            chunks: chunks_at(corpus, &best_needle),
            normalized: true,
        });
        mismatches.extend(mismatch("needle at limit 2", expected_limited, limited));
        let none = matches_view(intent_matches(&client, &corpus_id, "needle", 0).await);
        let expected_none = Ok(MatchesView {
            chunks: Vec::new(),
            normalized: true,
        });
        mismatches.extend(mismatch("needle at limit 0", expected_none, none));

        let failures = failures(mismatches);
        assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
        assert_eq!(
            count(&client, "tool_result_chunks").await,
            chunks_before,
            "the hostile intent must bind as data"
        );
    });
}

/// `config_store` rows: four under the prefix, values with quote, semicolon and comment
/// input among them, and four keys outside it. Two of those differ from the prefix only
/// where a `LIKE` pattern would read the prefix's `_` as any one character.
const CONFIG_ROWS: [(&str, &str, bool); 8] = [
    ("tool_result_offload.threshold_chars", "3000", true),
    ("tool_result_offload.enabled", "false", true),
    (
        "tool_result_offload.exempt_tools",
        r#"["x'; DROP TABLE config_store; --", "/* comment */ y"]"#,
        true,
    ),
    (
        "tool_result_offload.k'; DELETE FROM config_store; --",
        "\"quoted\"",
        true,
    ),
    ("tool_result_offload", "true", false),
    ("unrelated.threshold_chars", "1", false),
    ("tool_resultXoffload.x", "1", false),
    ("toolXresult_offload.threshold_chars", "1", false),
];

#[test]
fn read_config_reads_the_prefixed_rows_bound_as_data() {
    on_hub(|client, _pool, _project_id| async move {
        for (key, value, _) in CONFIG_ROWS {
            client
                .execute(
                    "INSERT INTO config_store (key, value) VALUES ($1, $2) \
                     ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                    &[&key, &value],
                )
                .await
                .unwrap_or_else(|error| panic!("cannot seed config_store: {error}"));
        }
        let rows_before = count(&client, "config_store").await;
        let actual = read_config(&client)
            .await
            .map(|mut source| {
                CONFIG_ROWS
                    .iter()
                    .map(|(key, _, _)| (key.to_string(), source.config_value(key)))
                    .collect::<BTreeMap<_, _>>()
            })
            .map_err(|error| debug(&error));
        let expected = Ok(CONFIG_ROWS
            .iter()
            .map(|(key, value, prefixed)| (key.to_string(), prefixed.then(|| value.to_string())))
            .collect::<BTreeMap<_, _>>());
        assert_eq!(actual, expected);
        assert_eq!(
            count(&client, "config_store").await,
            rows_before,
            "config values must bind as data"
        );
    });
}

fn outcome(result: &Result<StoredResult, StoreError>) -> &'static str {
    match result {
        Ok(_) => "stored",
        Err(StoreError::NotYetBound) => "not_yet_bound",
        Err(StoreError::EmptyProject) => "empty_project",
        Err(StoreError::Database(_)) => "database",
    }
}

fn offload_config(name: &str) -> OffloadConfig {
    let values = &OFFLOAD["configs"][name];
    OffloadConfig {
        enabled: values["enabled"].as_bool().expect("enabled is a boolean"),
        threshold_chars: size(values, "threshold_chars"),
        max_envelope_chars: size(values, "max_envelope_chars"),
        preview_chars: size(values, "preview_chars"),
        chunk_chars: size(values, "chunk_chars"),
        max_stored_chars: size(values, "max_stored_chars"),
        intent_match_limit: size(values, "intent_match_limit"),
        retention_days: u32::try_from(size(values, "retention_days")).expect("days fit u32"),
        exempt_tools: list(values, "exempt_tools")
            .iter()
            .map(|pattern| pattern.as_str().expect("pattern is a string").to_string())
            .collect(),
    }
}

/// The envelope the gateway answers after a store failure, for an `offload.json` case.
fn failure_envelope(case: &Value) -> Result<String, String> {
    let input = Json::parse(text(case, "input_json")).map_err(|error| debug(&error))?;
    let form = match text(case, "form") {
        "call_tool_result" => ResultForm::CallToolResult,
        "plain" => ResultForm::Plain,
        other => {
            return Err(format!(
                "fixture form is neither call_tool_result nor plain: {other}"
            ));
        }
    };
    let serialized = serialize_success_result(&input, form).map_err(|error| debug(&error))?;
    let envelope = build_envelope(
        &offload_config(text(case, "config")),
        text(case, "server"),
        text(case, "tool"),
        &serialized,
        size(case, "total_chars"),
        0,
        None,
        None,
    );
    dumps(&envelope, PYTHON).map_err(|error| debug(&error))
}

#[test]
fn store_failures_give_the_python_failure_envelope() {
    on_hub(|client, pool, project_id| async move {
        let case = save_named(FAILURE_CASE);
        let control = outcome(&save(&pool, &request(case, &project_id)).await);
        let empty_project = outcome(&save(&pool, &request(case, "")).await);
        let rows_after_empty_project = count(&client, "tool_results").await;
        client
            .batch_execute("ALTER TABLE tool_result_chunks RENAME TO tool_result_chunks_moved")
            .await
            .unwrap_or_else(|error| panic!("cannot move the chunk table: {error}"));
        let forced = outcome(&save(&pool, &request(case, &project_id)).await);
        let rows_after_forced = count(&client, "tool_results").await;
        assert_eq!(
            (
                control,
                empty_project,
                rows_after_empty_project,
                forced,
                rows_after_forced
            ),
            ("stored", "empty_project", 1, "database", 1),
            "a refused save writes nothing, and a failed chunk insert rolls its row back"
        );

        let mismatches = list(&OFFLOAD, "cases")
            .iter()
            .filter(|case| case["group"] == "store_failure")
            .filter_map(|case| {
                let expected = Ok(text(&case["envelope"], "json").to_string());
                mismatch(text(case, "name"), expected, failure_envelope(case))
            })
            .collect();
        let failures = failures(mismatches);
        assert_eq!(failures.names, Vec::<String>::new(), "{}", failures.first);
    });
}

//! The transcript-processing cycle and its storage against the recorded Python cases
//! (`tests/contracts/sessions_3b/cases/jobs.json`, `processing.*`). The ledger cases
//! `processing.usage_ledger_dedupe` and `processing.reported_run_timestamp_gate` are replayed in
//! `usage_ledger.rs`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Duration, TimeZone, Utc};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::model::SessionRow;
use gobby_sessions::processing::{
    Artifacts, FAILURE_LIMIT, FailureCause, HostError, PageCursor, Pending, ProcessingHost,
    mark_transcript_processed, pending_transcript_sessions, record_processing_failure,
    run_processing_cycle,
};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use serde_json::{Value, json};
use uuid::Uuid;

mod support;

#[path = "support/session_row.rs"]
mod session_row;

use support::{MACHINE, PROJECT, USER, with_session};

const CASES: &str = include_str!("../../../tests/contracts/sessions_3b/cases/jobs.json");
const REMOTE: Uuid = Uuid::from_u128(0x3200_0000_0000_4000_8000_0000_0000_0015);
const ELSEWHERE: Uuid = Uuid::from_u128(0x3200_0000_0000_4000_8000_0000_0000_0016);

fn cases() -> Result<Value> {
    Ok(serde_json::from_str(CASES)?)
}

// ---------------------------------------------------------------------------------------------
// The cycle against recorded collaborators.

/// Python's `_deterministic_summary_failure`, which classifies the error text its collaborator
/// returned. The recorded artifacts are Python's texts, so the double classifies them as Python
/// did and hands the cycle the cause.
fn python_cause(error: &str) -> Option<FailureCause> {
    if error == "Transcript file not found" {
        Some(FailureCause::MissingSource)
    } else if error.starts_with("Unsupported transcript source:") {
        Some(FailureCause::UnsupportedSource)
    } else if error.starts_with("Corrupt transcript record") {
        Some(FailureCause::CorruptSource)
    } else if error.starts_with("Generated session summary was invalid:")
        || error == "Unable to generate a valid session summary"
    {
        Some(FailureCause::InvalidSummary)
    } else {
        None
    }
}

fn strip(reference: &Value) -> String {
    reference
        .as_str()
        .unwrap_or_default()
        .trim_matches('@')
        .to_owned()
}

/// One recorded collaborator call in the double's terms.
fn recorded_call(call: &Value) -> Result<Value> {
    let (args, kwargs) = (&call["args"], &call["kwargs"]);
    Ok(match call["method"].as_str().context("a method")? {
        "get_pending_transcript_sessions" => json!(["pending", kwargs["after"], kwargs["limit"]]),
        "_process_session_transcript" => json!(["stats", strip(&args[0])]),
        "get" => json!(["get", strip(&args[0])]),
        "_generate_artifacts_if_needed" => {
            json!(["artifacts", strip(&args[0]), kwargs["allow_llm"]])
        }
        "mark_transcript_processed" => {
            json!(["mark", strip(&args[0]), kwargs["source_hash"]])
        }
        "record_transcript_processing_failure" => json!([
            "failure",
            strip(&args[0]),
            kwargs["error_code"],
            kwargs["error"]
        ]),
        "backup_transcript" => json!(["backup", args[0]]),
        other => bail!("unrecorded collaborator call {other}"),
    })
}

/// Python's collaborators as one recorded case seeds them. A page of `None` fails its read.
struct Recorded {
    sessions: Vec<(String, Value)>,
    pages: Mutex<VecDeque<Option<Vec<String>>>>,
    calls: Mutex<Vec<Value>>,
}

const SEEDED_AT: (i32, u32, u32, u32) = (2026, 11, 23, 12);

impl Recorded {
    fn new(request: &Value, pages: Vec<Option<Vec<String>>>) -> Result<Self> {
        let sessions = request["sessions"]
            .as_array()
            .context("seeded sessions")?
            .iter()
            .map(|row| {
                let name = row["name"].as_str().context("a session name")?.to_owned();
                Ok((name, row.clone()))
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            sessions,
            pages: Mutex::new(pages.into()),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn index(&self, name: &str) -> usize {
        self.sessions
            .iter()
            .position(|(seeded, _)| seeded == name)
            .expect("a seeded session")
    }

    fn id(&self, name: &str) -> Uuid {
        Uuid::from_u128(0x5800_0000_0000_4000_9000_0000_0000_0000 + self.index(name) as u128)
    }

    fn name(&self, id: Uuid) -> String {
        self.sessions
            .iter()
            .map(|(name, _)| name)
            .find(|name| self.id(name) == id)
            .expect("a seeded id")
            .clone()
    }

    /// Seeded rows were created a minute apart, the first a minute after the hour.
    fn created_at(&self, name: &str) -> DateTime<Utc> {
        let (year, month, day, hour) = SEEDED_AT;
        Utc.with_ymd_and_hms(year, month, day, hour, 0, 0).unwrap()
            + Duration::minutes(self.index(name) as i64 + 1)
    }

    fn spec(&self, name: &str) -> &Value {
        &self.sessions[self.index(name)].1
    }

    /// The page's binding: this machine and project, and the source the session had when paged.
    fn pending_row(&self, name: &str) -> Pending {
        let spec = self.spec(name);
        let source = spec["page_source"]
            .as_str()
            .or_else(|| spec["current"]["source"].as_str())
            .unwrap_or("claude");
        Pending {
            id: self.id(name),
            external_id: name.to_owned(),
            transcript_path: Some(format!("<home>/transcripts/{name}.jsonl")),
            created_at: self.created_at(name),
            machine_id: MACHINE,
            project_id: PROJECT,
            source: source.to_owned(),
        }
    }

    fn call(&self, call: Value) {
        self.calls.lock().expect("call log").push(call);
    }

    fn calls(&self) -> Vec<Value> {
        self.calls.lock().expect("call log").clone()
    }
}

impl ProcessingHost for Recorded {
    fn pending(
        &self,
        after: Option<PageCursor>,
        limit: i64,
    ) -> BoxFut<'_, Result<Vec<Pending>, HostError>> {
        let after = after.map(|cursor| self.name(cursor.id));
        self.call(json!(["pending", after, limit]));
        let page = self
            .pages
            .lock()
            .expect("pages")
            .pop_front()
            .unwrap_or(Some(Vec::new()));
        let page = page.map(|names| names.iter().map(|name| self.pending_row(name)).collect());
        Box::pin(async move { page.ok_or(HostError) })
    }

    fn persist_stats<'a>(&'a self, pending: &'a Pending) -> BoxFut<'a, Result<(), HostError>> {
        let name = self.name(pending.id);
        self.call(json!(["stats", name]));
        let raised = self.spec(&name)["stats"] == "raise";
        Box::pin(async move { if raised { Err(HostError) } else { Ok(()) } })
    }

    fn current(&self, id: Uuid) -> BoxFut<'_, Result<Option<SessionRow>, HostError>> {
        let name = self.name(id);
        self.call(json!(["get", name]));
        let current = &self.spec(&name)["current"];
        let row = (!current.is_null()).then(|| {
            // The reread row keeps the page's binding unless the case moves it.
            let mut row = session_row::row(MACHINE, None, &name);
            row.id = id;
            row.project_id = PROJECT;
            if current["machine"] == "remote" {
                row.machine_id = REMOTE;
            }
            if current["project"] == "elsewhere" {
                row.project_id = ELSEWHERE;
            }
            if let Some(external_id) = current["external_id"].as_str() {
                row.external_id = external_id.to_owned();
            }
            row.transcript_path = Some(
                current["transcript_path"]
                    .as_str()
                    .map_or_else(|| format!("<home>/transcripts/{name}.jsonl"), str::to_owned),
            );
            row.status = current["status"].as_str().map(str::to_owned);
            row.source = current["source"].as_str().unwrap_or("claude").to_owned();
            row.agent_depth = current["agent_depth"].as_i64().map(|depth| depth as i32);
            row.turn_count = current["turn_count"].as_i64().map(|turns| turns as i32);
            row
        });
        Box::pin(async move { Ok(row) })
    }

    fn artifacts<'a>(
        &'a self,
        current: &'a SessionRow,
        allow_model: bool,
    ) -> BoxFut<'a, Result<Artifacts, HostError>> {
        let name = self.name(current.id);
        self.call(json!(["artifacts", name, allow_model]));
        let artifacts = &self.spec(&name)["artifacts"];
        let answer = if artifacts == "raise" {
            Err(HostError)
        } else if artifacts["success"] == true {
            Ok(Artifacts::Valid {
                source_hash: artifacts["source_context_hash"].as_str().map(str::to_owned),
            })
        } else {
            let error = artifacts["generation_error"]
                .as_str()
                .or_else(|| artifacts["error"].as_str())
                .unwrap_or_default()
                .to_owned();
            Ok(Artifacts::Failed {
                cause: python_cause(&error),
                error,
            })
        };
        Box::pin(async move { answer })
    }

    fn mark_processed<'a>(
        &'a self,
        expected: &'a SessionRow,
        source_hash: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, HostError>> {
        let name = self.name(expected.id);
        self.call(json!(["mark", name, source_hash]));
        let marked = self.spec(&name)["marked"] != false;
        Box::pin(async move { Ok(marked) })
    }

    fn record_failure<'a>(
        &'a self,
        expected: &'a SessionRow,
        cause: FailureCause,
        error: &'a str,
    ) -> BoxFut<'a, Result<(), HostError>> {
        let name = self.name(expected.id);
        self.call(json!(["failure", name, cause.code(), error]));
        Box::pin(async { Ok(()) })
    }

    /// Python backs up only a transcript that is a file; a session seeded without one has none.
    fn backup<'a>(&'a self, pending: &'a Pending) -> BoxFut<'a, Result<(), HostError>> {
        let name = self.name(pending.id);
        if self.spec(&name)["transcript"] != false {
            self.call(json!(["backup", pending.external_id]));
        }
        Box::pin(async { Ok(()) })
    }
}

fn page(names: &[&str]) -> Option<Vec<String>> {
    Some(names.iter().map(|name| (*name).to_owned()).collect())
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a test runtime")
        .block_on(future)
}

#[test]
fn processing_cycle_matches_python() -> Result<()> {
    let cases = cases()?;
    for name in [
        "processing.low_turn_fallback",
        "processing.nonhuman_fallback",
    ] {
        let case = &cases[name];
        let request = &case["request"];
        let pages = request["pages"]
            .as_array()
            .context("recorded pages")?
            .iter()
            .map(|names| {
                Some(
                    names
                        .as_array()
                        .map(|names| names.iter().map(strip).collect())
                        .unwrap_or_default(),
                )
            })
            .collect();
        let host = Recorded::new(request, pages)?;
        let limit = request["config"]["transcript_processing_batch_size"]
            .as_i64()
            .context("the recorded batch size")?;
        let mut cursor = None;
        let marked = block_on(run_processing_cycle(&host, &mut cursor, limit))
            .map_err(|_| anyhow!("{name}: the cycle failed"))?;

        let body = &case["response"]["body"];
        let calls = body["calls"]
            .as_array()
            .context("recorded calls")?
            .iter()
            .map(recorded_call)
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(host.calls(), calls, "{name}");
        assert_eq!(json!(marked), body["processed"], "{name}");
        let cursor = cursor.with_context(|| format!("{name}: no cursor"))?;
        assert_eq!(
            json!([cursor.created_at.to_rfc3339(), host.name(cursor.id)]),
            json!([body["cursor"][0], strip(&body["cursor"][1])]),
            "{name}"
        );
    }
    Ok(())
}

/// The recorded seeding with every outcome Python's cycle has; each run pages the named rows.
fn outcome_host(pages: Vec<Option<Vec<String>>>) -> Result<Recorded> {
    let cases = cases()?;
    Recorded::new(&cases["processing.low_turn_fallback"]["request"], pages)
}

#[test]
fn processing_cycle_follows_python_for_each_outcome() -> Result<()> {
    const HASH: &str = "synthetic-hash";
    let expected: [(&str, u64, Value); 6] = [
        (
            "synthetic-proc-success",
            1,
            json!([
                ["stats", "synthetic-proc-success"],
                ["get", "synthetic-proc-success"],
                ["artifacts", "synthetic-proc-success", true],
                ["mark", "synthetic-proc-success", HASH],
                ["backup", "synthetic-proc-success"]
            ]),
        ),
        (
            "synthetic-proc-unmarked",
            0,
            json!([
                ["stats", "synthetic-proc-unmarked"],
                ["get", "synthetic-proc-unmarked"],
                ["artifacts", "synthetic-proc-unmarked", true],
                ["mark", "synthetic-proc-unmarked", HASH],
                ["backup", "synthetic-proc-unmarked"]
            ]),
        ),
        (
            "synthetic-proc-child",
            0,
            json!([
                ["stats", "synthetic-proc-child"],
                ["get", "synthetic-proc-child"],
                ["artifacts", "synthetic-proc-child", false],
                [
                    "failure",
                    "synthetic-proc-child",
                    "invalid_summary",
                    "Unable to generate a valid session summary"
                ],
                ["backup", "synthetic-proc-child"]
            ]),
        ),
        // Failed stats still read the row; a row no longer expired is left, unbacked.
        (
            "synthetic-proc-revived",
            0,
            json!([
                ["stats", "synthetic-proc-revived"],
                ["get", "synthetic-proc-revived"]
            ]),
        ),
        (
            "synthetic-proc-vanished",
            0,
            json!([
                ["stats", "synthetic-proc-vanished"],
                ["get", "synthetic-proc-vanished"]
            ]),
        ),
        // A failing summary step ends that session's attempt before the backup.
        (
            "synthetic-proc-raising",
            0,
            json!([
                ["stats", "synthetic-proc-raising"],
                ["get", "synthetic-proc-raising"],
                ["artifacts", "synthetic-proc-raising", true]
            ]),
        ),
    ];
    for (name, marked_count, session_calls) in expected {
        let host = outcome_host(vec![page(&[name])])?;
        let mut cursor = None;
        let marked = block_on(run_processing_cycle(&host, &mut cursor, 10))
            .map_err(|_| anyhow!("{name}: the cycle failed"))?;
        let mut calls = vec![json!(["pending", null, 10])];
        calls.extend(session_calls.as_array().cloned().unwrap_or_default());
        assert_eq!(host.calls(), calls, "{name}");
        assert_eq!(marked, marked_count, "{name}");
        assert_eq!(
            cursor.map(|cursor| host.name(cursor.id)),
            Some(name.to_owned()),
            "{name}"
        );
    }

    // One page goes on past a skipped and a failing session, and the cursor passes them all.
    let host = outcome_host(vec![page(&[
        "synthetic-proc-revived",
        "synthetic-proc-raising",
        "synthetic-proc-success",
    ])])?;
    let mut cursor = None;
    let marked = block_on(run_processing_cycle(&host, &mut cursor, 3))
        .map_err(|_| anyhow!("the mixed page failed"))?;
    assert_eq!(marked, 1);
    assert_eq!(host.calls()[0], json!(["pending", null, 3]));
    assert_eq!(
        host.calls().last(),
        Some(&json!(["backup", "synthetic-proc-success"]))
    );
    assert_eq!(
        cursor.map(|cursor| host.name(cursor.id)),
        Some("synthetic-proc-success".to_owned())
    );

    // An empty page after a cursor wraps once to the start.
    let host = outcome_host(vec![page(&[]), page(&["synthetic-proc-success"])])?;
    let mut cursor = Some(host.pending_row("synthetic-proc-child").cursor());
    let marked = block_on(run_processing_cycle(&host, &mut cursor, 10))
        .map_err(|_| anyhow!("the wrapping cycle failed"))?;
    assert_eq!(marked, 1);
    assert_eq!(
        host.calls()[..2],
        [
            json!(["pending", "synthetic-proc-child", 10]),
            json!(["pending", null, 10])
        ]
    );
    assert_eq!(
        cursor.map(|cursor| host.name(cursor.id)),
        Some("synthetic-proc-success".to_owned())
    );

    // An empty page from the start does not wrap, and leaves no cursor.
    let host = outcome_host(vec![page(&[])])?;
    let mut cursor = None;
    let marked = block_on(run_processing_cycle(&host, &mut cursor, 10))
        .map_err(|_| anyhow!("the empty cycle failed"))?;
    assert_eq!((marked, cursor), (0, None));
    assert_eq!(host.calls(), vec![json!(["pending", null, 10])]);

    // A failed page read fails the cycle and keeps the cursor.
    let host = outcome_host(vec![None])?;
    let kept = Some(host.pending_row("synthetic-proc-child").cursor());
    let mut cursor = kept;
    let failed = block_on(run_processing_cycle(&host, &mut cursor, 10));
    assert_eq!(failed, Err(HostError));
    assert_eq!(cursor, kept);
    assert_eq!(
        host.calls(),
        vec![json!(["pending", "synthetic-proc-child", 10])]
    );
    Ok(())
}

/// A row whose machine, project, source, external id or transcript path changed between the
/// page and the reread gets no summary, mark, failure or backup; the cursor still passes it.
#[test]
fn processing_cycle_refuses_a_row_moved_after_the_page() -> Result<()> {
    // Each moved row changes one bound field after the page; the last row is the control.
    let changes = [
        ("moved-machine", "machine", "remote"),
        ("moved-project", "project", "elsewhere"),
        ("moved-source", "source", "codex"),
        ("moved-external", "external_id", "other"),
        (
            "moved-path",
            "transcript_path",
            "<home>/transcripts/other.jsonl",
        ),
        ("unmoved", "status", "expired"),
    ];
    let sessions: Vec<Value> = changes
        .iter()
        .map(|(name, key, value)| {
            let mut current = json!({"status": "expired", "turn_count": 5});
            current[*key] = json!(value);
            let artifacts = json!({"success": true, "source_context_hash": "moved-hash"});
            json!({"name": name, "current": current, "artifacts": artifacts})
        })
        .collect();
    let mut request = json!({ "sessions": sessions });
    // The page saw the source the reread row no longer has.
    request["sessions"][2]["page_source"] = json!("claude");
    for (name, _, _) in &changes[..5] {
        let name = *name;
        let host = Recorded::new(&request, vec![page(&[name])])?;
        let mut cursor = None;
        let marked = block_on(run_processing_cycle(&host, &mut cursor, 10))
            .map_err(|_| anyhow!("{name}: the cycle failed"))?;
        assert_eq!(
            host.calls(),
            vec![
                json!(["pending", null, 10]),
                json!(["stats", name]),
                json!(["get", name])
            ],
            "{name}"
        );
        assert_eq!(marked, 0, "{name}");
        assert_eq!(
            cursor.map(|cursor| host.name(cursor.id)),
            Some(name.to_owned()),
            "{name}"
        );
    }

    // The control keeps its binding and is processed in full.
    let host = Recorded::new(&request, vec![page(&["unmoved"])])?;
    let mut cursor = None;
    let marked = block_on(run_processing_cycle(&host, &mut cursor, 10))
        .map_err(|_| anyhow!("unmoved: the cycle failed"))?;
    assert_eq!(
        host.calls(),
        vec![
            json!(["pending", null, 10]),
            json!(["stats", "unmoved"]),
            json!(["get", "unmoved"]),
            json!(["artifacts", "unmoved", true]),
            json!(["mark", "unmoved", "moved-hash"]),
            json!(["backup", "unmoved"])
        ]
    );
    assert_eq!(marked, 1);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The page and mark storage against the hub.

type Names = BTreeMap<String, Uuid>;

/// Adds the second machine and the second project.
async fn seed_elsewhere(pool: &Pool) -> Result<()> {
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO machines (id, hostname, owner_user_id)
             VALUES ($1, 'processing-remote', $2) ON CONFLICT DO NOTHING",
            &[&REMOTE, &USER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'processing-elsewhere')
             ON CONFLICT DO NOTHING",
            &[&ELSEWHERE],
        )
        .await?;
    Ok(())
}

/// Seeds recorded rows. Creation ages count back from now, a minute apart by default.
async fn seed(pool: &Pool, rows: &[Value]) -> Result<Names> {
    seed_elsewhere(pool).await?;
    let client = pool.get().await?;
    let mut names = Names::new();
    for (index, row) in rows.iter().enumerate() {
        let name = row["name"].as_str().context("a session name")?;
        let id = Uuid::new_v4();
        let machine = if row["machine"] == "remote" {
            REMOTE
        } else {
            MACHINE
        };
        let seq = 900 + i32::try_from(index)?;
        let age = row["created_minutes_ago"].as_f64().unwrap_or(index as f64);
        let failures = row["transcript_processing_failure_count"]
            .as_i64()
            .map_or(0, |count| count as i32);
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, project_id, status, source,
                     seq_num, transcript_path, transcript_processed,
                     transcript_processing_failure_count, created_at)
                 VALUES ($1, $2, $3, $4, $5, 'claude', $6, $7, $8, $9,
                     now() - $10::float8 * interval '1 minute')",
                &[
                    &id,
                    &name,
                    &machine,
                    &PROJECT,
                    &row["status"].as_str(),
                    &seq,
                    &row["transcript_path"].as_str(),
                    &row["transcript_processed"].as_bool().unwrap_or(false),
                    &failures,
                    &age,
                ],
            )
            .await?;
        names.insert(name.to_owned(), id);
    }
    Ok(names)
}

async fn row(pool: &Pool, id: Uuid) -> Result<SessionRow> {
    let rows = pool
        .transaction(
            None,
            async |tx| -> Result<Vec<SessionRow>, TransactionError> {
                session_rows(tx, SessionSelector::SessionIds(&[id]), RowLock::None).await
            },
        )
        .await?;
    rows.into_iter()
        .next()
        .ok_or_else(|| anyhow!("session {id} is seeded"))
}

/// The whole stored row, to compare before and after.
async fn snapshot(pool: &Pool, id: Uuid) -> Result<Value> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT to_jsonb(sessions) FROM sessions WHERE id = $1",
            &[&id],
        )
        .await?;
    Ok(row.get(0))
}

fn named(names: &Names, page: &[Pending]) -> Vec<String> {
    page.iter()
        .map(|pending| {
            names
                .iter()
                .find(|(_, id)| **id == pending.id)
                .map_or_else(|| pending.id.to_string(), |(name, _)| name.clone())
        })
        .collect()
}

async fn pending_names(pool: &Pool, names: &Names) -> Result<Vec<String>> {
    Ok(named(
        names,
        &pending_transcript_sessions(pool, MACHINE, None, 10).await?,
    ))
}

#[test]
fn processing_page_matches_python() -> Result<()> {
    let cases = cases()?;
    let case = &cases["processing.ascending_page_order"];
    let request = &case["request"];
    with_session("active", async |pool| {
        let rows = request["sessions"].as_array().context("seeded rows")?;
        let names = seed(&pool, rows).await?;
        let mut pages = Vec::new();
        let mut previous: Option<PageCursor> = None;
        for query in request["queries"].as_array().context("queries")? {
            let after = if query["after"] == "previous" {
                previous
            } else {
                None
            };
            let limit = query["limit"].as_i64().context("a limit")?;
            let page = pending_transcript_sessions(&pool, MACHINE, after, limit).await?;
            if let Some(last) = page.last() {
                previous = Some(last.cursor());
            }
            pages.push(named(&names, &page));
        }
        assert_eq!(json!(pages), case["response"]["body"]["pages"]);
        assert_eq!(json!(pages), case["effects"]);
        Ok(())
    })
}

#[test]
fn processing_storage_matches_python() -> Result<()> {
    let cases = cases()?;
    let rows = json!([
        {"name": "synthetic-local", "status": "expired", "transcript_path": "original.jsonl",
         "created_minutes_ago": 60},
        {"name": "synthetic-remote", "status": "expired", "machine": "remote"},
        {"name": "synthetic-unassigned", "status": "active"},
        {"name": "synthetic-retry", "status": "expired", "created_minutes_ago": 10}
    ]);
    with_session("active", async |pool| {
        let names = seed(&pool, rows.as_array().context("rows")?).await?;
        let id = |name: &str| names[name];
        let remote_before = snapshot(&pool, id("synthetic-remote")).await?;
        let unassigned_before = snapshot(&pool, id("synthetic-unassigned")).await?;

        // `processing.unassigned_unchanged`: the catalog refuses a session without a machine.
        let refused = pool
            .get()
            .await?
            .execute(
                "UPDATE sessions SET machine_id = NULL WHERE id = $1",
                &[&id("synthetic-unassigned")],
            )
            .await
            .err()
            .and_then(|error| error.code().map(|code| code.code().to_owned()));
        let case = &cases["processing.unassigned_unchanged"];
        assert_eq!(json!({"sqlstate": refused}), case["response"]["body"]);
        assert_eq!(
            snapshot(&pool, id("synthetic-unassigned")).await?,
            unassigned_before
        );

        // `processing.remote_unchanged`: the page holds this machine's rows only.
        let case = &cases["processing.remote_unchanged"];
        let selected = pending_names(&pool, &names).await?;
        assert_eq!(json!({"selected": selected}), case["response"]["body"]);
        assert_eq!(
            snapshot(&pool, id("synthetic-remote")).await?,
            remote_before
        );

        // `processing.stale_source_refusal`: a replaced transcript refuses the mark.
        let local = id("synthetic-local");
        let stale = row(&pool, local).await?;
        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET transcript_path = 'replacement.jsonl' WHERE id = $1",
                &[&local],
            )
            .await?;
        let current = row(&pool, local).await?;
        let before = snapshot(&pool, local).await?;
        let marked = mark_transcript_processed(&pool, &stale, None).await?;
        let case = &cases["processing.stale_source_refusal"];
        assert_eq!(json!({"marked": marked}), case["response"]["body"]);
        assert_eq!(
            snapshot(&pool, local).await?,
            before,
            "the row is unchanged"
        );

        // `processing.failure_limit_three`: three invalid summaries leave the page.
        let mut failures = Vec::new();
        for _ in 0..3 {
            record_processing_failure(
                &pool,
                &current,
                FailureCause::InvalidSummary,
                "Synthetic invalid summary",
            )
            .await?;
            let count = row(&pool, local).await?.transcript_processing_failure_count;
            let eligible = pending_names(&pool, &names)
                .await?
                .contains(&"synthetic-local".to_owned());
            failures.push(json!({"failure_count": count, "eligible": eligible}));
        }
        let case = &cases["processing.failure_limit_three"];
        assert_eq!(json!(failures), case["effects"]);
        assert_eq!(failures.last(), Some(&case["response"]["body"]));

        // `processing.retry_without_duplicate_events`: a retried session still marks against
        // the row it read before the failure. Its token events are in `usage_ledger.rs`.
        let retrying = id("synthetic-retry");
        let retry_session = row(&pool, retrying).await?;
        record_processing_failure(
            &pool,
            &retry_session,
            FailureCause::InvalidSummary,
            "Synthetic first attempt failure",
        )
        .await?;
        let retry_eligible = pending_names(&pool, &names)
            .await?
            .contains(&"synthetic-retry".to_owned());
        let marked = mark_transcript_processed(&pool, &retry_session, None).await?;
        let after = row(&pool, retrying).await?;
        let case = &cases["processing.retry_without_duplicate_events"];
        assert_eq!(
            json!({"retry_eligible": retry_eligible}),
            case["effects"][0]
        );
        assert_eq!(
            json!({"marked": marked, "transcript_processed": after.transcript_processed}),
            case["response"]["body"]
        );
        assert_eq!(
            json!({"failure_count": after.transcript_processing_failure_count}),
            case["effects"][4]
        );
        Ok(())
    })
}

#[test]
fn processing_retries_guard_source_and_owner() -> Result<()> {
    with_session("active", async |pool| {
        let rows = json!([
            {"name": "guard-moved-project", "status": "expired", "transcript_path": "a.jsonl"},
            {"name": "guard-moved-machine", "status": "expired", "transcript_path": "b.jsonl"},
            {"name": "guard-hash", "status": "expired", "transcript_path": "c.jsonl"},
            {"name": "guard-revived", "status": "expired", "transcript_path": "d.jsonl"},
            {"name": "guard-missing", "status": "expired", "transcript_path": "e.jsonl"},
            {"name": "guard-processed", "status": "expired", "transcript_path": "f.jsonl"},
            {"name": "guard-long-error", "status": "expired", "transcript_path": "g.jsonl"}
        ]);
        let names = seed(&pool, rows.as_array().context("rows")?).await?;
        let id = |name: &str| names[name];
        let client = pool.get().await?;

        // A row that moved to another project or machine since it was read takes neither the
        // mark nor a failure.
        for (name, column, value) in [
            ("guard-moved-project", "project_id", ELSEWHERE),
            ("guard-moved-machine", "machine_id", REMOTE),
        ] {
            let expected = row(&pool, id(name)).await?;
            client
                .execute(
                    &format!("UPDATE sessions SET {column} = $2 WHERE id = $1"),
                    &[&id(name), &value],
                )
                .await?;
            let before = snapshot(&pool, id(name)).await?;
            assert!(
                !record_processing_failure(&pool, &expected, FailureCause::CorruptSource, "x")
                    .await?,
                "{name}: failure"
            );
            assert!(
                !mark_transcript_processed(&pool, &expected, None).await?,
                "{name}: mark"
            );
            assert_eq!(snapshot(&pool, id(name)).await?, before, "{name}");
        }

        // The mark expects the summary hash it generated.
        let expected = row(&pool, id("guard-hash")).await?;
        client
            .execute(
                "UPDATE sessions SET summary_source_context_hash = 'stored' WHERE id = $1",
                &[&id("guard-hash")],
            )
            .await?;
        assert!(!mark_transcript_processed(&pool, &expected, Some("generated")).await?);
        assert!(mark_transcript_processed(&pool, &expected, Some("stored")).await?);
        assert_eq!(
            row(&pool, id("guard-hash")).await?.transcript_processed,
            Some(true)
        );

        // A row no longer expired takes neither.
        let expected = row(&pool, id("guard-revived")).await?;
        client
            .execute(
                "UPDATE sessions SET status = 'active' WHERE id = $1",
                &[&id("guard-revived")],
            )
            .await?;
        let before = snapshot(&pool, id("guard-revived")).await?;
        assert!(!mark_transcript_processed(&pool, &expected, None).await?);
        assert!(
            !record_processing_failure(&pool, &expected, FailureCause::InvalidSummary, "x").await?
        );
        assert_eq!(snapshot(&pool, id("guard-revived")).await?, before);

        // A missing source spends every attempt at once.
        let expected = row(&pool, id("guard-missing")).await?;
        assert!(
            record_processing_failure(
                &pool,
                &expected,
                FailureCause::MissingSource,
                "Transcript file not found"
            )
            .await?
        );
        let stored = row(&pool, id("guard-missing")).await?;
        assert_eq!(stored.transcript_processing_failure_count, FAILURE_LIMIT);
        assert_eq!(
            stored.transcript_processing_last_error_code.as_deref(),
            Some("missing_source")
        );
        assert!(stored.transcript_processing_last_failed_at.is_some());

        // A processed transcript takes no failure.
        let expected = row(&pool, id("guard-processed")).await?;
        assert!(mark_transcript_processed(&pool, &expected, None).await?);
        let processed = row(&pool, id("guard-processed")).await?;
        assert!(
            !record_processing_failure(&pool, &processed, FailureCause::InvalidSummary, "x")
                .await?
        );
        assert_eq!(
            row(&pool, id("guard-processed"))
                .await?
                .transcript_processing_failure_count,
            0
        );

        // The stored error keeps its first 2000 characters, as Python's does.
        let expected = row(&pool, id("guard-long-error")).await?;
        let long = "e".repeat(2500);
        assert!(
            record_processing_failure(&pool, &expected, FailureCause::InvalidSummary, &long)
                .await?
        );
        let stored = row(&pool, id("guard-long-error")).await?;
        assert_eq!(stored.transcript_processing_failure_count, 1);
        assert_eq!(
            stored
                .transcript_processing_last_error
                .map(|error| error.chars().count()),
            Some(2000)
        );
        Ok(())
    })
}

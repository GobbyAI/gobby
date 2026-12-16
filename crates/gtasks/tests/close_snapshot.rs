//! Native closure snapshot parity with Python's recorded `ClosureSnapshot` (tasks-family
//! 3.7.7; D41's captured inputs). Every recorded `task_close` vector in
//! `crates/gworkflows/tests/fixtures/closure_capture` is replayed into its own database from
//! its v3 case seeds (`tests/contracts/v3/<case>.json`), and the native capture must equal the
//! recorded snapshot, agent body and ordered effective rule rows that Python's
//! `prepare_closure` (`src/gobby/tasks/closure_snapshot.py:138-269`) handed its evaluator.
//!
//! Git-derived caller facts enter as Python's `facts=` argument does; their derivation is a
//! separate surface. `task_land` vectors belong to landing and are not replayed here.
//!
//! Seed replay: the case project, the principal session (external id `<case>/<label>`, its
//! recorded id and machine) with its `_agent_type`, the family's startup agent definitions
//! from `tests/contracts/v3/manifest.json`, the recorded rule rows, the case SQL, and each
//! recorded attestation where the case recorded one through `record_attestation`. The closing
//! task's `updated_at` is then set to its recorded value, which that tool call rewrote.
//! A session caller's `definition_hash` digests the stored definition row
//! (`agent_resolver.py:41-43`); the recorder stored the installer's form of each row, so the
//! expected hash is recomputed over the row this replay stores. Every other field is compared
//! verbatim.

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_tasks::close::{CloseRequest, PreparedClosure, prepare_closure};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio_postgres::Client;

use support::with_database_url;

const WRITE_APP: &str = "gobby-gdaemon-task-close-snapshot-test";
const WRITE_TOKEN: &str = "task-close-snapshot-test";
/// Used only where the recording has no session or machine.
const FALLBACK_SESSION: &str = "60000000-0000-0000-0000-000000000001";
const FALLBACK_MACHINE: &str = "60000000-0000-0000-0000-000000000002";
/// Facts `_evaluate_close` derives before the snapshot (`_lifecycle_close.py:182-196`), plus
/// the intent Python's caller may set; everything else in `facts` is captured.
const CALLER_FACTS: [&str; 13] = [
    "closure_intent",
    "superseded_by",
    "repository_available",
    "commit_shas",
    "candidate_commit_sha",
    "candidate_covers_linked_commits",
    "attribution_complete",
    "task_files_clean",
    "dirty_checkouts",
    "unavailable_checkouts",
    "integration_ancestry",
    "candidate_paths",
    "candidate_paths_available",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read_json(path: &Path) -> Result<Value> {
    let text = fs::read_to_string(path).with_context(|| path.display().to_string())?;
    Ok(serde_json::from_str(&text)?)
}

/// The recorded `task_close` vectors, by case id.
fn close_vectors() -> Result<Vec<Value>> {
    let dir = repo_root().join("crates/gworkflows/tests/fixtures/closure_capture");
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()?;
    paths.sort();
    let mut vectors = Vec::new();
    for path in paths {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if !name.starts_with("closure_") || !name.ends_with(".json") {
            continue;
        }
        let vector = read_json(&path)?;
        if vector["snapshot"]["event"] == "task_close" {
            vectors.push(vector);
        }
    }
    Ok(vectors)
}

fn vector(case_id: &str) -> Result<Value> {
    read_json(
        &repo_root()
            .join("crates/gworkflows/tests/fixtures/closure_capture")
            .join(format!("{case_id}.json")),
    )
}

/// Python's `json.dumps(value, sort_keys=True, separators=(",", ":"))`.
fn python_compact(value: &Value) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let ordered: BTreeMap<&String, Value> = map
                    .iter()
                    .map(|(key, value)| (key, sorted(value)))
                    .collect();
                Value::Object(ordered.into_iter().map(|(k, v)| (k.clone(), v)).collect())
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    let text = serde_json::to_string(&sorted(value)).unwrap_or_default();
    // ensure_ascii: escape every non-ASCII scalar as Python does.
    text.chars()
        .flat_map(|ch| {
            if ch.is_ascii() {
                vec![ch.to_string()]
            } else {
                let mut units = [0u16; 2];
                ch.encode_utf16(&mut units)
                    .iter()
                    .map(|unit| format!("\\u{unit:04x}"))
                    .collect()
            }
        })
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// One vector's replay inputs, read from its case and the manifest.
struct Replay {
    case_id: String,
    vector: Value,
    sql: String,
    principal_label: String,
    principal_agent: String,
    records_attestation: bool,
    prospective: bool,
    agents: Vec<(String, Value)>,
}

impl Replay {
    fn load(vector: Value, manifest: &Value) -> Result<Self> {
        let case_id = vector["case_id"].as_str().context("case_id")?.to_owned();
        let v3 = repo_root().join("tests/contracts/v3");
        let case = read_json(&v3.join(format!("{case_id}.json")))?;
        let mut sql = String::new();
        let mut principal = None;
        let mut records_attestation = false;
        for step in case["seed"].as_array().context("seed steps")? {
            let Some((kind, body)) = step.as_object().and_then(|step| step.iter().next()) else {
                bail!("{case_id}: empty seed step");
            };
            match kind.as_str() {
                "project" if body == &json!({}) => {}
                "principal" if body["kind"] == "session" && body.get("project").is_none() => {
                    principal = Some((
                        body["label"].as_str().context("label")?.to_owned(),
                        body["agent"].as_str().context("agent")?.to_owned(),
                    ));
                }
                "sql" => {
                    let file = body.as_str().context("sql file")?;
                    sql = fs::read_to_string(v3.join("seeds").join(file))?;
                }
                "http" if body["path"] == "/api/mcp/gobby-tasks/tools/record_attestation" => {
                    records_attestation = true;
                }
                // Repository state only feeds caller facts, which the vector supplies.
                "git" | "dirty" => {}
                _ => bail!("{case_id}: seed step {kind} {body} has no replay here"),
            }
        }
        let (principal_label, principal_agent) =
            principal.with_context(|| format!("{case_id}: no session principal"))?;
        let family = case["family"].as_str().context("family")?;
        let agents = manifest["startup"][family]["definitions"]["agents"]
            .as_array()
            .context("startup agents")?
            .iter()
            .map(|agent| {
                Ok((
                    agent["name"].as_str().context("agent name")?.to_owned(),
                    agent["definition"].clone(),
                ))
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            case_id,
            sql,
            principal_label,
            principal_agent,
            records_attestation,
            prospective: case["invocation"]["arguments"].get("commit_sha").is_some(),
            agents,
            vector,
        })
    }

    fn snapshot(&self) -> &Value {
        &self.vector["snapshot"]
    }

    fn caller(&self) -> &Value {
        &self.snapshot()["caller"]
    }

    fn session_id(&self) -> &str {
        self.caller()["session_id"]
            .as_str()
            .unwrap_or(FALLBACK_SESSION)
    }

    fn task_id(&self) -> &str {
        self.snapshot()["task"]["id"].as_str().unwrap_or_default()
    }

    async fn seed(&self, client: &Client) -> Result<()> {
        let project = self.snapshot()["task"]["project_id"]
            .as_str()
            .context("project")?;
        let machine = self.caller()["machine_id"]
            .as_str()
            .unwrap_or(FALLBACK_MACHINE);
        let external_id = format!("{}/{}", self.case_id, self.principal_label);
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                &[&project, &self.case_id],
            )
            .await?;
        client
            .execute(
                "WITH owner AS (
                    INSERT INTO users (id, email, name, password_hash)
                    VALUES (gen_random_uuid(), 'close-snapshot@example.invalid', 'snapshot',
                            'unused')
                    RETURNING id
                 )
                 INSERT INTO machines (id, owner_user_id)
                 SELECT $1::text::uuid, id FROM owner",
                &[&machine],
            )
            .await?;
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
                 VALUES ($1::text::uuid, $2, $3::text::uuid, 'claude', $4::text::uuid, 1)",
                &[&self.session_id(), &external_id, &machine, &project],
            )
            .await?;
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables)
                 VALUES ($1::text::uuid, $2)",
                &[
                    &self.session_id(),
                    &json!({"_agent_type": self.principal_agent}),
                ],
            )
            .await?;
        for (name, definition) in &self.agents {
            client
                .execute(
                    "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
                     VALUES (gen_random_uuid(), $1, TRUE, $2, 'installed')",
                    &[name, definition],
                )
                .await?;
        }
        for rule in self.vector["rules"].as_array().context("rules")? {
            client
                .execute(
                    "INSERT INTO rule_definitions
                        (id, project_id, name, description, enabled, enabled_pinned, priority,
                         sources, definition_json, source, tags, deleted_at, created_at,
                         updated_at)
                     SELECT id, project_id, name, description, enabled, enabled_pinned,
                            priority, sources, definition_json, source, tags, deleted_at,
                            created_at, updated_at
                     FROM jsonb_populate_record(NULL::rule_definitions, $1)",
                    &[rule],
                )
                .await?;
        }
        client.batch_execute(&self.sql).await?;
        if self.records_attestation {
            for record in self.snapshot()["attestations"]
                .as_array()
                .context("attestations")?
            {
                client
                    .execute(
                        "INSERT INTO task_comments (id, task_id, author, author_type, body)
                         VALUES ($1::text::uuid, $2::text::uuid, $3, 'task_attestation', $4)",
                        &[
                            &record["id"].as_str(),
                            &record["task_id"].as_str(),
                            &record["session_id"].as_str(),
                            &record.to_string(),
                        ],
                    )
                    .await?;
            }
        }
        client
            .execute(
                "UPDATE tasks SET updated_at = $1::text::timestamptz WHERE id = $2::text::uuid",
                &[
                    &self.snapshot()["task"]["updated_at"].as_str(),
                    &self.task_id(),
                ],
            )
            .await?;
        Ok(())
    }

    fn request(&self) -> CloseRequest {
        let facts = &self.snapshot()["facts"];
        let caller_facts: Map<String, Value> = CALLER_FACTS
            .iter()
            .filter_map(|&key| facts.get(key).map(|value| (key.to_owned(), value.clone())))
            .collect();
        let prospective_commits = self.prospective.then(|| {
            facts["commit_shas"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });
        CloseRequest {
            task_id: self.task_id().to_owned(),
            session_id: self.caller()["session_id"].as_str().map(str::to_owned),
            reason: self.snapshot()["reason"]
                .as_str()
                .unwrap_or("done")
                .to_owned(),
            facts: caller_facts,
            prospective_commits,
            expected_closure_revision: None,
        }
    }

    /// The recorded snapshot, with a session caller's hash taken over the row seeded here.
    fn expected_snapshot(&self) -> Result<Value> {
        let mut expected = self.snapshot().clone();
        if self.caller()["session_id"].is_string() {
            let definition = self.caller()["definition"].as_str().context("definition")?;
            let (_, stored) = self
                .agents
                .iter()
                .find(|(name, _)| name == definition)
                .with_context(|| format!("{}: {definition} is not seeded", self.case_id))?;
            expected["caller"]["definition_hash"] =
                json!(hex(&Sha256::digest(python_compact(stored).as_bytes())));
        }
        Ok(expected)
    }

    /// Replay into a fresh database and return the native capture; `None` when the support
    /// harness skips for an unset `DATABASE_URL`.
    fn prepare(&self) -> Result<Option<PreparedClosure>> {
        let mut prepared = None;
        with_database_url(async |client, url| {
            client
                .execute(
                    "INSERT INTO deployment_runtime
                        (deployment_token, fencing_epoch, grant_signing_secret)
                     VALUES ($1, 1, 'fixture')",
                    &[&WRITE_TOKEN],
                )
                .await?;
            self.seed(&client).await?;
            let pool = Pool::build(
                &url,
                PoolSettings {
                    max_size: 2,
                    application_name: WRITE_APP.into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?
            .with_fence(WriteFence::new(WRITE_TOKEN, 1));
            let before: Value = client
                .query_one(
                    "SELECT jsonb_agg(to_jsonb(t) ORDER BY id) FROM tasks t",
                    &[],
                )
                .await?
                .get(0);
            let captured = prepare_closure(&pool, &self.request()).await;
            let after: Value = client
                .query_one(
                    "SELECT jsonb_agg(to_jsonb(t) ORDER BY id) FROM tasks t",
                    &[],
                )
                .await?
                .get(0);
            assert_eq!(before, after, "{}: capture writes nothing", self.case_id);
            prepared = Some(captured.map_err(|refusal| {
                anyhow::anyhow!("{}: capture refused: {refusal:?}", self.case_id)
            })?);
            Ok(())
        })?;
        Ok(prepared)
    }

    fn assert_parity(&self, prepared: &PreparedClosure) -> Result<()> {
        assert_eq!(
            serde_json::to_value(&prepared.snapshot)?,
            self.expected_snapshot()?,
            "{}: snapshot",
            self.case_id
        );
        assert_eq!(
            prepared.agent, self.vector["agent"],
            "{}: agent",
            self.case_id
        );
        assert_eq!(
            Value::Array(prepared.rules.clone()),
            self.vector["rules"],
            "{}: ordered effective rules",
            self.case_id
        );
        Ok(())
    }
}

fn manifest() -> Result<Value> {
    read_json(&repo_root().join("tests/contracts/v3/manifest.json"))
}

#[test]
fn closure_snapshot_matches_python() -> Result<()> {
    let manifest = manifest()?;
    let vectors = close_vectors()?;
    assert_eq!(
        vectors.len(),
        82,
        "every recorded task_close vector is replayed"
    );
    for vector in vectors {
        let replay = Replay::load(vector, &manifest)?;
        let Some(prepared) = replay.prepare()? else {
            return Ok(());
        };
        replay.assert_parity(&prepared)?;
    }
    Ok(())
}

/// The recorded unavailable project policy: an untrusted writer of the policy variable is
/// captured as an empty policy marked unavailable, and the capture still proceeds.
#[test]
fn untrusted_project_policy_is_captured_as_unavailable() -> Result<()> {
    let replay = Replay::load(
        vector("closure_project_policy_available_blocked")?,
        &manifest()?,
    )?;
    let Some(prepared) = replay.prepare()? else {
        return Ok(());
    };
    assert_eq!(prepared.snapshot.facts["project_policy"], json!({}));
    assert_eq!(prepared.snapshot.facts["project_policy_available"], false);
    replay.assert_parity(&prepared)
}

/// No session and no installed default definition: the built-in default body and its digest.
#[test]
fn sessionless_close_without_installed_default_uses_the_builtin_default() -> Result<()> {
    let replay = Replay::load(vector("closure_nodefault_sessionless_close")?, &manifest()?)?;
    let Some(prepared) = replay.prepare()? else {
        return Ok(());
    };
    assert_eq!(prepared.snapshot.caller["definition"], "default");
    assert_eq!(prepared.snapshot.caller["session_id"], Value::Null);
    replay.assert_parity(&prepared)
}

//! Native seeds for the A1 native replay. Each step writes what the Python recorder's seed writes
//! (`tests/contracts/recorder_v3_seeds.py`), through the same tables and the same
//! `gobby_agent_auth` functions its managers call, so the native front door reads the rows a
//! recording's daemon read.
//!
//! The run is seeded once: the machine and its owner, the E2E project the recorder mints its
//! runtime grants for, the operator's API key, the deployment row and the published config. Each
//! case then seeds its own project and principals, keyed by the case name as the recorder keys
//! them.

use std::collections::BTreeMap;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gobby_core::api_key_format;
use gobby_core::config::{exact_key_default, public_config_schema};
use rand::RngCore as _;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio_postgres::Client;
use uuid::Uuid;

/// The recorder's seed namespace (`recorder_v3_seeds.PILOT_NS`).
const PILOT_NS: Uuid = Uuid::from_u128(0x5d1e_0c6a_2b47_4f0e_9a3c_7e1f_2d4b_6a80);
/// The recording machine (`recorder_v3_support.E2E_MACHINE_ID`).
pub(super) const MACHINE: &str = "21000000-0000-4000-8000-000000000002";
/// The project the recorder's `grant` recipe mints for (`recorder_v3_support.E2E_PROJECT_ID`).
pub(super) const E2E_PROJECT: &str = "00000000-0000-0000-0000-000000000e2e";
/// The machine owner (`tests/fixtures/postgres.py` `TEST_USER_ID`).
pub(super) const TEST_USER: &str = "20000000-0000-4000-8000-000000000001";
/// The head of every seeded agent-run id: the recorder takes it from its run database's name, so
/// any eight hex digits stand for it.
const RUN_TOKEN: &str = "a1a1a1a1";
/// The deployment's fencing epoch and config revision, as a fresh recorder daemon publishes them.
pub(super) const FENCING_EPOCH: i64 = 1;
const CONFIG_REVISION: i64 = 1;
/// The recorder's managed execution lifetime (`recorder_v3_seeds.EXECUTION_LIFETIME`).
const EXECUTION_LIFETIME_SECONDS: i64 = 3600;
/// The recorder daemon's lease length for its credential heartbeat
/// (`managed_credential_types.DAEMON_LEASE_DURATION`).
const DAEMON_LEASE: &str = "2 minutes";
/// The run-owned loopback vector store URL the recording names `@default_vectors_url@`.
pub(super) const VECTORS_URL: &str = "http://127.0.0.1:6333";
/// The recorded token for [`VECTORS_URL`].
pub(super) const VECTORS_TOKEN: &str = "@default_vectors_url@";
/// The managed execution root under a Gobby home (`recorder_v3_seeds.EXECUTIONS_DIR`).
pub(super) const EXECUTIONS_DIR: [&str; 2] = ["runtime", "managed-executions"];

/// A seeded principal, as `recorder_v3_seeds.Principal` records it.
#[derive(Clone, Debug)]
pub(super) struct Principal {
    pub(super) kind: String,
    pub(super) session_id: String,
    pub(super) run_id: Option<String>,
    pub(super) execution_id: Option<String>,
    pub(super) project_id: String,
}

/// One case's seeds: its project, its principals by label, and its `http` steps, which the replay
/// sends through the front door itself.
pub(super) struct Seeded {
    pub(super) project_id: String,
    pub(super) principals: BTreeMap<String, Principal>,
    pub(super) http: Vec<Value>,
}

/// The fixed project id of a case (`recorder_v3_seeds.case_project_id`).
pub(super) fn case_project_id(case_name: &str) -> String {
    Uuid::new_v5(&PILOT_NS, case_name.as_bytes()).to_string()
}

/// The canonical run id of an agent-run principal (`recorder_v3_seeds.agent_run_id`).
fn agent_run_id(case_name: &str, label: &str) -> Result<String, String> {
    let tail = Uuid::new_v5(&PILOT_NS, format!("{case_name}/{label}").as_bytes())
        .simple()
        .to_string();
    Uuid::parse_str(&format!("{RUN_TOKEN}{}", &tail[8..]))
        .map(|id| id.to_string())
        .map_err(|error| format!("{case_name}: run id of {label}: {error}"))
}

/// `token_urlsafe(32)`: 32 random bytes as unpadded base64url.
fn token_urlsafe() -> String {
    let mut bytes = [0_u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn sql_error(what: &str) -> impl Fn(tokio_postgres::Error) -> String + '_ {
    move |error| format!("{what}: {error}")
}

/// The published active state of the recorder's daemon: the capability inputs that answer the
/// recorded grant capabilities (`crates/gruntime/tests/fixtures/capability_vectors.json`
/// `loopback_direct`, with the recorder's FalkorDB and vector store endpoints), and the settings
/// its runtime config answers (`a1_runtime_config_ok`).
fn active_values() -> Value {
    json!({
        "agent_sandbox.startup_reap_artifact_bytes": 16_777_216,
        "agent_sandbox.startup_reap_entry_limit": 25_000,
        "ai.embeddings.dim": 1024,
        "ai.embeddings.model": "qwen3-embedding:0.6b-q8_0",
        "ai.embeddings.routing": "daemon",
        "code_index.grep_statement_timeout_ms": 10_000,
        "hooks.quarantine_interval_seconds": 3_600,
        "hooks.quarantine_retention_seconds": 86_400,
        "hooks.quarantine_scan_limit": 100_000,
        "hooks.quarantine_sidecar_bytes": 65_536,
        "indexing.respect_gitignore": true,
        "databases.falkordb.host": "127.0.0.1",
        "databases.falkordb.password": null,
        "databases.falkordb.port": 16379,
        "databases.qdrant.api_key": null,
        "databases.qdrant.url": VECTORS_URL,
        "runtime_handshake_timeout_seconds": 30.0,
        "voice.enabled": false,
        "voice.openai_compatible_audio": [],
        "voice.stt_enabled": false,
    })
}

fn config_read_defaults() -> Result<BTreeMap<String, Value>, String> {
    let schema = public_config_schema();
    let properties = schema["properties"]
        .as_object()
        .ok_or("missing public config schema properties")?;
    Ok(properties
        .iter()
        .filter_map(|(key, property)| {
            let default = exact_key_default(key)?;
            // The recorder publishes typed JSON defaults, while the registry keeps raw schema defaults.
            let kind = &property["type"];
            let float = kind == "number"
                || kind.as_array().is_some_and(|types| {
                    types.iter().any(|kind| kind == "number")
                        && types.iter().all(|kind| kind == "number" || kind == "null")
                });
            let value = if float {
                default
                    .as_f64()
                    .map_or_else(|| default.clone(), Value::from)
            } else {
                default.clone()
            };
            Some((key.clone(), value))
        })
        .collect())
}

#[test]
fn config_read_seed_uses_the_recorder_float_default() {
    let defaults = config_read_defaults().expect("public config defaults");
    assert_eq!(
        defaults.get("ai.decisions.failure_cooldown_seconds"),
        Some(&json!(60.0)),
        "the published seed preserves the recorder's float default"
    );
}

/// Publishes the public defaults and the recorder's startup patch for the cases that read
/// the complete config projection or the configured approval list.
async fn seed_config_reads(db: &Client, home: &Path) -> Result<(), String> {
    let mut values = config_read_defaults()?;
    // The e2e startup patch and QUIET_RUN_CONFIG are written in one revision by
    // recorder_daemon_v3.seed_runtime_config. Use a run-local socket directory.
    let overrides = BTreeMap::from([
        ("test_mode", json!(true)),
        ("memory.dream.enabled", json!(false)),
        ("gobby-tasks.expansion.enabled", json!(false)),
        ("gobby-tasks.validation.enabled", json!(false)),
        ("code_index.enabled", json!(false)),
        ("bin_freshness.enabled", json!(false)),
        ("provider_capabilities.refresh_enabled", json!(false)),
        ("terminal_host.socket_dir", json!(home.join("g012"))),
        (
            "session_lifecycle.expire_check_interval_minutes",
            json!(1440),
        ),
        ("terminal_host.health_interval_seconds", json!(86_400.0)),
        ("databases.qdrant.url", json!(VECTORS_URL)),
    ]);
    values.extend(
        overrides
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone())),
    );
    let state = json!({
        "desired_values": values,
        "active_values": values,
        "desired_overrides": overrides,
    });
    let token = gobby_core::grant::deployment_token(home);
    db.execute(
        "UPDATE config_active_state SET state = state || $2::text::jsonb \
         WHERE deployment_token = $1",
        &[&token, &state.to_string()],
    )
    .await
    .map_err(sql_error("publish the recorder config read inputs"))?;
    Ok(())
}

/// Seeds the run: the home's machine identity, bootstrap and break-glass file, and in the run
/// database the machine and its owner, the E2E project, the operator's key, the deployment row
/// under `grant_secret` and the published config.
pub(super) async fn seed_run(
    db: &Client,
    home: &Path,
    run_url: &str,
    operator_key: &str,
    grant_secret: &str,
    break_glass: &str,
) -> Result<(), String> {
    std::fs::write(home.join("machine_id"), MACHINE).map_err(|error| error.to_string())?;
    std::fs::write(
        home.join("bootstrap.yaml"),
        format!("database_url: '{run_url}'\napi_key: {operator_key}\n"),
    )
    .map_err(|error| error.to_string())?;
    let glass = home.join("break_glass");
    std::fs::write(&glass, break_glass).map_err(|error| error.to_string())?;
    private_file(&glass)?;
    db.execute(
        "INSERT INTO users (id, email, name, password_hash) \
         VALUES ($1::text::uuid, 'test-user@gobby.local', 'Test User', 'unused')",
        &[&TEST_USER],
    )
    .await
    .map_err(sql_error("insert the machine owner"))?;
    db.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES ($1::text::uuid, $2::text::uuid)",
        &[&MACHINE, &TEST_USER],
    )
    .await
    .map_err(sql_error("insert the machine"))?;
    seed_project(db, home, E2E_PROJECT, "e2e").await?;
    db.execute(
        "INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label) \
         VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3, $4, 'bootstrap')",
        &[
            &TEST_USER,
            &MACHINE,
            &api_key_format::hash(operator_key),
            &api_key_format::hint(operator_key),
        ],
    )
    .await
    .map_err(sql_error("insert the operator key"))?;
    let token = gobby_core::grant::deployment_token(home);
    db.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) \
         VALUES ($1, $2, $3)",
        &[&token, &FENCING_EPOCH, &grant_secret],
    )
    .await
    .map_err(sql_error("insert the deployment row"))?;
    let state = json!({
        "desired_values": {},
        "active_values": active_values(),
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {},
    });
    db.execute(
        "INSERT INTO config_active_state (deployment_token, revision, state, published_at) \
         VALUES ($1, $2, $3::text::jsonb, now())",
        &[&token, &CONFIG_REVISION, &state.to_string()],
    )
    .await
    .map_err(sql_error("publish the active config"))?;
    Ok(())
}

#[cfg(unix)]
fn private_file(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| error.to_string())
}

#[cfg(not(unix))]
fn private_file(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// A project row and this machine's checkout of it, under the home's `projects` directory
/// (`LocalProjectManager.create` and `LocalProjectCheckoutManager.register`).
async fn seed_project(db: &Client, home: &Path, id: &str, name: &str) -> Result<(), String> {
    let checkout = home.join("projects").join(name.replace('/', "-"));
    std::fs::create_dir_all(checkout.join(".gobby")).map_err(|error| error.to_string())?;
    std::fs::write(
        checkout.join(".gobby").join("project.json"),
        json!({"id": id, "name": name.replace('/', "-")}).to_string(),
    )
    .map_err(|error| error.to_string())?;
    db.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
        &[&id, &name.replace('/', "-")],
    )
    .await
    .map_err(sql_error("insert a project"))?;
    db.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) \
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
        &[&MACHINE, &id, &checkout.to_string_lossy().into_owned()],
    )
    .await
    .map_err(sql_error("insert a checkout"))?;
    Ok(())
}

/// Applies one case's seed steps in order (`recorder_v3_seeds._apply_case_seeds`). Every step
/// before the project seeds the project first; `http` steps are returned in order.
pub(super) async fn seed_case(
    db: &Client,
    home: &Path,
    run_url: &str,
    name: &str,
    steps: &[Value],
) -> Result<Seeded, String> {
    if matches!(name, "a1_config_tool_approvals_ok" | "a1_config_values_ok") {
        seed_config_reads(db, home).await?;
    }
    let project_id = case_project_id(name);
    let mut seeded = Seeded {
        project_id: project_id.clone(),
        principals: BTreeMap::new(),
        http: Vec::new(),
    };
    let mut project_seeded = false;
    for (order, step) in steps.iter().enumerate() {
        let object = step
            .as_object()
            .filter(|object| object.len() == 1)
            .ok_or_else(|| format!("{name}: seed step {order} is not one seed object"))?;
        let (kind, body) = object.iter().next().expect("one entry");
        if kind == "http" {
            seeded.http.push(body.clone());
            continue;
        }
        if !project_seeded {
            seed_project(db, home, &project_id, name).await?;
            project_seeded = true;
            if kind == "project" {
                if body.get("as").is_some() || body.get("policy").is_some() {
                    return Err(format!(
                        "{name}: a project alias or policy has no native seed"
                    ));
                }
                continue;
            }
        }
        match kind.as_str() {
            "project" => return Err(format!("{name}: a case seeds its project once")),
            "principal" => {
                let label = body["label"].as_str().unwrap_or_default().to_owned();
                let principal = seed_principal(db, home, run_url, name, &project_id, body).await?;
                if seeded.principals.insert(label.clone(), principal).is_some() {
                    return Err(format!("{name}: principal label {label:?} is seeded twice"));
                }
            }
            "sql" => {
                let file = body.as_str().unwrap_or_default();
                if Path::new(file).file_name().and_then(|part| part.to_str()) != Some(file) {
                    return Err(format!("{name}: a SQL seed names one corpus file"));
                }
                let path = crate::http_replay::v3_manifest()
                    .with_file_name("seeds")
                    .join(file);
                let statements = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
                db.batch_execute(&statements)
                    .await
                    .map_err(sql_error("run a SQL seed"))?;
            }
            other => return Err(format!("{name}: the {other} seed has no native step")),
        }
    }
    Ok(seeded)
}

/// One `principal` step (`recorder_v3_seeds._seed_principal`): the session and its variables,
/// the agent run started with its reverse link, a tool or maintenance execution issued with its
/// bootstrap file, and the run or session status the step names.
async fn seed_principal(
    db: &Client,
    home: &Path,
    run_url: &str,
    name: &str,
    project_id: &str,
    body: &Value,
) -> Result<Principal, String> {
    let kind = body["kind"].as_str().unwrap_or_default().to_owned();
    let label = body["label"].as_str().unwrap_or_default();
    if !matches!(
        kind.as_str(),
        "session" | "agent_run" | "tool" | "maintenance"
    ) {
        return Err(format!("{name}: the {kind} principal has no native seed"));
    }
    if body.get("project").is_some() {
        return Err(format!(
            "{name}: an other-project principal has no native seed"
        ));
    }
    let source = body["source"].as_str().unwrap_or("claude");
    // `recorder_v3_seeds.fixed_session_id`.
    let session_id = if body["fixed_session"].as_bool().unwrap_or(false) {
        Uuid::new_v5(&PILOT_NS, format!("{name}/{label}/session").as_bytes())
    } else {
        Uuid::new_v4()
    }
    .to_string();
    db.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num) \
         SELECT $1::text::uuid, $2, $3::text::uuid, $4, $5::text::uuid, 'active', \
         COALESCE(MAX(seq_num), 0) + 1 FROM sessions WHERE project_id = $5::text::uuid",
        &[
            &session_id,
            &format!("{name}/{label}"),
            &MACHINE,
            &source,
            &project_id,
        ],
    )
    .await
    .map_err(sql_error("insert a principal's session"))?;
    let mut variables = json!({"_agent_type": body["agent"].as_str().unwrap_or("agent")});
    for (key, value) in body["variables"].as_object().into_iter().flatten() {
        variables[key] = value.clone();
    }
    db.execute(
        "INSERT INTO session_variables (session_id, variables, updated_at) \
         VALUES ($1::text::uuid, $2::text::jsonb, now())",
        &[&session_id, &variables.to_string()],
    )
    .await
    .map_err(sql_error("insert a principal's variables"))?;
    let mut run_id = None;
    if kind == "agent_run" {
        let id = agent_run_id(name, label)?;
        db.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, \
             provider, prompt, status, started_at) VALUES ($1::text::uuid, $2::text::uuid, \
             $3::text::uuid, $3::text::uuid, 'claude', 'synthetic', 'running', now())",
            &[&id, &MACHINE, &session_id],
        )
        .await
        .map_err(sql_error("insert a principal's agent run"))?;
        if body["reverse_link"].as_bool().unwrap_or(true) {
            db.execute(
                "UPDATE sessions SET agent_run_id = $2::text::uuid WHERE id = $1::text::uuid",
                &[&session_id, &id],
            )
            .await
            .map_err(sql_error("link a session to its agent run"))?;
        }
        run_id = Some(id);
    }
    let mut execution_id = None;
    let issuer = match kind.as_str() {
        "tool" => Some(Issuer::ToolChat {
            session_id: &session_id,
        }),
        "maintenance" => Some(Issuer::Maintenance { project_id }),
        _ => None,
    };
    if let Some(issuer) = issuer {
        let execution = agent_run_id(name, &format!("{label}/execution"))?;
        issue_execution(db, home, run_url, &execution, issuer).await?;
        execution_id = Some(execution);
    }
    match (body["status"].as_str(), &run_id) {
        (Some("completed"), Some(run)) => {
            db.execute(
                "UPDATE agent_runs SET status = 'success', completed_at = now(), \
                 updated_at = now() WHERE id = $1::text::uuid",
                &[run],
            )
            .await
            .map_err(sql_error("complete a principal's agent run"))?;
        }
        (Some(status), _) if status != "active" => {
            db.execute(
                "UPDATE sessions SET status = $2 WHERE id = $1::text::uuid",
                &[&session_id, &status],
            )
            .await
            .map_err(sql_error("set a principal's session status"))?;
        }
        _ => {}
    }
    Ok(Principal {
        kind,
        session_id,
        run_id,
        execution_id,
        project_id: project_id.to_owned(),
    })
}

/// Whose execution a managed principal is.
#[derive(Clone, Copy)]
enum Issuer<'a> {
    /// The tool-chat principal of a session (`ManagedCredentialManager.issue` with `tool_chat`).
    ToolChat { session_id: &'a str },
    /// The project's maintenance principal (`ManagedCredentialManager.issue_maintenance`).
    Maintenance { project_id: &'a str },
}

/// A managed execution: the daemon heartbeat, the principal issued with a fresh password, and its
/// bootstrap file.
async fn issue_execution(
    db: &Client,
    home: &Path,
    run_url: &str,
    execution: &str,
    issuer: Issuer<'_>,
) -> Result<(), String> {
    db.execute(
        "SELECT gobby_agent_auth.heartbeat_daemon($1::text::uuid, $2::text::interval)",
        &[&MACHINE, &DAEMON_LEASE],
    )
    .await
    .map_err(sql_error("heartbeat the daemon lease"))?;
    let expires_at =
        OffsetDateTime::now_utc() + time::Duration::seconds(EXECUTION_LIFETIME_SECONDS);
    let expires_text = python_isoformat(expires_at)?;
    let password = token_urlsafe();
    let (function, owner) = match issuer {
        Issuer::ToolChat { session_id } => ("issue_tool_principal", session_id),
        Issuer::Maintenance { project_id } => ("issue_maintenance_principal", project_id),
    };
    let row = db
        .query_one(
            &format!(
                "SELECT role_name::text, credential_generation FROM \
                 gobby_agent_auth.{function}($1::text::uuid, $2::text::uuid, \
                 $3::text::uuid, $4::text::timestamptz, $5, NULL)"
            ),
            &[&execution, &owner, &MACHINE, &expires_text, &password],
        )
        .await
        .map_err(sql_error("issue the managed principal"))?;
    let role_name: String = row.get(0);
    let generation: i32 = row.get(1);
    let payload = json!({
        "credential_generation": generation,
        "database_url": scoped_dsn(run_url, &role_name, &password, execution)?,
        "expires_at": expires_text,
        "managed_execution_id": execution,
        "role_name": role_name,
    });
    let mut root = home.to_path_buf();
    for part in EXECUTIONS_DIR {
        root.push(part);
    }
    let directory = root.join(execution);
    write_private(&directory, "bootstrap.json", &compact_sorted(&payload))
}

/// `datetime.isoformat()` of a UTC time: microseconds when there are any, then `+00:00`.
fn python_isoformat(at: OffsetDateTime) -> Result<String, String> {
    let at = at
        .replace_nanosecond(at.microsecond() * 1000)
        .map_err(|error| error.to_string())?;
    let text = at.format(&Rfc3339).map_err(|error| error.to_string())?;
    let text = text.trim_end_matches('Z').to_owned();
    let text = match text.split_once('.') {
        Some((seconds, fraction)) => format!("{seconds}.{fraction:0<6}"),
        None => text,
    };
    Ok(format!("{text}+00:00"))
}

/// `json.dumps(payload, separators=(",", ":"), sort_keys=True)`; serde_json keeps the insertion
/// order this crate builds with, so the keys are sorted here.
fn compact_sorted(value: &Value) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let ordered: BTreeMap<&String, Value> =
                    map.iter().map(|(key, item)| (key, sorted(item))).collect();
                Value::Object(
                    ordered
                        .into_iter()
                        .map(|(key, item)| (key.clone(), item))
                        .collect(),
                )
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    sorted(value).to_string()
}

/// Writes `name` under `directory` as the manager does: the directory private, the file 0600.
#[cfg(unix)]
fn write_private(directory: &Path, name: &str, text: &str) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    let mut ancestors: Vec<&Path> = directory.ancestors().collect();
    ancestors.reverse();
    for path in ancestors {
        if !path.exists() {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(path)
                .map_err(|error| error.to_string())?;
        }
    }
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
        .map_err(|error| error.to_string())?;
    let path = directory.join(name);
    std::fs::write(&path, text).map_err(|error| error.to_string())?;
    private_file(&path)
}

#[cfg(not(unix))]
fn write_private(directory: &Path, name: &str, text: &str) -> Result<(), String> {
    std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    std::fs::write(directory.join(name), text).map_err(|error| error.to_string())
}

/// `ManagedCredentialManager._scoped_dsn`: the hub conninfo with the role's user, password and
/// application name, in libpq keyword form.
fn scoped_dsn(
    run_url: &str,
    role: &str,
    password: &str,
    execution: &str,
) -> Result<String, String> {
    let config: tokio_postgres::Config = run_url.parse().map_err(|error| format!("{error}"))?;
    let mut pairs: Vec<(&str, String)> =
        vec![("user", role.to_owned()), ("password", password.to_owned())];
    if let Some(dbname) = config.get_dbname() {
        pairs.push(("dbname", dbname.to_owned()));
    }
    if let Some(tokio_postgres::config::Host::Tcp(host)) = config.get_hosts().first() {
        pairs.push(("host", host.clone()));
    }
    if let Some(port) = config.get_ports().first() {
        pairs.push(("port", port.to_string()));
    }
    if let Some(options) = config.get_options() {
        pairs.push(("options", options.to_owned()));
    }
    pairs.push(("application_name", format!("gobby-agent-{execution}")));
    Ok(pairs
        .into_iter()
        .map(|(key, value)| format!("{key}={}", conninfo_value(&value)))
        .collect::<Vec<_>>()
        .join(" "))
}

/// A libpq keyword value, quoted when it is empty or holds a space, quote or backslash.
fn conninfo_value(value: &str) -> String {
    if !value.is_empty() && !value.contains([' ', '\'', '\\']) {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// The role every principal binding in the run database names, for teardown: roles are
/// cluster-global and outlive the run database.
pub(super) async fn role_names(db: &Client) -> Result<Vec<String>, String> {
    let rows = db
        .query(
            "SELECT DISTINCT role_name::text FROM gobby_agent_auth.principal_bindings",
            &[],
        )
        .await
        .map_err(sql_error("read the seeded roles"))?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// A Python vector with each `@redacted:<name>@` placeholder written back as the value its
/// `placeholder_values_hex` records (`generate_a1_vectors.substituted`).
fn substituted(mut vector: Value) -> Value {
    fn restore(node: &mut Value, values: &[(String, String)]) {
        match node {
            Value::String(text) => {
                for (placeholder, value) in values {
                    *text = text.replace(placeholder, value);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| restore(item, values)),
            Value::Object(object) => object.values_mut().for_each(|item| restore(item, values)),
            _ => {}
        }
    }
    let recorded = vector
        .as_object_mut()
        .and_then(|object| object.remove("placeholder_values_hex"))
        .expect("the vector records its placeholder values");
    let values: Vec<(String, String)> = recorded
        .as_object()
        .expect("placeholder values are an object")
        .iter()
        .map(|(name, hex)| {
            let bytes = hex
                .as_str()
                .expect("a hex value")
                .as_bytes()
                .chunks(2)
                .map(|pair| {
                    u8::from_str_radix(std::str::from_utf8(pair).expect("ascii"), 16)
                        .expect("a hex byte")
                })
                .collect();
            let value = String::from_utf8(bytes).expect("a UTF-8 value");
            (format!("@redacted:{name}@"), value)
        })
        .collect();
    restore(&mut vector, &values);
    vector
}

#[test]
fn the_tool_bootstrap_matches_the_python_vector() {
    // tests/runtime_grants/vectors/bootstrap_json.json: the scoped DSN and bootstrap bytes
    // Python's manager writes for each hub conninfo form, rebuilt here from the same inputs.
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/runtime_grants/vectors/bootstrap_json.json");
    let vector = substituted(
        serde_json::from_str(&std::fs::read_to_string(path).expect("the vector")).expect("json"),
    );
    let case = &vector["cases"][0];
    let text = |field: &str| case[field].as_str().expect(field).to_owned();
    let dsn = scoped_dsn(
        &text("hub_conninfo"),
        &text("role_name"),
        &text("password"),
        &text("managed_execution_id"),
    )
    .expect("a scoped dsn");
    assert_eq!(dsn, text("scoped_dsn"));
    let payload = json!({
        "credential_generation": case["credential_generation"],
        "database_url": dsn,
        "expires_at": text("expires_at"),
        "managed_execution_id": text("managed_execution_id"),
        "role_name": text("role_name"),
    });
    assert_eq!(compact_sorted(&payload), text("bytes"));
    let directory = tempfile::tempdir().expect("a directory");
    let execution = directory
        .path()
        .join("runtime")
        .join(text("managed_execution_id"));
    write_private(&execution, "bootstrap.json", &text("bytes")).expect("the bootstrap");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path| {
            format!(
                "{:#o}",
                std::fs::metadata(path).expect("mode").permissions().mode() & 0o777
            )
        };
        assert_eq!(mode(&execution.join("bootstrap.json")), text("file_mode"));
        assert_eq!(mode(&execution), text("execution_dir_mode"));
    }
    let expires = OffsetDateTime::parse(&text("expires_at"), &Rfc3339).expect("a time");
    assert_eq!(
        python_isoformat(expires).expect("isoformat"),
        text("expires_at")
    );
}

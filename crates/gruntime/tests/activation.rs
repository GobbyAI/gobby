//! The native `PUT /api/config/generation-endpoints/{endpoint_name}/activate` answers every
//! case that `tests/servers/routes/generate_endpoint_activation_corpus.py` recorded from
//! Python: status, body, rows, secrets, revision, notifications and what the fakes received.
//!
//! `fixtures/probe_fakes.py` plays the fake `codex` and the fake HTTP endpoint, as it does for
//! `endpoint_probe.rs`. The family probes through the [`Host`] it is built with, whose `PATH`
//! holds the fake `codex` only.
//!
//! Python's write waits for its runtime to publish the commit. The native write does not wait
//! yet (plan 5.9.5), so each case publishes the active row the commit leads to before it sends
//! the request: at the revision Python's runtime published, with its pending and failed keys,
//! and with the desired state from before the request, which the route reads its stored key
//! from. A case whose runtime published nothing past `before` keeps the row at `before`'s
//! revision. The pair that adds the native wait removes this stand-in.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{Method, Request, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::{StreamExt, stream};
use gobby_core::family::FamilyContext;
use gobby_core::grant::deployment_token;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{ProxiedCheck, RouteFamily};
use gobby_runtime::RuntimeFamily;
use gobby_runtime::probe::Host;
use gobby_runtime::secret_write;
use gobby_runtime::secrets::SecretStore;
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio_postgres::{AsyncMessage, Client, NoTls, Notification};
use uuid::Uuid;

use super::common::{TestDb, api_key_admission, call, claims, database_case, json_body};

const CORPUS: &str = include_str!("fixtures/endpoint_activation_corpus.json");
const FAKES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/probe_fakes.py");
const PARALLEL_CASES: usize = 4;
const PROCESS_START: Duration = Duration::from_secs(30);
const PROCESS_EXIT: Duration = Duration::from_secs(10);
/// How long a case listens for notifications after its answer, as the generator does.
const NOTIFICATION_WAIT: Duration = Duration::from_millis(500);
/// What `{base}` stands for in a case that no fake endpoint answers, as in the generator.
const UNUSED_BASE: &str = "http://127.0.0.1:9";
const PREFIX: &str = "ai.generation.endpoints.corpus";
const FINGERPRINT: &str = "fp-corpus";
/// How much of a differing value a failure shows.
const SHOWN_CHARACTERS: usize = 160;

#[derive(Deserialize)]
struct Corpus {
    base_env: BTreeMap<String, String>,
    cases: Vec<Case>,
    log_entries: Vec<Value>,
}

#[derive(Clone, Deserialize)]
struct Case {
    name: String,
    segment: String,
    request: RawBody,
    before: State,
    published: bool,
    scenario: Value,
    expected: Expected,
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum RawBody {
    Text { text: String },
    Base64 { base64: String },
}

impl RawBody {
    fn bytes(&self, base: &str) -> Result<Vec<u8>> {
        match self {
            Self::Text { text } => Ok(text.replace("{base}", base).into_bytes()),
            Self::Base64 { base64 } => Ok(STANDARD.decode(base64)?),
        }
    }
}

/// `(key, value, source, is_secret, revision)`.
type Row = (String, String, String, bool, i64);
/// `(name, category, plaintext)`.
type Secret = (String, String, String);

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct State {
    revision: i64,
    rows: Vec<Row>,
    secrets: Vec<Secret>,
}

impl State {
    fn filled(&self, base: &str) -> Self {
        let fill = |text: &str| text.replace("{base}", base);
        Self {
            revision: self.revision,
            rows: self
                .rows
                .iter()
                .map(|(key, value, source, secret, revision)| {
                    (fill(key), fill(value), source.clone(), *secret, *revision)
                })
                .collect(),
            secrets: self
                .secrets
                .iter()
                .map(|(name, category, plaintext)| {
                    (name.clone(), category.clone(), fill(plaintext))
                })
                .collect(),
        }
    }
}

#[derive(Clone, Deserialize)]
struct Expected {
    status: u16,
    body: Value,
    rows: Vec<Row>,
    secrets: Vec<Secret>,
    revision: i64,
    notifications: Vec<String>,
    published_after: Option<PublishedAfter>,
    log: Vec<usize>,
}

impl Expected {
    fn state(&self) -> State {
        State {
            revision: self.revision,
            rows: self.rows.clone(),
            secrets: self.secrets.clone(),
        }
    }
}

#[derive(Clone, Deserialize)]
struct PublishedAfter {
    revision: i64,
    pending_restart_keys: Vec<String>,
    failed_live_keys: Map<String, Value>,
}

fn corpus() -> Result<Corpus> {
    serde_json::from_str(CORPUS).context("parse the activation corpus")
}

fn row<'a>(corpus: &'a Corpus, name: &str) -> Result<&'a Case> {
    corpus
        .cases
        .iter()
        .find(|case| case.name == name)
        .with_context(|| format!("the corpus has no case {name}"))
}

fn activate_path(segment: &str) -> String {
    format!("/api/config/generation-endpoints/{segment}/activate")
}

fn request(segment: &str, body: Vec<u8>) -> Result<Request<Body>> {
    Ok(Request::builder()
        .method(Method::PUT)
        .uri(activate_path(segment))
        .header(CONTENT_TYPE, "application/json")
        .extension(api_key_admission())
        .body(Body::from(body))?)
}

fn parts(segment: &str) -> Result<Parts> {
    let (parts, ()) = Request::builder()
        .method(Method::PUT)
        .uri(activate_path(segment))
        .header(CONTENT_TYPE, "application/json")
        .extension(api_key_admission())
        .body(())?
        .into_parts();
    Ok(parts)
}

// --- Fakes, as `endpoint_probe.rs` runs them --------------------------------------------------

/// The absolute path of an interpreter, so the shim needs no `PATH`.
fn python() -> Result<String> {
    let output = Command::new("uv")
        .args(["run", "--quiet", "--no-project", "python", "-c"])
        .arg("import sys; print(sys.executable)")
        .output()
        .context("run uv")?;
    ensure!(
        output.status.success(),
        "uv found no python: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let path = String::from_utf8(output.stdout)?.trim().to_owned();
    ensure!(Path::new(&path).is_absolute(), "{path:?} is not absolute");
    Ok(path)
}

fn shell_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// Writes the case directories, the `codex` shim and the scenario, and returns the host
/// environment Python's route ran with. The shim is the only `codex` on its `PATH`; an
/// earlier entry holds one that is not executable.
fn environment(
    base_env: &BTreeMap<String, String>,
    scenario: &Value,
    directory: &Path,
    python: &str,
) -> Result<Vec<(String, String)>> {
    for name in ["home", "user", "bin", "decoy", "store"] {
        std::fs::create_dir(directory.join(name))?;
    }
    std::fs::write(directory.join("decoy/codex"), "not a program\n")?;
    let shim = directory.join("bin/codex");
    let command = [
        python,
        "-I",
        "-S",
        FAKES,
        "codex",
        &directory.to_string_lossy(),
    ]
    .map(shell_quoted)
    .join(" ");
    std::fs::write(&shim, format!("#!/bin/sh\nexec {command} \"$@\"\n"))?;
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))?;
    std::fs::write(
        directory.join("scenario.json"),
        serde_json::to_vec(scenario)?,
    )?;
    let inside = |name: &str| directory.join(name).to_string_lossy().into_owned();
    Ok(base_env
        .clone()
        .into_iter()
        .chain(
            [
                ("PATH", format!("{}:{}", inside("decoy"), inside("bin"))),
                ("HOME", inside("user")),
                ("GOBBY_HOME", inside("home")),
                ("GOBBY_TEST_PROTECT", "1".to_owned()),
                ("NO_PROXY", "127.0.0.1".to_owned()),
            ]
            .map(|(name, value)| (name.to_owned(), value)),
        )
        .collect())
}

/// A host over `env` whose sleeps are recorded and never wait.
fn host(env: Vec<(String, String)>, home: PathBuf, delays: &Arc<Mutex<Vec<f64>>>) -> Host {
    let recorded = Arc::clone(delays);
    Host {
        env: env
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect(),
        home,
        sleep: Arc::new(move |delay| {
            recorded
                .lock()
                .expect("no other sleep panicked")
                .push(delay.as_secs_f64());
            Box::pin(tokio::task::yield_now())
        }),
    }
}

/// Waits until `process` has written the file at `path`, and returns its text.
async fn written(
    path: &Path,
    process: &mut tokio::process::Child,
    limit: Duration,
) -> Result<String> {
    let deadline = Instant::now() + limit;
    while !path.exists() {
        ensure!(
            process.try_wait()?.is_none() && Instant::now() < deadline,
            "{} was not written",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(std::fs::read_to_string(path)?)
}

/// Starts the fake HTTP endpoint and returns it with its base URL.
async fn serve(python: &str, directory: &Path) -> Result<(tokio::process::Child, String)> {
    let mut server = tokio::process::Command::new(python)
        .args(["-I", "-S", FAKES, "serve"])
        .arg(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let port = written(&directory.join("port"), &mut server, PROCESS_START).await?;
    Ok((server, format!("http://127.0.0.1:{}", port.trim())))
}

/// The lines of a file that a fake appends to. A fake that never ran wrote none.
fn lines(path: PathBuf) -> Result<Vec<String>> {
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

/// The ones of `pids` that still name a process.
async fn running(pids: &[String]) -> Result<Vec<String>> {
    if pids.is_empty() {
        return Ok(Vec::new());
    }
    let output = tokio::process::Command::new("/bin/ps")
        .args(["-o", "pid=", "-p", &pids.join(",")])
        .output()
        .await
        .context("run ps")?;
    let listed = String::from_utf8(output.stdout)?;
    // ps exits 1 without a word when none of the pids exist.
    ensure!(
        output.status.success() || (listed.is_empty() && output.stderr.is_empty()),
        "ps failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(listed.split_whitespace().map(str::to_owned).collect())
}

/// Waits for every fake process to exit, and returns the ones left running. A pid read from
/// a file may since name another process, so none is signalled.
async fn end_fakes(pids: &[String]) -> Result<Vec<String>> {
    let deadline = Instant::now() + PROCESS_EXIT;
    loop {
        let left = running(pids).await?;
        if left.is_empty() || Instant::now() > deadline {
            return Ok(left);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn log(directory: &Path) -> Result<Vec<Value>> {
    lines(directory.join("log.jsonl"))?
        .iter()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

// --- The hub ------------------------------------------------------------------------------------

/// A connection outside the pool, with the notifications it receives.
async fn connect(url: &str) -> Result<(Client, mpsc::UnboundedReceiver<Notification>)> {
    let (client, mut connection) = tokio_postgres::connect(url, NoTls).await?;
    let (sender, receiver) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut messages = stream::poll_fn(move |context| connection.poll_message(context));
        while let Some(Ok(message)) = messages.next().await {
            if let AsyncMessage::Notification(notification) = message {
                // The test may have dropped its receiver.
                let _ = sender.send(notification);
            }
        }
    });
    Ok((client, receiver))
}

/// One case's hub: a pool of its own, named so its backends can be told apart, and the
/// secret store of the family's home.
struct Hub {
    pool: Arc<Pool>,
    application: String,
    store: SecretStore,
    admin: Client,
    home: PathBuf,
}

impl Hub {
    async fn open(db: &TestDb, home: &Path) -> Result<Self> {
        let application = format!("gobby-gdaemon-activation-{}", Uuid::new_v4().simple());
        let pool = Arc::new(Pool::build(
            &db.url,
            PoolSettings {
                max_size: 2,
                application_name: application.clone(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let store = SecretStore::new(Arc::clone(&pool), home.to_owned());
        store.ensure_ready().await?;
        let (admin, _) = connect(&db.url).await?;
        Ok(Self {
            pool,
            application,
            store,
            admin,
            home: home.to_owned(),
        })
    }

    /// Replaces the configuration rows, the secrets and the revision with `state`.
    async fn seed(&self, state: &State) -> Result<()> {
        self.admin
            .batch_execute("DELETE FROM config_store; DELETE FROM secrets")
            .await?;
        self.admin
            .execute("UPDATE config_state SET revision = $1", &[&state.revision])
            .await?;
        for (key, value, source, secret, revision) in &state.rows {
            self.admin
                .execute(
                    "INSERT INTO config_store (key, value, source, is_secret, revision) \
                     VALUES ($1, $2, $3, $4, $5)",
                    &[key, value, source, secret, revision],
                )
                .await?;
        }
        let secrets = state.secrets.clone();
        let store = &self.store;
        self.pool
            .transaction(None, async |tx| {
                for (name, category, plaintext) in &secrets {
                    secret_write::set(tx, store, name, plaintext, category, None).await?;
                }
                Ok::<_, secret_write::SecretWriteError>(())
            })
            .await?;
        Ok(())
    }

    /// The rows, the global secrets and the revision, in the corpus's shapes.
    async fn state(&self) -> Result<State> {
        let revision: i64 = self
            .admin
            .query_one("SELECT revision FROM config_state", &[])
            .await?
            .try_get(0)?;
        let rows = self
            .admin
            .query(
                "SELECT key, value, source, is_secret, revision FROM config_store ORDER BY key",
                &[],
            )
            .await?
            .iter()
            .map(|row| {
                Ok((
                    row.try_get(0)?,
                    row.try_get(1)?,
                    row.try_get(2)?,
                    row.try_get(3)?,
                    row.try_get(4)?,
                ))
            })
            .collect::<Result<Vec<Row>>>()?;
        let names = self
            .admin
            .query(
                "SELECT name, category FROM secrets \
                 WHERE project_id = '00000000-0000-0000-0000-000000000002'::uuid ORDER BY name",
                &[],
            )
            .await?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<Result<Vec<(String, String)>>>()?;
        let store = &self.store;
        let secrets = self
            .pool
            .transaction(None, async |tx| {
                let mut secrets = Vec::with_capacity(names.len());
                for (name, category) in &names {
                    let plaintext = secret_write::get(tx, store, name).await?;
                    secrets.push((
                        name.clone(),
                        category.clone(),
                        plaintext.unwrap_or_default(),
                    ));
                }
                Ok::<_, secret_write::SecretWriteError>(secrets)
            })
            .await?;
        let mut secrets: Vec<Secret> = secrets;
        secrets.sort();
        Ok(State {
            revision,
            rows,
            secrets,
        })
    }

    /// Publishes the deployment's active row at `revision`, its desired state `desired` with
    /// each secret reference's binding sealed as Python's publisher seals it.
    async fn publish(
        &self,
        desired: &State,
        revision: i64,
        pending: &[String],
        failed: &Map<String, Value>,
    ) -> Result<()> {
        let token = deployment_token(&self.home);
        let plaintexts: BTreeMap<&str, &str> = desired
            .secrets
            .iter()
            .map(|(name, _, plaintext)| (name.as_str(), plaintext.as_str()))
            .collect();
        let mut overrides = Map::new();
        let mut bindings = Map::new();
        for (key, value, _, secret, _) in &desired.rows {
            let value: Value = serde_json::from_str(value)
                .with_context(|| format!("the stored value of {key} is not JSON"))?;
            if *secret {
                let reference = value.as_str().context("a secret row holds no reference")?;
                let name = reference.strip_prefix("$secret:").unwrap_or(reference);
                let sealed = match plaintexts.get(name) {
                    Some(plaintext) => {
                        let aad = format!("config-binding:{token}:{key}:{FINGERPRINT}");
                        Some(
                            self.store
                                .seal(plaintext.as_bytes(), aad.as_bytes())
                                .await?,
                        )
                    }
                    None => None,
                };
                bindings.insert(
                    key.clone(),
                    json!({"reference": reference, "fingerprint": FINGERPRINT, "sealed": sealed}),
                );
            }
            overrides.insert(key.clone(), value);
        }
        let state = json!({
            "desired_values": overrides,
            "active_values": overrides,
            "desired_overrides": overrides,
            "pending_restart_keys": pending,
            "failed_live_keys": failed,
            "desired_bindings": bindings,
            "active_bindings": bindings,
        });
        self.admin
            .execute(
                "INSERT INTO config_active_state (deployment_token, revision, state, published_at) \
                 VALUES ($1, $2, $3::text::jsonb, now()) \
                 ON CONFLICT (deployment_token) DO UPDATE SET \
                 revision = EXCLUDED.revision, state = EXCLUDED.state, \
                 published_at = EXCLUDED.published_at",
                &[&token, &revision, &state.to_string()],
            )
            .await?;
        Ok(())
    }

    /// The backends of this case's pool, which its notifications come from.
    async fn backends(&self) -> Result<BTreeSet<i32>> {
        Ok(self
            .admin
            .query(
                "SELECT pid FROM pg_stat_activity WHERE application_name = $1",
                &[&self.application],
            )
            .await?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?)
    }
}

/// The family over the case's pool and home, probing through `host`, started so its writes
/// read the published row through a configuration publisher.
async fn started(hub: &Hub, host: Host) -> Result<RuntimeFamily> {
    let family = RuntimeFamily::with_host(Arc::clone(&hub.pool), hub.home.clone(), host);
    <RuntimeFamily as RouteFamily<()>>::start(&family, &FamilyContext::unconfigured())
        .await
        .map_err(|error| anyhow!("the family did not start: {error:?}"))?;
    Ok(family)
}

// --- Comparing ----------------------------------------------------------------------------------

/// `value` with `base` written `{base}`, as the generator records it.
fn named(value: &Value, base: Option<&str>) -> Result<Value> {
    let Some(base) = base else {
        return Ok(value.clone());
    };
    Ok(serde_json::from_str(
        &value.to_string().replace(base, "{base}"),
    )?)
}

/// Describes the innermost first member in which two values differ, with its JSON pointer
/// below `at`.
fn value_difference(expected: Option<&Value>, actual: Option<&Value>, at: &str) -> Option<String> {
    if expected == actual {
        return None;
    }
    let members: Vec<(String, Option<&Value>, Option<&Value>)> = match (expected, actual) {
        (Some(Value::Object(expected)), Some(Value::Object(actual))) => expected
            .keys()
            .chain(actual.keys())
            .map(|key| (key.clone(), expected.get(key), actual.get(key)))
            .collect(),
        (Some(Value::Array(expected)), Some(Value::Array(actual))) => {
            (0..expected.len().max(actual.len()))
                .map(|index| (index.to_string(), expected.get(index), actual.get(index)))
                .collect()
        }
        _ => Vec::new(),
    };
    let inner = members.iter().find_map(|(name, expected, actual)| {
        value_difference(*expected, *actual, &format!("{at}/{name}"))
    });
    let shown = |value: Option<&Value>| {
        value.map_or("absent".to_owned(), |value| {
            let text = value.to_string();
            match text.char_indices().nth(SHOWN_CHARACTERS) {
                Some((end, _)) => format!("{}...", &text[..end]),
                None => text,
            }
        })
    };
    inner.or_else(|| {
        Some(format!(
            "{at} is {}, not {}",
            shown(actual),
            shown(expected)
        ))
    })
}

// --- Running a case -----------------------------------------------------------------------------

/// Runs `case` against the native route on a database of its own, its path segment
/// `segment`, and returns each way the result differs from Python's.
async fn case_differences(
    corpus: &Corpus,
    case: &Case,
    segment: &str,
    python: &str,
) -> Result<Vec<String>> {
    let mut differences = Vec::new();
    database_case(async |db| {
        differences = run_case(db, corpus, case, segment, python).await?;
        Ok(())
    })
    .await?;
    Ok(differences)
}

async fn run_case(
    db: &TestDb,
    corpus: &Corpus,
    case: &Case,
    segment: &str,
    python: &str,
) -> Result<Vec<String>> {
    let temporary = tempfile::tempdir()?;
    let directory = temporary.path().canonicalize()?;
    let mut env = environment(&corpus.base_env, &case.scenario, &directory, python)?;
    let fake = case.scenario["http"]
        .as_array()
        .is_some_and(|http| !http.is_empty());
    let server = if fake {
        let (server, base) = serve(python, &directory).await?;
        env.push(("HTTP_PROXY".to_owned(), base.clone()));
        Some((server, base))
    } else {
        None
    };
    let base = server.as_ref().map(|(_, base)| base.clone());
    let filled_base = base.as_deref().unwrap_or(UNUSED_BASE);

    let hub = Hub::open(db, &directory.join("store")).await?;
    hub.seed(&case.before).await?;
    let mut differences = Vec::new();
    let seeded = hub.state().await?;
    ensure!(
        seeded == case.before,
        "{}: the seeded state differs from before",
        case.name
    );
    // The runtime publishes the request's baseline first. The test acts as the publisher: a
    // case whose commit Python saw applied is published once this case's pool announces the
    // committed revision, while the handler waits for it.
    if case.published {
        hub.publish(&case.before, case.before.revision, &[], &Map::new())
            .await?;
    }
    let after = case
        .expected
        .published_after
        .as_ref()
        .filter(|_| case.published);

    let delays = Arc::new(Mutex::new(Vec::new()));
    let family = started(&hub, host(env, directory.join("home"), &delays)).await?;
    if !claims(&family, &parts(segment)?) {
        differences.push("the route is not claimed".to_owned());
    }
    let (listener, mut notifications) = connect(&db.url).await?;
    listener
        .batch_execute("LISTEN gobby_config_changed")
        .await?;
    let (publisher, mut commits) = connect(&db.url).await?;
    publisher
        .batch_execute("LISTEN gobby_config_changed")
        .await?;
    let publish_after_commit = async {
        let Some(after) = after else {
            return std::future::pending::<Result<()>>().await;
        };
        let revision = after.revision.to_string();
        while let Some(notification) = commits.recv().await {
            // Cases run in parallel on one database: only this case's pool counts. Its
            // backends are read at each notification, since the pool connects lazily.
            if notification.payload() == revision
                && hub.backends().await?.contains(&notification.process_id())
            {
                return hub
                    .publish(
                        &case.before,
                        after.revision,
                        &after.pending_restart_keys,
                        &after.failed_live_keys,
                    )
                    .await;
            }
        }
        Err(anyhow!("{}: the commit listener closed", case.name))
    };
    let calling = call(&family, request(segment, case.request.bytes(filled_base)?)?);
    let handling = async {
        tokio::pin!(calling);
        tokio::select! {
            response = &mut calling => Ok(response),
            published = publish_after_commit => {
                published?;
                Ok::<_, anyhow::Error>(calling.await)
            }
        }
    };
    let mut received = Vec::new();
    let mut senders = BTreeSet::new();
    let response = {
        // The pool's backends are read as each notification arrives: a handler that
        // times out mid-query can retire the connection that sent it before the case ends.
        let collecting = async {
            while let Some(notification) = notifications.recv().await {
                received.push(notification);
                senders.extend(hub.backends().await?);
            }
            Err::<Infallible, _>(anyhow!("{}: the notification listener closed", case.name))
        };
        tokio::pin!(collecting);
        let response = tokio::select! {
            response = handling => response?,
            closed = &mut collecting => match closed? {},
        };
        let deadline = tokio::time::Instant::now() + NOTIFICATION_WAIT;
        if let Ok(closed) = tokio::time::timeout_at(deadline, &mut collecting).await {
            match closed? {}
        }
        response
    };
    drop(publisher);
    let status = response.status();
    let body = json_body(response).await;

    let received: Vec<String> = received
        .iter()
        .filter(|notification| senders.contains(&notification.process_id()))
        .map(|notification| notification.payload().to_owned())
        .collect();

    if let Some((mut server, _)) = server {
        server.kill().await?;
    }
    let left = end_fakes(&lines(directory.join("pids"))?).await?;
    if !left.is_empty() {
        differences.push(format!("{} fakes were left running", left.len()));
    }
    let delays = delays.lock().expect("no sleep panicked").clone();
    if !delays.is_empty() {
        differences.push(format!("the probe slept {delays:?}"));
    }

    if status.as_u16() != case.expected.status {
        differences.push(format!(
            "status is {}, not {}",
            status.as_u16(),
            case.expected.status
        ));
    }
    differences.extend(value_difference(
        Some(&case.expected.body),
        Some(&named(&body, base.as_deref())?),
        "body",
    ));
    let state = hub.state().await?;
    let state = named(
        &json!([state.revision, state.rows, state.secrets]),
        base.as_deref(),
    )?;
    let expected = &case.expected;
    differences.extend(value_difference(
        Some(&json!([expected.revision, expected.rows, expected.secrets])),
        Some(&state),
        "state",
    ));
    if received != expected.notifications {
        differences.push(format!(
            "notifications are {received:?}, not {:?}",
            expected.notifications
        ));
    }
    let expected_log = expected
        .log
        .iter()
        .map(|index| {
            corpus
                .log_entries
                .get(*index)
                .cloned()
                .with_context(|| format!("the corpus has no log entry {index}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let actual_log = named(&Value::Array(log(&directory)?), base.as_deref())?;
    differences.extend(value_difference(
        Some(&Value::Array(expected_log)),
        Some(&actual_log),
        "log",
    ));
    Ok(differences)
}

/// 5.14.2: the native route gives every corpus case's status, body, rows, secrets,
/// revision, notifications and fake log.
#[tokio::test]
async fn cases_match_python() -> Result<()> {
    if std::env::var("DATABASE_URL").is_err() {
        eprintln!("DATABASE_URL unset; skipping the activation corpus");
        return Ok(());
    }
    let corpus = corpus()?;
    let python = python()?;
    let corpus = &corpus;
    let python = python.as_str();
    let results: Vec<(String, Result<Vec<String>>)> = stream::iter(&corpus.cases)
        .map(|case| async move {
            let differences = case_differences(corpus, case, &case.segment, python).await;
            (case.name.clone(), differences)
        })
        .buffer_unordered(PARALLEL_CASES)
        .collect()
        .await;
    let failures: BTreeMap<String, String> = results
        .into_iter()
        .filter_map(|(name, result)| match result {
            Ok(differences) if differences.is_empty() => None,
            Ok(differences) => Some((name, differences.join("; "))),
            Err(error) => Some((name, format!("could not run: {error:#}"))),
        })
        .collect();
    assert!(
        failures.is_empty(),
        "{} of {} cases differ from Python: {failures:#?}",
        failures.len(),
        corpus.cases.len()
    );
    Ok(())
}

/// 5.14.3: a segment whose decoding holds `/` matches no Python route, so it is not claimed;
/// a percent-encoded name is claimed and written under its encoded segment.
#[tokio::test]
async fn path_segments_route_like_python() -> Result<()> {
    if std::env::var("DATABASE_URL").is_err() {
        eprintln!("DATABASE_URL unset; skipping the activation path cases");
        return Ok(());
    }
    let corpus = corpus()?;
    let python = python()?;
    database_case(async |db| {
        let delays = Arc::new(Mutex::new(Vec::new()));
        let home = tempfile::tempdir()?;
        let family = RuntimeFamily::with_host(
            super::common::pool(&db.url)?,
            home.path().to_owned(),
            host(Vec::new(), home.path().join("codex-home"), &delays),
        );
        assert!(
            !claims(&family, &parts("a%2Fb")?),
            "a segment decoding to a/b is Python's 404"
        );
        assert!(
            claims(&family, &parts("%63orpus")?),
            "a percent-encoded name is the native route's"
        );
        Ok(())
    })
    .await?;
    // `%63orpus` decodes to `corpus`, so Python's answer to it is the corpus row's.
    let case = row(&corpus, "tool_chat_false")?;
    let differences = case_differences(&corpus, case, "%63orpus", &python).await?;
    assert!(
        differences.is_empty(),
        "the percent-encoded name differs from Python: {differences:#?}"
    );
    Ok(())
}

/// A synthetic key that no other text of these requests holds eight characters of.
const KEY: &str = "sk-Wq4Nz8Tc3Lm6Rv1Y";
/// The most characters of [`KEY`] in a row that an answer may show.
const KEY_WINDOW: usize = 8;

/// Whether `shown` holds [`KEY_WINDOW`] characters of [`KEY`] in a row.
fn shows_part_of_key(shown: &str) -> bool {
    let characters: Vec<char> = KEY.chars().collect();
    characters
        .windows(KEY_WINDOW)
        .any(|window| shown.contains(&window.iter().collect::<String>()))
}

/// A valid chat request at `revision` carrying [`KEY`], with `changes` applied.
fn keyed_request(revision: i64, changes: &Value) -> Value {
    let mut request = json!({
        "expected_revision": revision,
        "protocol": "openai-compatible",
        "wire_api": "chat-completions",
        "api_base": UNUSED_BASE,
        "model": "synthetic-model",
        "api_key": KEY,
        "tool_chat": true,
    });
    if let (Some(request), Some(changes)) = (request.as_object_mut(), changes.as_object()) {
        for (member, value) in changes {
            if value.is_null() {
                request.remove(member);
            } else {
                request.insert(member.clone(), value.clone());
            }
        }
    }
    request
}

/// Python's FastAPI validation echoes an invalid request, key included. The native route
/// answers each invalid request carrying a key with a 422 that shows no part of it: the
/// body-parse refusals and the endpoint-validation failures.
#[tokio::test]
async fn invalid_requests_never_show_the_key() -> Result<()> {
    database_case(async |db| {
        let temporary = tempfile::tempdir()?;
        let directory = temporary.path().canonicalize()?;
        std::fs::create_dir(directory.join("store"))?;
        let hub = Hub::open(db, &directory.join("store")).await?;
        let state = State {
            revision: 1,
            rows: Vec::new(),
            secrets: Vec::new(),
        };
        hub.seed(&state).await?;
        hub.publish(&state, state.revision, &[], &Map::new())
            .await?;
        let delays = Arc::new(Mutex::new(Vec::new()));
        let family = started(&hub, host(Vec::new(), directory.join("home"), &delays)).await?;

        let mut shown = Vec::new();
        for (label, changes) in [
            // Null removes a member.
            ("missing model", json!({"model": null})),
            ("unknown member", json!({"extra": true})),
            ("revision boolean", json!({"expected_revision": true})),
            ("protocol case", json!({"protocol": "VLLM"})),
            ("tool_chat two", json!({"tool_chat": 2})),
            ("blank api_base", json!({"api_base": "   "})),
            (
                "api_base not http",
                json!({"api_base": "ftp://endpoint.invalid/v1"}),
            ),
            ("empty model", json!({"model": ""})),
            (
                "responses with another protocol",
                json!({"wire_api": "responses", "protocol": "ollama"}),
            ),
        ] {
            let body = keyed_request(state.revision, &changes).to_string();
            let response = call(&family, request("corpus", body.into_bytes())?).await;
            let status = response.status();
            // The raw body is scanned as sent, and again as decoded, so neither a body that
            // is not JSON nor a member a decoder would drop can hide the key.
            let raw = response.into_body().collect().await?.to_bytes();
            let decoded = serde_json::from_slice::<Value>(&raw).ok();
            let shows = shows_part_of_key(&String::from_utf8_lossy(&raw))
                || decoded
                    .as_ref()
                    .is_some_and(|value| shows_part_of_key(&value.to_string()));
            if status != StatusCode::UNPROCESSABLE_ENTITY || shows || decoded.is_none() {
                shown.push((label, status.as_u16(), shows, decoded.is_some()));
            }
        }
        assert_eq!(
            shown,
            Vec::<(&str, u16, bool, bool)>::new(),
            "each invalid request is a JSON 422 that shows no part of the key: \
             (case, status, shows key, is JSON)"
        );
        Ok(())
    })
    .await
}

/// A proxied check of `case`'s request against `status` and `body`.
async fn check(
    family: &RuntimeFamily,
    case: &Case,
    base: &str,
    status: u16,
    body: &Value,
) -> Result<ProxiedCheck> {
    let request = case.request.bytes(base)?;
    let response = body.to_string().replace("{base}", base);
    Ok(<RuntimeFamily as RouteFamily<()>>::check_proxied(
        family,
        &parts(&case.segment)?,
        &request,
        StatusCode::from_u16(status)?,
        response.as_bytes(),
    )
    .await)
}

/// `state` with the stored value of `key` replaced by `value`.
fn tampered(state: &State, key: &str, value: &str) -> Result<State> {
    let mut state = state.clone();
    let row = state
        .rows
        .iter_mut()
        .find(|row| row.0 == key)
        .with_context(|| format!("the state has no row {key}"))?;
    row.1 = value.to_owned();
    Ok(state)
}

/// 5.14.4: `check_proxied` verifies a Python-committed activation and a pre-probe Python 422,
/// reports a tampered evidence row and a differing 422 body as mismatches (a member only
/// Python's 422 has is reported at native's containing object), skips a probe 422
/// and a moved revision, and starts no fake.
#[tokio::test]
async fn proxied_activations_are_checked() -> Result<()> {
    let corpus = corpus()?;
    let corpus = &corpus;
    database_case(async |db| {
        let python = python()?;
        let temporary = tempfile::tempdir()?;
        let directory = temporary.path().canonicalize()?;
        let empty = json!({"codex": [], "http": []});
        let env = environment(&corpus.base_env, &empty, &directory, &python)?;
        // A fake endpoint is listening, so a chat probe would reach it and leave a log.
        let (mut server, base) = serve(&python, &directory).await?;
        let hub = Hub::open(db, &directory.join("store")).await?;
        let delays = Arc::new(Mutex::new(Vec::new()));
        let family = started(&hub, host(env, directory.join("home"), &delays)).await?;

        // Each check meets the state the proxied answer left: the committed rows for a 200,
        // the rows before the request for any other answer.
        let committed = |name: &str| -> Result<(Case, State)> {
            let case = row(corpus, name)?.clone();
            let state = case.expected.state().filled(&base);
            Ok((case, state))
        };
        let before = |name: &str| -> Result<(Case, State)> {
            let case = row(corpus, name)?.clone();
            let state = case.before.filled(&base);
            Ok((case, state))
        };
        let evidence = format!("{PREFIX}.probed_json");
        let mut checks: Vec<(&str, Case, State, u16, Value)> = Vec::new();
        for (label, (case, state)) in [
            ("committed activation", committed("tool_chat_false")?),
            (
                "committed activation with a new key",
                committed("changed_key_is_written")?,
            ),
            ("missing key", before("responses_without_key")?),
            ("invalid api_base", before("api_base_blank")?),
            ("invalid name", before("name_not_allowed")?),
            ("invalid body", before("body_not_json")?),
            ("probe 422", before("chat_text_authentication_status")?),
            ("stale revision 409", before("stale_revision_after_probe")?),
        ] {
            let (status, body) = (case.expected.status, case.expected.body.clone());
            checks.push((label, case, state, status, body));
        }
        let (case, state) = committed("tool_chat_false")?;
        let flipped = state
            .rows
            .iter()
            .find(|row| row.0 == evidence)
            .map_or("true", |row| if row.1 == "true" { "false" } else { "true" });
        let state = tampered(&state, &evidence, flipped)?;
        let (status, body) = (case.expected.status, case.expected.body.clone());
        checks.push(("tampered evidence row", case, state, status, body));
        let (case, state) = before("api_base_blank")?;
        let differing = json!({"detail": "a differing validation answer"});
        checks.push(("differing 422 body", case, state, 422, differing));
        // A member only Python's body has, named to sort before every native member, so the
        // first difference lands on it.
        let python_only = "!python-only-member";
        let (case, state) = before("api_base_blank")?;
        let mut extended = case.expected.body.clone();
        extended
            .as_object_mut()
            .context("the corpus 422 body is an object")?
            .insert(python_only.into(), json!("python only"));
        checks.push(("Python-only 422 member", case, state, 422, extended));
        let (case, mut state) = before("api_base_blank")?;
        state.revision += 1;
        let (status, body) = (case.expected.status, case.expected.body.clone());
        checks.push(("moved revision", case, state, status, body));

        let mut actual = Vec::new();
        let mut pointers = Vec::new();
        for (label, case, state, status, body) in &checks {
            hub.seed(state).await?;
            hub.publish(state, state.revision, &[], &Map::new()).await?;
            let checked = check(&family, case, &base, *status, body).await?;
            let kind = match checked {
                ProxiedCheck::Verified => "Verified",
                ProxiedCheck::Mismatch(pointer) => {
                    pointers.push((*label, pointer));
                    "Mismatch"
                }
                ProxiedCheck::Skipped => "Skipped",
            };
            actual.push((*label, kind));
        }
        server.kill().await?;
        let left = end_fakes(&lines(directory.join("pids"))?).await?;

        assert_eq!(
            actual,
            [
                ("committed activation", "Verified"),
                ("committed activation with a new key", "Verified"),
                ("missing key", "Verified"),
                ("invalid api_base", "Verified"),
                ("invalid name", "Verified"),
                ("invalid body", "Verified"),
                ("probe 422", "Skipped"),
                ("stale revision 409", "Skipped"),
                ("tampered evidence row", "Mismatch"),
                ("differing 422 body", "Mismatch"),
                ("Python-only 422 member", "Mismatch"),
                ("moved revision", "Skipped"),
            ]
        );
        // A mismatch names native's containing object, never a member Python alone supplied.
        let reported = pointers
            .iter()
            .find(|(label, _)| *label == "Python-only 422 member")
            .map(|(_, pointer)| pointer.as_str());
        assert_eq!(reported, Some(""));
        assert!(
            pointers
                .iter()
                .all(|(_, pointer)| !pointer.contains(python_only)),
            "a mismatch echoed Python's member: {pointers:?}"
        );
        assert_eq!(
            log(&directory)?,
            Vec::<Value>::new(),
            "a check reached a fake"
        );
        assert!(
            lines(directory.join("codex-pids"))?.is_empty(),
            "a check started codex"
        );
        assert!(left.is_empty(), "fakes were left running: {left:?}");
        assert!(delays.lock().expect("no sleep panicked").is_empty());
        Ok(())
    })
    .await
}

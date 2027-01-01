//! HTTP claims through the production Tasks family and real admission: every recorded case, and a
//! claim by a session that edited files before it claimed.

use std::process::Command;

use anyhow::{Context, Result, ensure};
use axum::http::StatusCode;
use gobby_core::family::{FramePublisher, PublishRefused};
use gobby_core::hub_identity::{system_session_external_id, system_session_id};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::family_start::{PrepareInputs, prepare};
use gobby_daemon::front_door::admission::cookie::SessionCookieVerifier;
use gobby_ingress::family::{HOOKS_FAMILY, HooksFamily};
use gobby_tasks::family::{TasksActivation, TasksFamily};
use time::OffsetDateTime;

use super::close_replay::Unpublished;
use super::*;
use crate::http_replay::db_delta::{Row, table_delta};
use crate::http_replay::normalize::{Window, normalize_document};

const FENCE: &str = "task-claim-corpus-replay";
const COOKIE: &str = "0b5f6c0e7d1a4e2f9c3b8a7d6e5f4c3b";
/// The sessions a case's principals become, in `#N` order.
const SESSIONS: [&str; 2] = [
    "7f000000-0000-4000-8000-000000000071",
    "7f000000-0000-4000-8000-000000000072",
];
const PROJECT: &str = "7f000000-0000-4000-8000-000000000073";
const TASK: &str = "7f000000-0000-4000-8000-000000000074";

/// Keeps every published message.
#[derive(Default)]
struct Recorder(Mutex<Vec<Value>>);

impl Recorder {
    fn task_events(&self) -> Vec<Value> {
        let events = self.0.lock().expect("recorded messages");
        events
            .iter()
            .filter(|event| event["type"] == "task_event")
            .cloned()
            .collect()
    }
}

impl FramePublisher for Recorder {
    fn publish_frames(&self, event: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        self.0
            .lock()
            .expect("recorded messages")
            .push(event.clone());
        Ok(())
    }
}

/// The front door over one database, with the production Tasks family and no Python behind it.
struct Door {
    door: FrontDoor,
    url: String,
    pool: Arc<Pool>,
    frames: Arc<Recorder>,
    registry: Arc<BrowserTestingRegistry>,
    _home: tempfile::TempDir,
}

impl Door {
    /// Inserts the rows every case shares, then starts the families.
    async fn open(url: &str, project: &str, name: &str) -> Result<Self> {
        let pool = Pool::build(
            url,
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-task-claim-corpus-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let machine = MACHINE.parse()?;
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO projects (id, name) VALUES ('{project}', '{name}');
                 INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ('{FENCE}', 1, 'fixture');
                 INSERT INTO users (id, email, name, password_hash)
                 VALUES ('{USER}', 'claim@example.invalid', 'claim fixture', 'unused');
                 INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{USER}');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                 VALUES ('{}', '{}', '{MACHINE}', 'system', '{project}', 1000, 'active');",
                system_session_id(machine),
                system_session_external_id(machine),
            ))
            .await?;
        let pool = Arc::new(pool.with_fence(WriteFence::new(FENCE, 1)));
        let home = tempfile::tempdir()?;
        // Each door starts its own families, so tests in one process share no binding.
        let hooks = HooksFamily::<FrontDoorState>::new(|state| state.context.as_ref());
        let tasks = TasksFamily::production(TasksActivation::Close);
        let families: Vec<&'static dyn RouteFamily<FrontDoorState>> =
            vec![Box::leak(Box::new(hooks)), Box::leak(Box::new(tasks))];
        let routes = BTreeMap::from([
            (HOOKS_FAMILY.to_owned(), RouteBackend::Native),
            (TASKS.to_owned(), RouteBackend::Native),
        ]);
        let mut extensions = ContextExtensions::new();
        gobby_daemon::install_assignment_notifier(
            &mut extensions,
            &pool,
            Some(MACHINE),
            #[cfg(unix)]
            gobby_daemon::lifecycle::worker_ops::WorkerOps::new(watch::channel(None).1),
        );
        let frames = Arc::new(Recorder::default());
        let prepared = prepare(PrepareInputs {
            serve_pool: Some(Arc::clone(&pool)),
            home: home.path().to_path_buf(),
            routes: routes.clone(),
            publisher: frames.clone(),
            backend: None,
            lease: None,
            epoch_source: Arc::new(Unpublished),
            cpu_count: 4,
            families: families.clone(),
            extensions,
            startup: None,
        })
        .await
        .map_err(|error| anyhow::anyhow!("starting claim replay families: {error:?}"))?;
        let auth = AuthState::new(
            FENCE.to_owned(),
            Some(Arc::new(OperatorKeys {
                hash: api_key_format::hash(&operator_key()),
            })),
            PathBuf::new(),
        )
        .map_err(|error| anyhow::anyhow!("claim replay auth: {error:?}"))?;
        let registry = Arc::new(BrowserTestingRegistry::default());
        let hub = Arc::new(Hub);
        let mut state =
            FrontDoorState::new("127.0.0.1:9".parse()?, BackendState::Down, Arc::new(auth))
                .with_session_cookies(Arc::new(SessionCookieVerifier::new(Arc::clone(&pool))))
                .with_agent_authority(hub.clone())
                .with_browser_testing(BrowserTestingOwner::Native, Arc::clone(&registry), hub);
        state.context = Arc::new(prepared.ctx);
        let table = RouteTable::new(&families, &routes, &state);
        Ok(Self {
            door: FrontDoor::new(state, table),
            url: url.to_owned(),
            pool,
            frames,
            registry,
            _home: home,
        })
    }

    async fn sql(&self, statements: &str) -> Result<()> {
        Ok(self.pool.get().await?.batch_execute(statements).await?)
    }

    async fn session(&self, project: &str, external: &str, seq_num: usize) -> Result<()> {
        let id = SESSIONS.get(seq_num - 1).context("a fixture session")?;
        self.sql(&format!(
            "INSERT INTO sessions (id, external_id, project_id, machine_id, source, status, seq_num)
             VALUES ('{id}', '{external}', '{project}', '{MACHINE}', 'claude', 'active', {seq_num})"
        ))
        .await
    }

    /// Applies a recorded case's seed steps in order.
    async fn seed(&self, case: &str, record: &Value, project: &str) -> Result<()> {
        let mut principals = 0;
        for step in record["seed"].as_array().context("recorded seed")? {
            if let Some(principal) = step.get("principal") {
                ensure!(
                    principal["kind"] == "session",
                    "unexpected claim principal: {principal}"
                );
                let label = principal["label"].as_str().context("principal label")?;
                principals += 1;
                self.session(project, &format!("{case}/{label}"), principals)
                    .await?;
            } else if let Some(file) = step["sql"].as_str() {
                // A seed may create a trigger, which the fenced pool's role may not.
                let statements = std::fs::read_to_string(v3_dir().join("seeds").join(file))?;
                let url = self.url.clone();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    connect_readwrite_without_grant(&url)?.batch_execute(&statements)?;
                    Ok(())
                })
                .await??;
            } else if let Some(request) = step.get("http") {
                let credential = request["credential"].as_str().context("seed credential")?;
                let answer = self.send(request, credential, project).await?;
                ensure!(
                    answer.status() == StatusCode::OK,
                    "the seed request answered {}",
                    answer.status()
                );
            } else {
                ensure!(
                    step["project"] == json!({}),
                    "unexpected claim seed step: {step}"
                );
            }
        }
        if record["credential"] == "cookie:holder" {
            self.sql(&format!(
                "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at, remember_me)
                 VALUES (gen_random_uuid(), '{USER}', '{}', now() + interval '5 minutes', false)",
                api_key_format::hash(COOKIE)
            ))
            .await?;
        }
        Ok(())
    }

    /// Sends one recorded request with the credential its name stands for.
    async fn send(
        &self,
        invocation: &Value,
        credential: &str,
        project: &str,
    ) -> Result<Response<Body>> {
        let mut request = Request::builder()
            .method(invocation["method"].as_str().context("recorded method")?)
            .uri(invocation["path"].as_str().context("recorded path")?)
            .header("host", HOST);
        for (name, value) in pairs(&invocation["headers"]) {
            request = request.header(name, value);
        }
        request = match credential {
            "operator" => request.header("authorization", format!("Bearer {}", operator_key())),
            "cookie:holder" | "cookie_revoked:holder" => {
                request.header("cookie", format!("gobby_session={COOKIE}"))
            }
            "invalid:bearer_garbage" => {
                request.header("authorization", "Bearer invalid-test-token")
            }
            "none" => request,
            "browser:caller" => {
                let now = now_seconds();
                let claims = AgentClaims {
                    kind: SESSION_TOKEN_KIND.to_owned(),
                    session_id: SESSIONS[0].to_owned(),
                    project_id: project.to_owned(),
                    machine_id: MACHINE.to_owned(),
                    agent_run_id: None,
                    managed_execution_id: None,
                    iat: now,
                    exp: now + TOKEN_TTL,
                };
                request.header(
                    "cookie",
                    format!("gobby_session={}", self.registry.mint(USER, &claims)),
                )
            }
            other => anyhow::bail!("unexpected claim credential {other}"),
        };
        let body = if invocation["body"].is_null() {
            Body::empty()
        } else {
            request = request.header("content-type", "application/json");
            Body::from(invocation["body"].to_string())
        };
        let answer = self
            .door
            .handle(request.body(body)?, PEER.parse()?, false)
            .await;
        Ok(answer.map(Body::new))
    }

    /// The recorded columns of every row of one delta table.
    async fn snapshot(&self, entry: &Value) -> Result<Vec<Row>> {
        let table = entry["table"].as_str().context("delta table")?;
        ensure!(
            [
                "tasks",
                "session_tasks",
                "task_lifecycle_events",
                "inter_session_messages"
            ]
            .contains(&table),
            "unexpected claim delta table {table}"
        );
        let columns: Vec<String> = serde_json::from_value(entry["columns"].clone())?;
        let order: Vec<String> = match entry.get("order_by") {
            Some(order) => serde_json::from_value(order.clone())?,
            None => serde_json::from_value(entry["key"].clone())?,
        };
        let rows = self
            .pool
            .get()
            .await?
            .query(
                &format!(
                    "SELECT (SELECT jsonb_object_agg(field.key, field.value)
                             FROM jsonb_each(to_jsonb(image)) AS field
                             WHERE field.key = ANY($1::text[]))
                     FROM {table} AS image ORDER BY {}",
                    order.join(", ")
                ),
                &[&columns],
            )
            .await?;
        rows.iter()
            .map(|row| {
                let mut image: Row = serde_json::from_value(row.get(0))?;
                // Ids are labelled in reading order, so a row keeps the recorded column order.
                columns
                    .iter()
                    .map(|column| {
                        let value = image.remove(column).with_context(|| {
                            format!("the {table} delta omitted the recorded column {column}")
                        })?;
                        Ok((column.clone(), value))
                    })
                    .collect()
            })
            .collect()
    }

    async fn snapshots(&self, entries: &[Value]) -> Result<Vec<Vec<Row>>> {
        let mut images = Vec::new();
        for entry in entries {
            images.push(self.snapshot(entry).await?);
        }
        Ok(images)
    }

    /// Claims [`TASK`] as the operator for one fixture session, by its `#N` reference.
    async fn claim(&self, session: &str) -> Result<(StatusCode, Value)> {
        let request = json!({
            "method": "POST",
            "path": format!("/api/tasks/{TASK}/claim"),
            "headers": {"X-Gobby-Project-Id": PROJECT},
            "body": {"session_id": session},
        });
        let answer = self.send(&request, "operator", PROJECT).await?;
        let status = answer.status();
        let bytes = answer.into_body().collect().await?.to_bytes();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
        Ok((status, body))
    }

    async fn owner(&self) -> Result<Option<String>> {
        Ok(self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&TASK],
            )
            .await?
            .get(0))
    }

    async fn variables(&self, session: &str) -> Result<Value> {
        Ok(self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
                &[&session],
            )
            .await?
            .get(0))
    }
}

/// One document under its declared rules, as the recorder stored it.
fn normalized(
    mut document: Value,
    declared: &Value,
    mask: &Value,
    window: &Window,
) -> Result<Value> {
    let (collections, fields) = document_rules(declared.as_object().into_iter().flatten())?;
    sort_collections(&mut document, &collections)?;
    Ok(normalize_document(&document, mask, &fields, window)?)
}

async fn replay(url: &str, case: &str, record: &Value) -> Result<()> {
    let start = OffsetDateTime::now_utc();
    let invocation = &record["request"];
    let project = invocation["headers"]["X-Gobby-Project-Id"]
        .as_str()
        .context("recorded project")?;
    let door = Door::open(url, project, case).await?;
    door.seed(case, record, project).await?;

    let none = Vec::new();
    let entries = record["db_delta"].as_array().unwrap_or(&none);
    let before = door.snapshots(entries).await?;
    door.frames.0.lock().expect("recorded messages").clear();
    let credential = record["credential"]
        .as_str()
        .context("recorded credential")?;
    let answer = door.send(invocation, credential, project).await?;
    let after = door.snapshots(entries).await?;
    let window = Window {
        start,
        end: OffsetDateTime::now_utc(),
    };

    let (head, body) = answer.into_parts();
    let bytes = body.collect().await?.to_bytes();
    let body =
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
    let recorded = &record["response"];
    ensure!(
        json!(head.status.as_u16()) == recorded["status"],
        "answered {} {body}, recorded {}",
        head.status,
        recorded["status"]
    );
    for (name, value) in pairs(&recorded["headers"]) {
        let sent = head.headers.get(&name).and_then(|sent| sent.to_str().ok());
        ensure!(
            sent == Some(value.as_str()),
            "header {name} is {sent:?}, recorded {value}"
        );
    }
    let actual = normalized(
        json!({"response": {"body": body}}),
        &record["normalizers"],
        &record["mask"],
        &window,
    )?;
    ensure!(
        actual["response"]["body"] == recorded["body"],
        "answered {}\nrecorded {}",
        actual["response"]["body"],
        recorded["body"]
    );
    for ((entry, before), after) in entries.iter().zip(&before).zip(&after) {
        let delta = table_delta(before, after, entry, &window)
            .map_err(|error| anyhow::anyhow!("reading the {} delta: {error:?}", entry["table"]))?;
        ensure!(
            delta == entry["recorded"],
            "{} changed by {delta}\nrecorded {}",
            entry["table"],
            entry["recorded"]
        );
    }
    for effect in record["side_effects"].as_array().into_iter().flatten() {
        ensure!(
            effect["channel"] == "ws_publish"
                && effect["match"] == json!({"types": ["task_event"]}),
            "unexpected claim side effect: {effect}"
        );
        let frames = door
            .frames
            .task_events()
            .into_iter()
            .map(|frame| normalized(frame, &effect["normalizers"], &json!([]), &window))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            json!(frames) == effect["recorded"],
            "published {}\nrecorded {}",
            json!(frames),
            effect["recorded"]
        );
    }
    Ok(())
}

fn replay_all(cases: &[&str]) -> Result<()> {
    let mut failures = Vec::new();
    for case in cases {
        let run = run_database();
        let result = runtime().block_on(replay(run.url(), case, &recording(case)));
        run.teardown()?;
        if let Err(error) = result {
            failures.push(format!("{case}: {error:#}"));
        }
    }
    ensure!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

/// The requests admission answers, before any claim is read.
#[test]
fn claim_replays_recorded_admission() -> Result<()> {
    replay_all(&[
        "tasks_http_claim_browser",
        "tasks_http_claim_cookie_revoked",
        "tasks_http_claim_invalid_bearer_garbage",
        "tasks_http_claim_none",
        "tasks_http_claim_preflight",
    ])
}

/// The requests the claim route answers, with their rows, notices and published events.
#[test]
fn claim_replays_recorded_answers() -> Result<()> {
    replay_all(&[
        "tasks_http_authority_http_operator_claim",
        "tasks_http_claim_already_claimed",
        "tasks_http_claim_closed",
        "tasks_http_claim_cookie",
        "tasks_http_claim_cookie_foreign_origin",
        "tasks_http_claim_escalated",
        "tasks_http_claim_force",
        "tasks_http_claim_missing",
        "tasks_http_claim_notification_failed_warning",
        "tasks_http_claim_ok",
        "tasks_http_claim_unknown_session",
    ])
}

/// Runs `git` in `directory` without any user or system configuration.
fn git(directory: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(directory)
        .args(args)
        .env_clear()
        .envs(std::env::var("PATH").map(|path| ("PATH", path)))
        .envs([
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_AUTHOR_NAME", "Synthetic Claimer"),
            ("GIT_AUTHOR_EMAIL", "claimer@example.test"),
            ("GIT_COMMITTER_NAME", "Synthetic Claimer"),
            ("GIT_COMMITTER_EMAIL", "claimer@example.test"),
        ])
        .output()?;
    ensure!(
        output.status.success(),
        "fixture git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

/// Runs `test` against one open task and two sessions of a project whose checkout is a real Git
/// repository. Session `#1` wrote `kept.rs` and `changed.rs` before any claim, and something else
/// rewrote `changed.rs` since.
fn with_pending_edits(test: impl AsyncFnOnce(&Door, &str) -> Result<()>) -> Result<()> {
    let run = run_database();
    let result = runtime().block_on(async {
        let door = Door::open(run.url(), PROJECT, "claim-adoption").await?;
        for seq_num in 1..=SESSIONS.len() {
            door.session(PROJECT, &format!("claimer-{seq_num}"), seq_num)
                .await?;
        }
        let checkout = tempfile::tempdir()?;
        let root = checkout.path().canonicalize()?;
        git(&root, &["init", "--initial-branch=main"])?;
        for name in ["kept.rs", "changed.rs"] {
            std::fs::write(root.join(name), b"committed\n")?;
        }
        git(&root, &["add", "."])?;
        git(&root, &["commit", "-m", "Synthetic base"])?;
        std::fs::write(root.join("kept.rs"), b"edited before the claim\n")?;
        std::fs::write(root.join("changed.rs"), b"changed since\n")?;
        let digest = git(&root, &["hash-object", "--no-filters", "kept.rs"])?;
        let record = json!({"digest": digest.trim(), "edited_at": 1.0});
        let root = root.to_str().context("fixture checkout path")?;
        let client = door.pool.get().await?;
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &PROJECT, &root],
            )
            .await?;
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, path_cache)
                 VALUES ($1::text::uuid, $2::text::uuid, 'Synthetic edited task', 1, '1')",
                &[&TASK, &PROJECT],
            )
            .await?;
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
                &[
                    &SESSIONS[0],
                    &json!({
                        "session_unclaimed_edits": {
                            root: {"kept.rs": record, "changed.rs": record}
                        },
                        "session_dirty_file_checkouts": {root: ["changed.rs", "kept.rs"]},
                    }),
                ],
            )
            .await?;
        drop(client);
        test(&door, root).await
    });
    run.teardown()?;
    result
}

#[test]
fn claim_adopts_the_unchanged_edits_made_before_it() -> Result<()> {
    with_pending_edits(async |door, root| {
        let (status, body) = door.claim("#1").await?;
        ensure!(status == StatusCode::OK, "claim answered {status} {body}");
        ensure!(
            body["claimed_by_session_id"] == SESSIONS[0],
            "claimed {body}"
        );
        let variables = door.variables(SESSIONS[0]).await?;
        ensure!(
            variables["task_edited_file_checkouts"][TASK] == json!({root: ["kept.rs"]})
                && variables["session_unclaimed_edits"] == Value::Null
                && variables["claimed_tasks"].get(TASK).is_some(),
            "the claim left {variables}"
        );
        Ok(())
    })
}

/// A refused claim keeps the edits pending for the next one.
#[test]
fn claim_refused_for_its_owner_leaves_the_edits_pending() -> Result<()> {
    with_pending_edits(async |door, _root| {
        let (status, body) = door.claim("#2").await?;
        ensure!(status == StatusCode::OK, "holder claim: {status} {body}");
        let pending = door.variables(SESSIONS[0]).await?;
        let (status, body) = door.claim("#1").await?;
        ensure!(
            status == StatusCode::BAD_REQUEST
                && body["detail"]
                    == format!(
                        "Task {TASK} is already claimed by session '{}'",
                        SESSIONS[1]
                    ),
            "claim answered {status} {body}"
        );
        ensure!(
            door.owner().await?.as_deref() == Some(SESSIONS[1]),
            "the refused claim moved the task"
        );
        ensure!(
            door.variables(SESSIONS[0]).await? == pending,
            "the refused claim changed the session's ledger"
        );
        Ok(())
    })
}

/// The route asks for a session of the project, not for a live one.
#[test]
fn claim_accepts_a_session_that_is_not_active() -> Result<()> {
    with_pending_edits(async |door, _root| {
        door.sql(&format!(
            "UPDATE sessions SET status = 'expired' WHERE id = '{}'",
            SESSIONS[1]
        ))
        .await?;
        let (status, body) = door.claim("#2").await?;
        ensure!(status == StatusCode::OK, "claim answered {status} {body}");
        ensure!(
            door.owner().await?.as_deref() == Some(SESSIONS[1]),
            "the claim did not take the task"
        );
        Ok(())
    })
}

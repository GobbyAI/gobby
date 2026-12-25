//! The native `send_attachment` and `send_operator_attachment` tools answer as Python's do
//! (`src/gobby/mcp_proxy/tools/communications.py`, `send_attachment`;
//! `src/gobby/mcp_proxy/tools/communications_reports.py`, `send_operator_attachment`), over a
//! recording send seam, an operator directory backed by the isolated run database, and temp
//! dirs standing for the project checkout, its worktrees and the caller's agent workspace.
//!
//! Recorded cases: `comms_mcp_send_attachment`, `comms_mcp_send_operator_attachment`,
//! `comms_ext_mcp_send_attachment_ok` and `comms_ext_mcp_send_operator_attachment_ok` (with
//! its seed). A recorded `@checkout@` stands for the planted checkout, and the recorded
//! `operator_project_id` for the fixture's project.
//!
//! A success is the payload without `success`, which the gateway adds; every refusal is
//! Python's own dict.

#[path = "common/captures.rs"]
mod captures;
#[path = "common/attachment_send.rs"]
mod fakes;
#[path = "common/hub.rs"]
mod hub;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use fakes::{FakeSend, rows_for_mcp_result, slack_rows};
use gobby_comms::attachment_send::operator::{
    DAEMON_RUN_REFUSED, DirectoryCall, DirectoryError, InstalledAgent, NOT_PERMITTED_ON_CHANNEL,
    OperatorDirectory,
};
use gobby_comms::attachment_send::tools::{SendAttachmentTools, send_answer};
use gobby_comms::attachment_send::{
    AttachmentOutcome, MANAGER_UNAVAILABLE, OUTCOME_UNKNOWN, SESSION_MISMATCH, SendError,
    WORKSPACE_STORE_UNAVAILABLE,
};
use gobby_comms::model::ChannelConfig;
use gobby_comms::store;
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use hub::{Fixture, PROJECT};
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use uuid::Uuid;

const SERVER: &str = "gobby-communications";
const SEND: &str = "send_attachment";
const OPERATOR: &str = "send_operator_attachment";

const MISSING_RECORDED: &str =
    include_str!("../../../tests/contracts/v3/comms_mcp_send_attachment.json");
const OPERATOR_REFUSED_RECORDED: &str =
    include_str!("../../../tests/contracts/v3/comms_mcp_send_operator_attachment.json");
const SEND_OK_RECORDED: &str =
    include_str!("../../../tests/contracts/v3/comms_ext_mcp_send_attachment_ok.json");
const OPERATOR_OK_RECORDED: &str =
    include_str!("../../../tests/contracts/v3/comms_ext_mcp_send_operator_attachment_ok.json");
const OPERATOR_OK_SEED: &str =
    include_str!("../../../tests/contracts/v3/seeds/comms_ext_mcp_send_operator_attachment_ok.sql");
const MANIFEST: &str = include_str!("../../../tests/contracts/v3/manifest.json");

/// The failure of a hub-backed case run with no isolated test hub configured. It names the
/// missing configuration and prints no address.
const HUB_REQUIRED: &str = "these hub-backed cases need the isolated test hub: set DATABASE_URL \
    to the isolated gobby_test hub before running this binary";

/// The fixture's machine: the local machine the tools are built for.
const MACHINE: &str = "7c1d2e3f-0000-4000-8000-0000000000c2";
const OWNER: &str = "7c1d2e3f-0000-4000-8000-0000000000c1";
const OTHER_MACHINE: &str = "7c1d2e3f-0000-4000-8000-0000000000c4";
const OTHER_PROJECT: &str = "7c1d2e3f-0000-4000-8000-0000000000d3";
const TELEGRAM_CHANNEL: &str = "5b0c7a1e-3f2d-4c8a-9e61-0c0a0c0a0002";

/// The calling seat, with the recorded seat's definition (no grant).
const SEAT: &str = "5e55e55e-0000-4000-8000-000000000021";
const SEAT_SEQ: i32 = 21;
/// Another session of the project.
const OTHER: &str = "5e55e55e-0000-4000-8000-000000000022";
const OTHER_SEQ: i32 = 22;
/// The operator seat, with the recorded operator definition (the grant).
const OPERATOR_SEAT: &str = "5e55e55e-0000-4000-8000-000000000023";
const OPERATOR_SEQ: i32 = 23;

const SEND_DESCRIPTION: &str = "Send an existing local file to a communication channel. The \
    file must be inside the project checkout, one of its active or stale registered worktrees, \
    or the calling session's own agent workspace folder. session_id defaults to the \
    authenticated caller and cannot identify another session.";
const OPERATOR_DESCRIPTION: &str = "Send an existing workspace file directly to the enrolled \
    operator's Telegram DM. Requires an explicit operator_messaging grant in the installed \
    agent definition. Takes no destination and preserves conversation attachment state.";

fn dead_pool() -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        "postgresql://comms-test@127.0.0.1:1/comms_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-comms-attachment".into(),
            acquire_timeout: Duration::from_millis(100),
        },
    )?))
}

fn canonical(path: &Path) -> Result<PathBuf> {
    Ok(std::fs::canonicalize(path)?)
}

fn text(path: &Path) -> String {
    path.display().to_string()
}

fn case(recorded: &str) -> Result<Value> {
    Ok(serde_json::from_str(recorded)?)
}

fn session_context(session: &str) -> ToolContext {
    ToolContext {
        session_id: Some(session.to_owned()),
        project_id: Some(PROJECT.to_owned()),
        machine_id: Some(MACHINE.to_owned()),
        caller: Some(ToolCaller::Session {
            session_id: session.to_owned(),
            user_id: None,
            project_id: PROJECT.to_owned(),
        }),
        ..ToolContext::default()
    }
}

/// An operator credential's call in the project: no calling session.
fn credential_context() -> ToolContext {
    ToolContext {
        project_id: Some(PROJECT.to_owned()),
        machine_id: Some(MACHINE.to_owned()),
        caller: Some(ToolCaller::ApiKey {
            user_id: OWNER.to_owned(),
        }),
        ..ToolContext::default()
    }
}

fn value_error(error: &str) -> Value {
    json!({"success": false, "error": error, "error_type": "ValueError"})
}

fn refusal(error: &str) -> Value {
    json!({"success": false, "error": error})
}

/// The fixed refusal for a path outside every root: it echoes nothing of the caller's path.
fn outside() -> Value {
    refusal("Attachment path is outside the workspace")
}

/// A directory that answers nothing and records every lookup.
#[derive(Default)]
struct EmptyDirectory {
    calls: Mutex<Vec<&'static str>>,
}

impl EmptyDirectory {
    fn calls(&self) -> Vec<&'static str> {
        self.calls
            .lock()
            .map(|calls| calls.clone())
            .unwrap_or_default()
    }

    fn none<T: Send + 'static>(&self, lookup: &'static str, value: T) -> DirectoryCall<'_, T> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(lookup);
        }
        Box::pin(async move { Ok(value) })
    }
}

impl OperatorDirectory for EmptyDirectory {
    fn caller_project<'a>(&'a self, _session_id: &'a str) -> DirectoryCall<'a, Option<String>> {
        self.none("caller_project", None)
    }
    fn agent_type<'a>(&'a self, _session_id: &'a str) -> DirectoryCall<'a, Option<Value>> {
        self.none("agent_type", None)
    }
    fn installed_agent<'a>(
        &'a self,
        _name: &'a str,
        _project_id: &'a str,
    ) -> DirectoryCall<'a, Option<InstalledAgent>> {
        self.none("installed_agent", None)
    }
    fn channels<'a>(&'a self) -> DirectoryCall<'a, Vec<ChannelConfig>> {
        self.none("channels", Vec::new())
    }
    fn active_channel<'a>(&'a self, _name: &'a str) -> DirectoryCall<'a, Option<ChannelConfig>> {
        self.none("active_channel", None)
    }
    fn identity_metadata<'a>(
        &'a self,
        _channel_id: Uuid,
        _external_user_id: &'a str,
    ) -> DirectoryCall<'a, Option<Map<String, Value>>> {
        self.none("identity_metadata", None)
    }
}

/// The operator directory a daemon would bind, over the run database and the recorded
/// startup definitions (`manifest.json`, `startup.comms_ext.definitions.agents`).
struct HubDirectory {
    pool: Arc<Pool>,
    definitions: BTreeMap<String, InstalledAgent>,
}

impl HubDirectory {
    fn new(pool: Arc<Pool>) -> Result<Self> {
        let manifest: Value = serde_json::from_str(MANIFEST)?;
        let definitions = manifest["startup"]["comms_ext"]["definitions"]["agents"]
            .as_array()
            .context("the recorded startup definitions")?
            .iter()
            .filter_map(|agent| {
                Some((
                    agent["name"].as_str()?.to_owned(),
                    InstalledAgent {
                        enabled: true,
                        operator_messaging: agent["definition"]["operator_messaging"] == true,
                    },
                ))
            })
            .collect();
        Ok(Self { pool, definitions })
    }

    async fn one<T>(&self, sql: &str, key: &str) -> Result<Option<T>, DirectoryError>
    where
        T: for<'r> tokio_postgres::types::FromSql<'r>,
    {
        let client = self.pool.get().await.map_err(|_| DirectoryError)?;
        let row = client
            .query_opt(sql, &[&key])
            .await
            .map_err(|_| DirectoryError)?;
        row.map(|row| row.try_get::<_, Option<T>>(0).map_err(|_| DirectoryError))
            .transpose()
            .map(Option::flatten)
    }
}

impl OperatorDirectory for HubDirectory {
    fn caller_project<'a>(&'a self, session_id: &'a str) -> DirectoryCall<'a, Option<String>> {
        Box::pin(self.one(
            "SELECT project_id::text FROM sessions WHERE id::text = $1",
            session_id,
        ))
    }

    fn agent_type<'a>(&'a self, session_id: &'a str) -> DirectoryCall<'a, Option<Value>> {
        Box::pin(self.one(
            "SELECT variables -> '_agent_type' FROM session_variables WHERE session_id::text = $1",
            session_id,
        ))
    }

    fn installed_agent<'a>(
        &'a self,
        name: &'a str,
        _project_id: &'a str,
    ) -> DirectoryCall<'a, Option<InstalledAgent>> {
        let agent = self.definitions.get(name).copied();
        Box::pin(async move { Ok(agent) })
    }

    fn channels<'a>(&'a self) -> DirectoryCall<'a, Vec<ChannelConfig>> {
        Box::pin(async move {
            store::list_channels(&self.pool, false)
                .await
                .map_err(|_| DirectoryError)
        })
    }

    fn active_channel<'a>(&'a self, name: &'a str) -> DirectoryCall<'a, Option<ChannelConfig>> {
        Box::pin(async move {
            Ok(store::channel_by_name(&self.pool, name)
                .await
                .map_err(|_| DirectoryError)?
                .filter(|channel| channel.enabled))
        })
    }

    fn identity_metadata<'a>(
        &'a self,
        channel_id: Uuid,
        external_user_id: &'a str,
    ) -> DirectoryCall<'a, Option<Map<String, Value>>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(|_| DirectoryError)?;
            let row = client
                .query_opt(
                    "SELECT metadata_json FROM comms_identities \
                     WHERE channel_id = $1 AND external_user_id = $2",
                    &[&channel_id, &external_user_id],
                )
                .await
                .map_err(|_| DirectoryError)?;
            Ok(row
                .and_then(|row| row.try_get::<_, Value>(0).ok())
                .and_then(|value| match value {
                    Value::Object(map) => Some(map),
                    _ => None,
                }))
        })
    }
}

/// The tools over a dead pool, for checks Python makes before any lookup.
struct Offline {
    registry: ToolRegistry,
    send: Arc<FakeSend>,
    directory: Arc<EmptyDirectory>,
}

impl Offline {
    fn open() -> Result<Self> {
        let send = Arc::new(FakeSend::sent());
        let directory = Arc::new(EmptyDirectory::default());
        let registry = ToolRegistry::new(vec![Box::new(SendAttachmentTools::new(
            dead_pool()?,
            Arc::<FakeSend>::clone(&send),
            Arc::<EmptyDirectory>::clone(&directory),
            MACHINE.to_owned(),
        ))])?;
        Ok(Self {
            registry,
            send,
            directory,
        })
    }

    async fn call(&self, tool: &str, context: ToolContext, arguments: Value) -> Result<Value> {
        self.registry
            .call(SERVER, tool, context, arguments)
            .await
            .map_err(|error| anyhow::anyhow!("{tool} failed: {error:?}"))
    }
}

/// The run database with the project's sessions, its checkout (registered through a
/// symlink) and the temp dirs the cases use.
struct Env {
    registry: ToolRegistry,
    send: Arc<FakeSend>,
    db: Fixture,
    /// Holds every temp path; `base` is its path as the OS gave it (not canonical on macOS).
    _dir: TempDir,
    base: PathBuf,
}

impl Env {
    /// Fails, rather than skipping, when no isolated test hub is configured: these cases are
    /// the hub-backed witnesses and must never pass without running.
    async fn open() -> Result<Self> {
        let Some(db) = Fixture::open().await? else {
            anyhow::bail!(HUB_REQUIRED);
        };
        db.plant_captures().await?;
        let dir = tempfile::tempdir()?;
        let base = dir.path().to_path_buf();
        for folder in ["checkout/.gobby", "outside", "workspace", "epic", "foreign"] {
            std::fs::create_dir_all(base.join(folder))?;
        }
        std::fs::write(
            base.join("checkout/.gobby/project.json"),
            br#"{"id": "7c1d2e3f-0000-4000-8000-0000000000c3", "name": "comms-store"}"#,
        )?;
        std::fs::write(base.join("checkout/notes.unknownext"), b"x")?;
        std::fs::write(base.join("outside/secret.txt"), b"x")?;
        for folder in ["workspace", "epic", "foreign"] {
            std::fs::write(base.join(folder).join("report.txt"), b"x")?;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.join("checkout"), base.join("checkout-link"))?;
        db.client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path) \
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &PROJECT, &text(&base.join("checkout-link"))],
            )
            .await?;
        db.client
            .batch_execute(&format!(
                "INSERT INTO machines (id, hostname, owner_user_id) \
                 VALUES ('{OTHER_MACHINE}', 'comms-other', '{OWNER}'); \
                 INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'comms-other');"
            ))
            .await?;
        for (session, seq, variables) in [
            (
                SEAT,
                SEAT_SEQ,
                json!({
                    "_agent_type": "synthetic-comms-seat",
                    "_agent_workspace_dir": text(&base.join("workspace")),
                    "_agent_workspace_epic_dir": text(&base.join("epic")),
                }),
            ),
            (
                OTHER,
                OTHER_SEQ,
                json!({
                    "_agent_workspace_dir": 7,
                    "_agent_workspace_epic_dir": text(&base.join("foreign")),
                }),
            ),
            (
                OPERATOR_SEAT,
                OPERATOR_SEQ,
                json!({"_agent_type": "synthetic-comms-operator"}),
            ),
        ] {
            db.client
                .execute(
                    "INSERT INTO sessions \
                       (id, external_id, machine_id, source, project_id, seq_num) \
                     VALUES ($1::text::uuid, $1, $2::text::uuid, 'test', $3::text::uuid, $4)",
                    &[&session, &MACHINE, &PROJECT, &seq],
                )
                .await?;
            db.client
                .execute(
                    "INSERT INTO session_variables (session_id, variables) \
                     VALUES ($1::text::uuid, $2::text::jsonb)",
                    &[&session, &variables.to_string()],
                )
                .await?;
        }
        let send = Arc::new(FakeSend::sent());
        let directory = Arc::new(HubDirectory::new(Arc::clone(&db.pool))?);
        let registry = ToolRegistry::new(vec![Box::new(SendAttachmentTools::new(
            Arc::clone(&db.pool),
            Arc::<FakeSend>::clone(&send),
            directory,
            MACHINE.to_owned(),
        ))])?;
        Ok(Self {
            registry,
            send,
            db,
            _dir: dir,
            base,
        })
    }

    async fn call(&self, tool: &str, context: ToolContext, arguments: Value) -> Result<Value> {
        self.registry
            .call(SERVER, tool, context, arguments)
            .await
            .map_err(|error| anyhow::anyhow!("{tool} failed: {error:?}"))
    }

    fn path(&self, relative: &str) -> String {
        text(&self.base.join(relative))
    }

    fn real(&self, relative: &str) -> Result<PathBuf> {
        canonical(&self.base.join(relative))
    }

    /// A worktree of `project` on `machine` with `status`, registered at `registered` (a path
    /// under the base); `real` is the folder its files live in.
    #[cfg(unix)]
    async fn worktree(
        &self,
        registered: &str,
        real: &str,
        project: &str,
        machine: &str,
        status: &str,
    ) -> Result<()> {
        std::fs::create_dir_all(self.base.join(real))?;
        std::fs::write(self.base.join(real).join("file.txt"), b"x")?;
        if registered != real {
            #[cfg(unix)]
            std::os::unix::fs::symlink(self.base.join(real), self.base.join(registered))?;
        }
        self.db
            .client
            .execute(
                "INSERT INTO worktrees \
                   (id, project_id, machine_id, branch_name, worktree_path, status) \
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3, $4, $5)",
                &[
                    &project,
                    &machine,
                    &registered,
                    &self.path(registered),
                    &status,
                ],
            )
            .await?;
        Ok(())
    }

    /// The recorded seed: the enrolled operator's identity with its DM, and the Telegram
    /// channel bound to the project with that operator alone in `allow_from`.
    async fn enroll_operator(&self) -> Result<()> {
        self.db.client.batch_execute(OPERATOR_OK_SEED).await?;
        self.db
            .client
            .execute(
                "UPDATE comms_channels SET config_json = config_json || \
                   jsonb_build_object('allow_from', '[\"700001\"]'::jsonb, \
                                      'operator_project_id', $1::text) \
                 WHERE id = $2::text::uuid",
                &[&PROJECT, &TELEGRAM_CHANNEL],
            )
            .await?;
        Ok(())
    }
}

/// The two tools carry Python's descriptions and parameters; neither is read-only, and the
/// operator tool takes no session, metadata or destination.
#[test]
fn descriptors_match_python() -> Result<()> {
    let offline = Offline::open()?;
    let expected = [
        (
            SEND,
            SEND_DESCRIPTION,
            &[
                "channel",
                "file_path",
                "caption",
                "session_id",
                "filename",
                "content_type",
                "metadata",
            ][..],
        ),
        (
            OPERATOR,
            OPERATOR_DESCRIPTION,
            &[
                "channel",
                "file_path",
                "caption",
                "filename",
                "content_type",
            ][..],
        ),
    ];
    for (name, description, properties) in expected {
        let tool = offline
            .registry
            .tool(SERVER, name)
            .with_context(|| format!("the native {name}"))?;
        assert_eq!(tool.description(), description, "{name}");
        assert!(!tool.read_only(), "{name}");
        let schema = tool.input_schema();
        assert_eq!(
            schema["properties"]
                .as_object()
                .map(|fields| fields.keys().cloned().collect::<BTreeSet<_>>()),
            Some(properties.iter().map(|&key| key.to_owned()).collect()),
            "{name}"
        );
        let required: BTreeSet<String> = schema["required"]
            .as_array()
            .map(|keys| {
                keys.iter()
                    .filter_map(|key| key.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(
            required,
            BTreeSet::from(["channel".to_owned(), "file_path".to_owned()]),
            "{name}"
        );
    }
    Ok(())
}

/// The recorded missing path is refused before any workspace lookup with the OSError text
/// alone. Python's recorded reply also names the caller's path cut at its first missing
/// component; the native reply drops that echo (L11).
#[tokio::test]
async fn recorded_missing_path_answers_python_oserror() -> Result<()> {
    let recorded = case(MISSING_RECORDED)?;
    let offline = Offline::open()?;
    let answer = offline
        .call(
            SEND,
            ToolContext::default(),
            recorded["invocation"]["arguments"].clone(),
        )
        .await?;
    let fixed = "Invalid attachment path: [Errno 2] No such file or directory";
    assert_eq!(answer, refusal(fixed));
    assert!(
        recorded["response"]["error"]
            .as_str()
            .is_some_and(|text| text.starts_with(fixed)),
        "the recorded Python reply carries the same OSError text"
    );
    assert!(offline.send.seen().is_empty());
    Ok(())
}

/// A path that is not a file, a missing one, a relative missing one (resolved against the
/// working directory) and one through a dangling symlink are refused before any workspace
/// lookup; no project answers the workspace refusal. No refusal text echoes any path: not
/// the caller's, the temp dir's real path, the working directory or a symlink's target.
#[cfg(unix)]
#[tokio::test]
async fn paths_are_checked_before_the_workspace() -> Result<()> {
    let offline = Offline::open()?;
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("file.txt"), b"x")?;
    std::os::unix::fs::symlink(
        dir.path().join("synthetic-absent-target"),
        dir.path().join("dangling"),
    )?;
    let folder = text(dir.path());
    assert_eq!(
        offline
            .call(
                SEND,
                ToolContext::default(),
                json!({"channel": "corpus-slack", "file_path": folder})
            )
            .await?,
        refusal("Attachment path is not a file")
    );
    let missing = text(&dir.path().join("missing/x.txt"));
    assert_eq!(
        offline
            .call(
                SEND,
                ToolContext::default(),
                json!({"channel": "corpus-slack", "file_path": missing})
            )
            .await?,
        refusal("Invalid attachment path: [Errno 2] No such file or directory")
    );
    let relative = offline
        .call(
            SEND,
            ToolContext::default(),
            json!({"channel": "corpus-slack", "file_path": "corpus-missing-rel/x.txt"}),
        )
        .await?;
    assert_eq!(
        relative,
        refusal("Invalid attachment path: [Errno 2] No such file or directory")
    );
    let cwd = std::env::current_dir()?;
    let rendered = relative.to_string();
    for base in [text(&cwd), text(&canonical(&cwd)?)] {
        assert!(!rendered.contains(&base), "{rendered}");
    }
    let dangling = text(&dir.path().join("dangling/x.txt"));
    let answer = offline
        .call(
            SEND,
            ToolContext::default(),
            json!({"channel": "corpus-slack", "file_path": dangling}),
        )
        .await?;
    assert_eq!(
        answer,
        refusal("Invalid attachment path: [Errno 2] No such file or directory")
    );
    assert!(
        !answer.to_string().contains("synthetic-absent-target"),
        "{answer}"
    );
    let file = text(&dir.path().join("file.txt"));
    assert_eq!(
        offline
            .call(
                SEND,
                ToolContext::default(),
                json!({"channel": "corpus-slack", "file_path": file})
            )
            .await?,
        refusal("Attachment workspace is unavailable")
    );
    assert!(offline.send.seen().is_empty());
    Ok(())
}

/// A checkout lookup that fails answers fixed text: no driver, address or root text.
#[tokio::test]
async fn a_failed_root_lookup_answers_fixed_text() -> Result<()> {
    let offline = Offline::open()?;
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("file.txt"), b"x")?;
    let answer = offline
        .call(
            SEND,
            session_context(SEAT),
            json!({"channel": "corpus-slack", "file_path": text(&dir.path().join("file.txt"))}),
        )
        .await?;
    assert_eq!(answer, refusal(WORKSPACE_STORE_UNAVAILABLE));
    let rendered = answer.to_string();
    for leak in [
        "127.0.0.1",
        "comms_test",
        "comms-test",
        "postgres",
        "connect",
    ] {
        assert!(!rendered.contains(leak), "{rendered}");
    }
    assert!(offline.send.seen().is_empty());
    Ok(())
}

/// The recorded operator call with no calling session: Python's registered-caller refusal,
/// with no lookup and no send.
#[tokio::test]
async fn recorded_operator_send_without_a_caller_refuses() -> Result<()> {
    let recorded = case(OPERATOR_REFUSED_RECORDED)?;
    let offline = Offline::open()?;
    let answer = offline
        .call(
            OPERATOR,
            ToolContext::default(),
            recorded["invocation"]["arguments"].clone(),
        )
        .await?;
    assert_eq!(answer, recorded["response"]);
    assert!(offline.directory.calls().is_empty());
    assert!(offline.send.seen().is_empty());
    Ok(())
}

/// A daemon-run operator send is refused with fixed text before any lookup or send, until
/// the status-report pair ports report capture and acknowledgement.
#[tokio::test]
async fn a_daemon_run_operator_send_is_refused() -> Result<()> {
    let offline = Offline::open()?;
    let context = ToolContext {
        caller: Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::unbound(),
        }),
        ..session_context(OPERATOR_SEAT)
    };
    let answer = offline
        .call(
            OPERATOR,
            context,
            json!({"channel": "corpus-telegram", "file_path": "/corpus/.gobby/reports/r.md"}),
        )
        .await?;
    assert_eq!(answer, refusal(DAEMON_RUN_REFUSED));
    assert!(offline.directory.calls().is_empty());
    assert!(offline.send.seen().is_empty());
    assert_eq!(
        DAEMON_RUN_REFUSED,
        "Operator attachments from daemon-run execution are not supported yet"
    );
    Ok(())
}

/// Python's answers to each outcome: the projection without `success` when sent; with
/// `success: false` when stored but not sent; `error_type` on the manager's `ValueError`s;
/// another exception's text alone; and the fixed texts of an absent owner or an unknown
/// outcome. A projected field the row lacks reads null.
#[test]
fn send_answers_match_python() {
    let (message, attachment) = slack_rows();
    let projected_message = json!({
        "id": "@uuid:1@",
        "status": "sent",
        "platform_message_id": "1700000000.000200",
        "content": "corpus caption",
        "error": null,
    });
    let projected_attachment = json!({
        "id": "@uuid:2@",
        "message_id": "@uuid:1@",
        "filename": "corpus-errors.txt",
        "content_type": "text/plain",
        "size_bytes": 27,
        "platform_url": null,
    });
    assert_eq!(
        send_answer(Ok(AttachmentOutcome::Sent {
            message: message.clone(),
            attachment: attachment.clone(),
        })),
        json!({"message": projected_message, "attachment": projected_attachment})
    );

    let mut failed = message.clone();
    failed.insert("status".into(), json!("failed"));
    failed.insert("error".into(), json!("sendDocument failed"));
    failed.remove("platform_message_id");
    assert_eq!(
        send_answer(Ok(AttachmentOutcome::Failed {
            message: failed,
            attachment: attachment.clone(),
            error: Some("sendDocument failed".into()),
        })),
        json!({
            "success": false,
            "message": {
                "id": "@uuid:1@",
                "status": "failed",
                "platform_message_id": null,
                "content": "corpus caption",
                "error": "sendDocument failed",
            },
            "attachment": projected_attachment,
        })
    );
    assert_eq!(
        send_answer(Ok(AttachmentOutcome::NotFound(
            "Channel 'corpus-missing' not found or not active".into()
        ))),
        json!({
            "success": false,
            "error": "Channel 'corpus-missing' not found or not active",
            "error_type": "ChannelNotFoundError",
        })
    );
    assert_eq!(
        send_answer(Ok(AttachmentOutcome::Invalid {
            error: "Unknown session 'x'".into(),
            error_type: "ValueError".into(),
        })),
        value_error("Unknown session 'x'")
    );
    assert_eq!(
        send_answer(Err(SendError::Raised(
            "Outbound communications are stopping".into()
        ))),
        refusal("Outbound communications are stopping")
    );
    assert_eq!(
        send_answer(Err(SendError::Unavailable)),
        refusal(MANAGER_UNAVAILABLE)
    );
    assert_eq!(
        send_answer(Err(SendError::Unknown)),
        refusal(OUTCOME_UNKNOWN)
    );
    assert_eq!(OUTCOME_UNKNOWN, "Attachment delivery outcome is unknown");
}

/// The recorded success: the seat's project marker, sent with its guessed type, bound to the
/// seat, answered with Python's projection.
#[tokio::test]
async fn recorded_send_attachment_succeeds() -> Result<()> {
    let env = Env::open().await?;
    let recorded = case(SEND_OK_RECORDED)?;
    let result = recorded["response"]["result"].clone();
    let (message, attachment) = rows_for_mcp_result(&result);
    env.send.set_outcome(Ok(AttachmentOutcome::Sent {
        message,
        attachment,
    }));
    let mut arguments = recorded["invocation"]["arguments"].clone();
    arguments["file_path"] = json!(env.path("checkout/.gobby/project.json"));
    let answer = env.call(SEND, session_context(SEAT), arguments).await?;
    assert_eq!(answer, result);
    let seen = env.send.only().context("exactly one send")?;
    assert_eq!(seen.request.channel_name, "corpus-slack");
    let admitted = std::fs::read(env.real("checkout/.gobby/project.json")?)?;
    assert_eq!(seen.request.bytes, admitted);
    assert_eq!(seen.request.filename, None);
    assert_eq!(seen.request.content_type, "application/json");
    assert_eq!(seen.request.caption, "corpus project marker");
    assert_eq!(seen.request.session_id.as_deref(), Some(SEAT));
    assert_eq!(seen.request.metadata, None);
    Ok(())
}

/// The recorded operator success: the granted seat's file goes to the enrolled operator's
/// DM with no thread, bound to the seat.
#[tokio::test]
async fn recorded_send_operator_attachment_succeeds() -> Result<()> {
    let env = Env::open().await?;
    env.enroll_operator().await?;
    let recorded = case(OPERATOR_OK_RECORDED)?;
    let result = recorded["response"]["result"].clone();
    let (message, attachment) = rows_for_mcp_result(&result);
    env.send.set_outcome(Ok(AttachmentOutcome::Sent {
        message,
        attachment,
    }));
    let mut arguments = recorded["invocation"]["arguments"].clone();
    arguments["file_path"] = json!(env.path("checkout/.gobby/project.json"));
    let answer = env
        .call(OPERATOR, session_context(OPERATOR_SEAT), arguments)
        .await?;
    assert_eq!(answer, result);
    let seen = env.send.only().context("exactly one send")?;
    assert_eq!(seen.request.channel_name, "corpus-telegram");
    let admitted = std::fs::read(env.real("checkout/.gobby/project.json")?)?;
    assert_eq!(seen.request.bytes, admitted);
    assert_eq!(seen.request.content_type, "application/json");
    assert_eq!(seen.request.caption, "corpus project marker");
    assert_eq!(seen.request.session_id.as_deref(), Some(OPERATOR_SEAT));
    assert_eq!(
        seen.request.metadata.map(Value::Object),
        Some(json!({"platform_destination": "700001", "thread_id": null}))
    );
    Ok(())
}

/// The operator tool's own refusals carry no `error_type` and send nothing; the inner send's
/// answers pass through unchanged, its `ValueError`s with `error_type`.
#[tokio::test]
async fn operator_refusals_and_inner_answers_match_python() -> Result<()> {
    let env = Env::open().await?;
    env.enroll_operator().await?;
    let marker = env.path("checkout/.gobby/project.json");
    // The seat's definition has no grant.
    assert_eq!(
        env.call(
            OPERATOR,
            session_context(SEAT),
            json!({"channel": "corpus-telegram", "file_path": marker}),
        )
        .await?,
        refusal(NOT_PERMITTED_ON_CHANNEL)
    );
    // The granted seat names another channel.
    assert_eq!(
        env.call(
            OPERATOR,
            session_context(OPERATOR_SEAT),
            json!({"channel": "corpus-slack", "file_path": marker}),
        )
        .await?,
        refusal(NOT_PERMITTED_ON_CHANNEL)
    );
    // No `_agent_type` at all.
    assert_eq!(
        env.call(
            OPERATOR,
            session_context(OTHER),
            json!({"channel": "corpus-telegram", "file_path": marker}),
        )
        .await?,
        refusal("Caller is not permitted to message the operator")
    );
    assert!(env.send.seen().is_empty());
    // The inner path refusal passes through.
    let secret = env.path("outside/secret.txt");
    assert_eq!(
        env.call(
            OPERATOR,
            session_context(OPERATOR_SEAT),
            json!({"channel": "corpus-telegram", "file_path": secret}),
        )
        .await?,
        outside()
    );
    // However the caller spells the path, both tools answer the same fixed text.
    let folder = env.path("outside");
    let spelled = format!("{folder}//./secret.txt");
    for (tool, session, channel) in [
        (OPERATOR, OPERATOR_SEAT, "corpus-telegram"),
        (SEND, SEAT, "corpus-slack"),
    ] {
        assert_eq!(
            env.call(
                tool,
                session_context(session),
                json!({"channel": channel, "file_path": spelled}),
            )
            .await?,
            outside(),
            "{tool}"
        );
    }
    assert_eq!(
        env.call(
            OPERATOR,
            session_context(OPERATOR_SEAT),
            json!({"channel": "corpus-telegram", "file_path": format!("{folder}/./")}),
        )
        .await?,
        refusal("Attachment path is not a file")
    );
    assert!(env.send.seen().is_empty());
    // The inner manager's ValueError keeps its error_type.
    env.send.set_outcome(Ok(AttachmentOutcome::Invalid {
        error: "File size 99 exceeds telegram limit of 9 bytes".into(),
        error_type: "ValueError".into(),
    }));
    assert_eq!(
        env.call(
            OPERATOR,
            session_context(OPERATOR_SEAT),
            json!({"channel": "corpus-telegram", "file_path": marker}),
        )
        .await?,
        value_error("File size 99 exceeds telegram limit of 9 bytes")
    );
    Ok(())
}

/// The checkout is registered through a symlink: its root resolves strictly, so a file named
/// by its real path and one named through the link are both admitted, sent as the real path.
#[cfg(unix)]
#[tokio::test]
async fn checkout_files_are_admitted_through_a_strictly_resolved_root() -> Result<()> {
    let env = Env::open().await?;
    let real = env.real("checkout/.gobby/project.json")?;
    for file_path in [text(&real), env.path("checkout-link/.gobby/project.json")] {
        let answer = env
            .call(
                SEND,
                session_context(SEAT),
                json!({"channel": "corpus-slack", "file_path": file_path}),
            )
            .await?;
        assert!(answer.get("success").is_none(), "{file_path}: {answer}");
    }
    let seen = env.send.seen();
    assert_eq!(seen.len(), 2);
    let admitted = std::fs::read(&real)?;
    assert!(seen.iter().all(|seen| seen.request.bytes == admitted));
    Ok(())
}

/// Active and stale worktrees of the project on this machine are roots; merged ones, other
/// projects' and other machines' are not. A worktree is found only at an exact ancestor of
/// the requested or resolved path: registered through a symlink, it admits files named
/// through that symlink and not files named by the real path alone.
#[cfg(unix)]
#[tokio::test]
async fn registered_worktrees_are_roots() -> Result<()> {
    let env = Env::open().await?;
    let base = canonical(&env.base)?;
    for (name, project, machine, status) in [
        ("wt-active", PROJECT, MACHINE, "active"),
        ("wt-stale", PROJECT, MACHINE, "stale"),
        ("wt-merged", PROJECT, MACHINE, "merged"),
        ("wt-other-project", OTHER_PROJECT, MACHINE, "active"),
        ("wt-other-machine", PROJECT, OTHER_MACHINE, "active"),
    ] {
        // Registered at its canonical path.
        std::fs::create_dir_all(base.join(name))?;
        std::fs::write(base.join(name).join("file.txt"), b"x")?;
        env.db
            .client
            .execute(
                "INSERT INTO worktrees \
                   (id, project_id, machine_id, branch_name, worktree_path, status) \
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3, $4, $5)",
                &[&project, &machine, &name, &text(&base.join(name)), &status],
            )
            .await?;
    }
    for name in ["wt-active", "wt-stale"] {
        let file_path = text(&base.join(name).join("file.txt"));
        let answer = env
            .call(
                SEND,
                session_context(SEAT),
                json!({"channel": "corpus-slack", "file_path": file_path}),
            )
            .await?;
        assert!(answer.get("success").is_none(), "{name}: {answer}");
    }
    for name in ["wt-merged", "wt-other-project", "wt-other-machine"] {
        let file_path = text(&base.join(name).join("file.txt"));
        assert_eq!(
            env.call(
                SEND,
                session_context(SEAT),
                json!({"channel": "corpus-slack", "file_path": file_path})
            )
            .await?,
            outside(),
            "{name}"
        );
    }
    env.worktree("wt-alias", "wt-alias-real", PROJECT, MACHINE, "active")
        .await?;
    let through_alias = env.path("wt-alias/file.txt");
    let answer = env
        .call(
            SEND,
            session_context(SEAT),
            json!({"channel": "corpus-slack", "file_path": through_alias}),
        )
        .await?;
    assert!(answer.get("success").is_none(), "{answer}");
    let by_real = env.path("wt-alias-real/file.txt");
    assert_eq!(
        env.call(
            SEND,
            session_context(SEAT),
            json!({"channel": "corpus-slack", "file_path": by_real})
        )
        .await?,
        outside()
    );
    assert_eq!(env.send.seen().len(), 3);
    Ok(())
}

/// The calling session's own workspace folders are roots; another session's are not, a
/// variable that is not a non-empty string is ignored, and a call with no calling session
/// has none.
#[tokio::test]
async fn the_callers_agent_workspace_is_a_root() -> Result<()> {
    let env = Env::open().await?;
    for folder in ["workspace", "epic"] {
        let file_path = env.path(&format!("{folder}/report.txt"));
        let answer = env
            .call(
                SEND,
                session_context(SEAT),
                json!({"channel": "corpus-slack", "file_path": file_path}),
            )
            .await?;
        assert!(answer.get("success").is_none(), "{folder}: {answer}");
    }
    let foreign = env.path("foreign/report.txt");
    assert_eq!(
        env.call(
            SEND,
            session_context(SEAT),
            json!({"channel": "corpus-slack", "file_path": foreign})
        )
        .await?,
        outside()
    );
    let answer = env
        .call(
            SEND,
            session_context(OTHER),
            json!({"channel": "corpus-slack", "file_path": foreign}),
        )
        .await?;
    assert!(answer.get("success").is_none(), "{answer}");
    let workspace = env.path("workspace/report.txt");
    assert_eq!(
        env.call(
            SEND,
            session_context(OTHER),
            json!({"channel": "corpus-slack", "file_path": workspace})
        )
        .await?,
        outside()
    );
    assert_eq!(
        env.call(
            SEND,
            credential_context(),
            json!({"channel": "corpus-slack", "file_path": workspace})
        )
        .await?,
        outside()
    );
    assert_eq!(env.send.seen().len(), 3);
    Ok(())
}

/// A file outside every root is refused with a fixed text that echoes no path; a symlink
/// inside the checkout that escapes it is refused; a symlink outside that points into the
/// checkout is refused too, because admission follows no link. A project with no checkout
/// here answers the workspace refusal.
#[cfg(unix)]
#[tokio::test]
async fn containment_is_decided_on_the_resolved_path() -> Result<()> {
    let env = Env::open().await?;
    let secret = env.path("outside/secret.txt");
    let answer = env
        .call(
            SEND,
            session_context(SEAT),
            json!({"channel": "corpus-slack", "file_path": secret}),
        )
        .await?;
    assert_eq!(answer, outside());
    assert!(!answer.to_string().contains("checkout"), "{answer}");

    std::os::unix::fs::symlink(
        env.base.join("outside/secret.txt"),
        env.base.join("checkout/escape.txt"),
    )?;
    let escape = env.path("checkout/escape.txt");
    assert_eq!(
        env.call(
            SEND,
            session_context(SEAT),
            json!({"channel": "corpus-slack", "file_path": escape})
        )
        .await?,
        outside()
    );
    assert!(env.send.seen().is_empty());

    std::os::unix::fs::symlink(
        env.base.join("checkout/.gobby/project.json"),
        env.base.join("outside/marker.json"),
    )?;
    assert_eq!(
        env.call(
            SEND,
            session_context(SEAT),
            json!({"channel": "corpus-slack", "file_path": env.path("outside/marker.json")}),
        )
        .await?,
        outside()
    );
    assert!(env.send.seen().is_empty());

    let elsewhere = ToolContext {
        project_id: Some(OTHER_PROJECT.to_owned()),
        ..session_context(SEAT)
    };
    assert_eq!(
        env.call(
            SEND,
            elsewhere,
            json!({"channel": "corpus-slack", "file_path": secret})
        )
        .await?,
        refusal("Attachment workspace is unavailable")
    );
    Ok(())
}

/// A directory link outside every root that resolves to the checkout is refused, even one
/// named like the checkout, and nothing is sent: a request is admitted only when it is
/// spelled from a configured root's own spellings (L9, L17).
#[cfg(unix)]
#[tokio::test]
async fn an_outside_directory_link_to_the_root_is_refused() -> Result<()> {
    let env = Env::open().await?;
    std::os::unix::fs::symlink(env.base.join("checkout"), env.base.join("outside/checkout"))?;
    std::os::unix::fs::symlink(env.base.join("checkout"), env.base.join("outside/alias"))?;
    for alias in [
        "outside/checkout/.gobby/project.json",
        "outside/alias/.gobby/project.json",
    ] {
        assert_eq!(
            env.call(
                SEND,
                session_context(SEAT),
                json!({"channel": "corpus-slack", "file_path": env.path(alias)}),
            )
            .await?,
            outside(),
            "{alias}"
        );
    }
    assert!(env.send.seen().is_empty());
    Ok(())
}

/// A relative path that climbs with `..` is refused before any resolution, even when it
/// would land inside the checkout, and echoes no path.
#[tokio::test]
async fn a_relative_parent_path_is_refused() -> Result<()> {
    let env = Env::open().await?;
    let cwd = canonical(&std::env::current_dir()?)?;
    let target = env.real("checkout/.gobby/project.json")?;
    let depth = cwd
        .components()
        .filter(|component| matches!(component, Component::Normal(_)))
        .count();
    let mut relative = PathBuf::new();
    for _ in 0..depth {
        relative.push("..");
    }
    relative.push(target.strip_prefix("/").unwrap_or(&target));
    assert_eq!(
        env.call(
            SEND,
            session_context(SEAT),
            json!({"channel": "corpus-slack", "file_path": text(&relative)}),
        )
        .await?,
        refusal("Attachment path is not a file")
    );
    assert!(env.send.seen().is_empty());
    Ok(())
}

/// An explicit `session_id` must resolve to the calling session: the caller's id or its `#N`
/// in the project passes; another session, any explicit id from a call with no calling
/// session, or one from a call whose session is no UUID answers Python's refusal with
/// `error_type`; with no explicit id a credential call sends with no session.
#[tokio::test]
async fn sends_are_bound_to_the_calling_session() -> Result<()> {
    let env = Env::open().await?;
    let marker = env.path("checkout/.gobby/project.json");
    let arguments = |session: Option<&str>| {
        let mut arguments = json!({"channel": "corpus-slack", "file_path": marker});
        if let Some(session) = session {
            arguments["session_id"] = json!(session);
        }
        arguments
    };
    for explicit in [SEAT.to_owned(), format!("#{SEAT_SEQ}")] {
        let answer = env
            .call(SEND, session_context(SEAT), arguments(Some(&explicit)))
            .await?;
        assert!(answer.get("success").is_none(), "{explicit}: {answer}");
    }
    let bound: Vec<Option<String>> = env
        .send
        .seen()
        .into_iter()
        .map(|seen| seen.request.session_id)
        .collect();
    assert_eq!(bound, vec![Some(SEAT.to_owned()), Some(SEAT.to_owned())]);

    assert_eq!(
        env.call(SEND, session_context(SEAT), arguments(Some(OTHER)))
            .await?,
        value_error(SESSION_MISMATCH)
    );
    assert_eq!(
        env.call(SEND, credential_context(), arguments(Some(SEAT)))
            .await?,
        value_error(SESSION_MISMATCH)
    );
    let unparsed = ToolContext {
        session_id: Some("not-a-session-uuid".to_owned()),
        ..credential_context()
    };
    assert_eq!(
        env.call(SEND, unparsed, arguments(Some(SEAT))).await?,
        value_error(SESSION_MISMATCH)
    );
    let unknown = env
        .call(
            SEND,
            session_context(SEAT),
            arguments(Some("corpus-no-session")),
        )
        .await?;
    assert_eq!(unknown["error_type"], "ValueError", "{unknown}");
    assert_eq!(env.send.seen().len(), 2);

    let answer = env
        .call(SEND, credential_context(), arguments(None))
        .await?;
    assert!(answer.get("success").is_none(), "{answer}");
    assert_eq!(
        env.send
            .seen()
            .last()
            .map(|seen| seen.request.session_id.clone()),
        Some(None)
    );
    assert_eq!(
        SESSION_MISMATCH,
        "Outbound session_id must identify the authenticated calling session"
    );
    Ok(())
}

/// An explicit content type wins; an empty one falls back to the guess, which reads the
/// `filename` argument when given, else the resolved file's name.
#[tokio::test]
async fn content_types_are_chosen_as_python_chooses() -> Result<()> {
    let env = Env::open().await?;
    let marker = env.path("checkout/.gobby/project.json");
    let cases = [
        (json!({"content_type": "text/csv"}), "text/csv", None),
        (json!({"content_type": ""}), "application/json", None),
        (
            json!({"filename": "notes.txt"}),
            "text/plain",
            Some("notes.txt"),
        ),
    ];
    for (extra, expected, filename) in cases {
        let mut arguments = json!({"channel": "corpus-slack", "file_path": marker});
        if let (Value::Object(arguments), Value::Object(extra)) = (&mut arguments, extra.clone()) {
            arguments.extend(extra);
        }
        let answer = env.call(SEND, session_context(SEAT), arguments).await?;
        assert!(answer.get("success").is_none(), "{extra}: {answer}");
        let seen = env.send.seen();
        assert_eq!(
            seen.last().map(|last| last.request.content_type.as_str()),
            Some(expected),
            "{extra}"
        );
        assert_eq!(
            seen.last()
                .and_then(|last| last.request.filename.as_deref()),
            filename,
            "{extra}"
        );
    }
    env.call(
        SEND,
        session_context(SEAT),
        json!({"channel": "corpus-slack", "file_path": env.path("checkout/notes.unknownext")}),
    )
    .await?;
    assert_eq!(
        env.send
            .seen()
            .last()
            .map(|seen| seen.request.content_type.clone()),
        Some("application/octet-stream".to_owned())
    );
    Ok(())
}

/// A stored send that failed keeps `success: false` with the projection; a missing channel
/// answers `ChannelNotFoundError`.
#[tokio::test]
async fn failed_and_refused_sends_answer_python_shapes() -> Result<()> {
    let env = Env::open().await?;
    let marker = env.path("checkout/.gobby/project.json");
    let (mut message, attachment) = slack_rows();
    message.insert("status".into(), json!("failed"));
    message.insert(
        "error".into(),
        json!("slack adapter does not support file attachments"),
    );
    env.send.set_outcome(Ok(AttachmentOutcome::Failed {
        message,
        attachment,
        error: Some("slack adapter does not support file attachments".into()),
    }));
    let answer = env
        .call(
            SEND,
            session_context(SEAT),
            json!({"channel": "corpus-slack", "file_path": marker}),
        )
        .await?;
    assert_eq!(answer["success"], false, "{answer}");
    assert_eq!(answer["message"]["status"], "failed", "{answer}");
    assert_eq!(
        answer["message"]["error"],
        "slack adapter does not support file attachments"
    );
    assert_eq!(answer["attachment"]["filename"], "corpus-errors.txt");
    assert!(answer.get("error").is_none(), "{answer}");

    env.send.set_outcome(Ok(AttachmentOutcome::NotFound(
        "Channel 'corpus-missing' not found or not active".into(),
    )));
    assert_eq!(
        env.call(
            SEND,
            session_context(SEAT),
            json!({"channel": "corpus-missing", "file_path": marker})
        )
        .await?,
        json!({
            "success": false,
            "error": "Channel 'corpus-missing' not found or not active",
            "error_type": "ChannelNotFoundError",
        })
    );
    Ok(())
}

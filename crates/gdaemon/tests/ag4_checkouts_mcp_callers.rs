//! A verified MCP caller reaches the gobby-worktrees and gobby-clones handlers with the
//! admission Python gives it (agents-family 9.2 and 9.3).
//!
//! Each tool with a native handler is called through the registry under every
//! caller context below, and must answer exactly as `gobby_agents::mcp` answers the route
//! caller Python's binding makes of it:
//! - an API key, browser, session or agent caller, or daemon-owned work bound to a user,
//!   acts as that user (`hub/caller_scope.py:59-74`; the session and agent user is the
//!   owner of the claims machine, `servers/auth_service.py:447-455`);
//! - daemon-owned work with no bound scope skips the ownership check, as break-glass does
//!   (`servers/routes/mcp/endpoints/compat.py:485-489`). gdaemon mints that launcher only
//!   for work no request launched, or a break-glass or internal launcher
//!   (`gcore/src/admission.rs:526,541`; `agent_tools/daemon_notices.rs:116`,
//!   `agent_tools/assignment.rs:79`, `gmemory/src/write/policy.rs:231`). No inbound
//!   credential maps to it: an admitted `Caller::DaemonOwned` has no MCP authority
//!   (`mcp/authority.rs:156-160`);
//! - a caller with no user is refused `machine_not_owned` in Python's `node_error_result`
//!   shape before any handler reads (`caller_scope.py:63-64`, `remote_workspaces.py:266`);
//! - a session or agent caller acts only for its own session or its live run's `/clear`
//!   successor (`mcp_proxy/server.py:435-500`, `sessions/clear_run_lineage.py:8`), and a
//!   session token carries no run (`auth_service.py:216-218`);
//! - a session or agent call with no context project runs in its claims project.
//!
//! The local machine is owned by the callers' user in one fixture and by a stranger in the
//! other, so the break-glass and owner answers differ at every site. The tools without a
//! native handler stay unavailable (`ag4_checkouts_descriptors`).

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_agents::checkout_tools::families;
use gobby_agents::effects::MachineEffects;
use gobby_agents::mcp::{VerifiedCurrentSession, call, call_with_session};
use gobby_core::admission::Caller;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolError, ToolRegistry};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

const PROJECT: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a01";
const MACHINE: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a02";
const OWNER: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a03";
const STRANGER: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a04";
const OTHER: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a05";
/// The session the caller's claims name.
const SESSION: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a06";
/// The live `/clear` successor of `RUN`.
const SUCCESSOR: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a07";
/// A session no lineage ties to the caller.
const UNRELATED: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a08";
/// The child of the terminal `ENDED_RUN`.
const ENDED_CHILD: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a09";
const RUN: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a0a";
const ENDED_RUN: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a0b";
const WORKTREE: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a0c";
const CLONE: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a0d";
/// Fills every required string argument, naming no row.
const MISSING: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7aff";

/// Tools whose native handlers are unavailable on this platform.
const WITHOUT_NATIVE_HANDLER: &[&str] = &[
    #[cfg(not(unix))]
    "merge_worktree",
    #[cfg(not(unix))]
    "push_branch",
    #[cfg(not(unix))]
    "create_clone",
    #[cfg(not(unix))]
    "merge_clone",
];

/// The handled tools that, called with these arguments, go through Python's
/// `resolve_project_context` and refuse a call with no project context and no
/// `project_path` (`worktrees/_helpers.py:63-117`; `_crud.py:133-139,179`,
/// `_cleanup.py:64,128`, `_sync.py:98`). `list_worktrees` resolves only without a
/// `project_id` argument, and `delete_worktree` only when it adopts a `worktree_path`
/// (`_lifecycle.py:180`). The other handled tools give a non-session caller with no project
/// no native answer: Python's route serves it (the #26006 activation condition).
const PROJECT_RESOLVING: &[&str] = &[
    "list_worktrees",
    "get_worktree_stats",
    "detect_stale_worktrees",
    "cleanup_stale_worktrees",
    "sync_worktree",
];

const NO_PROJECT: &str =
    "No project_path provided and no project context available. Pass project_path parameter.";

struct Fixture {
    registry: ToolRegistry,
    context: FamilyContext,
    /// The project checkout root, holding `.gobby/project.json`.
    source: String,
    _temp: TempDir,
    _database: RunDatabase,
}

impl Fixture {
    fn prepare(machine_owner: &str) -> Result<Self> {
        let database =
            crate::fixture_database::ready_database().context("isolated checkout MCP hub")?;
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?;
        let source = home.join("source");
        std::fs::create_dir_all(source.join(".gobby"))?;
        std::fs::write(home.join("machine_id"), MACHINE)?;
        let source = source.to_str().context("source path")?.to_owned();
        std::fs::write(
            format!("{source}/.gobby/project.json"),
            json!({"id": PROJECT, "name": "mcp-caller-project", "project_path": source})
                .to_string(),
        )?;
        let worktree_path = format!("{source}-worktree");
        let clone_path = format!("{source}-clone");
        let id = |text: &str| text.parse::<Uuid>();
        let (project, machine, owner) = (id(PROJECT)?, id(MACHINE)?, id(machine_owner)?);
        let mut db = connect_readwrite_without_grant(database.url())?;
        for user in [OWNER, STRANGER, OTHER] {
            db.execute(
                "INSERT INTO users(id, email, name, password_hash) VALUES ($1, $2, 'MCP caller fixture', 'fixture')",
                &[&id(user)?, &format!("{user}@example.invalid")],
            )?;
        }
        db.execute(
            "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'mcp-caller-fixture', $2)",
            &[&machine, &owner],
        )?;
        db.execute(
            "INSERT INTO projects(id, name) VALUES ($1, 'mcp-caller-project')",
            &[&project],
        )?;
        db.execute(
            "INSERT INTO project_checkouts(machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&machine, &project, &source],
        )?;
        for session in [SESSION, SUCCESSOR, UNRELATED, ENDED_CHILD] {
            db.execute(
                "INSERT INTO sessions(id, external_id, machine_id, source, project_id, status) VALUES ($1, $2, $3, 'test', $4, 'active')",
                &[&id(session)?, &session, &machine, &project],
            )?;
        }
        for (run, child, status) in [
            (RUN, SUCCESSOR, "running"),
            (ENDED_RUN, ENDED_CHILD, "completed"),
        ] {
            db.execute(
                "INSERT INTO agent_runs(id, machine_id, parent_session_id, child_session_id, provider, prompt, status) VALUES ($1, $2, $3, $4, 'codex', 'fixture', $5)",
                &[&id(run)?, &machine, &id(SESSION)?, &id(child)?, &status],
            )?;
            db.execute(
                "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
                &[&id(run)?, &id(child)?],
            )?;
        }
        // Fresh rows: no stale sweep or later call changes what an earlier call read.
        db.execute(
            "INSERT INTO worktrees(id, project_id, machine_id, branch_name, worktree_path) VALUES ($1, $2, $3, 'mcp-caller-worktree', $4)",
            &[&id(WORKTREE)?, &project, &machine, &worktree_path],
        )?;
        db.execute(
            "INSERT INTO clones(id, project_id, machine_id, branch_name, clone_path, remote_url) VALUES ($1, $2, $3, 'mcp-caller-clone', $4, 'file:///nonexistent')",
            &[&id(CLONE)?, &project, &machine, &clone_path],
        )?;
        drop(db);
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ag4-mcp-callers".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let mut extensions = Extensions::new();
        let effects: Arc<dyn MachineEffects> = Arc::new(
            gobby_daemon::agent_effects::AgentEffects::new(home.clone(), None, Arc::clone(&pool)),
        );
        extensions.insert(effects);
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool),
            config,
            home,
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        Ok(Self {
            registry: ToolRegistry::new(families(context.clone()))?,
            context,
            source,
            _temp: temp,
            _database: database,
        })
    }

    async fn open(machine_owner: &'static str) -> Result<Self> {
        tokio::task::spawn_blocking(move || Self::prepare(machine_owner)).await?
    }

    /// The route answer, in the form a native handler reports it.
    async fn oracle(
        &self,
        caller: &Caller,
        session: Option<&str>,
        server: &str,
        tool: &str,
        arguments: &Value,
    ) -> Result<Result<Value, (String, String)>> {
        let project = PROJECT.parse()?;
        let answer = match session {
            Some(session) => {
                let session = VerifiedCurrentSession::from_verified_dispatch(session.parse()?);
                call_with_session(
                    &self.context,
                    project,
                    caller,
                    session,
                    server,
                    tool,
                    arguments,
                )
                .await
            }
            None => call(&self.context, project, caller, server, tool, arguments).await,
        };
        Ok(answer.map_err(|error| {
            (
                error.class().as_str().to_owned(),
                error.message().to_owned(),
            )
        }))
    }

    async fn native(
        &self,
        context: &ToolContext,
        server: &str,
        tool: &str,
        arguments: &Value,
    ) -> Result<Value, (String, String)> {
        match self
            .registry
            .call(server, tool, context.clone(), arguments.clone())
            .await
        {
            Ok(value) => Ok(value),
            Err(ToolError::Failed { code, message }) => Err((code, message)),
            Err(other) => Err(("tool_error".into(), other.to_string())),
        }
    }

    /// The handled tools, each with schema-valid arguments. The read-only by-id reads name
    /// the seeded row, so their answer depends on the caller; every other tool names no row,
    /// so no call changes what a later one reads.
    fn handled(&self) -> Vec<(String, String, Value)> {
        let mut tools = self.tools();
        for (_, tool, arguments) in &mut tools {
            seed_reference(tool, arguments, &["get_worktree", "get_clone"]);
        }
        tools
    }

    fn tools(&self) -> Vec<(String, String, Value)> {
        let mut tools = Vec::new();
        for server in ["gobby-worktrees", "gobby-clones"] {
            for tool in self.registry.tools(server) {
                // Creation uses real repositories and `CreateEffects` in ag4_checkouts_create.
                if !WITHOUT_NATIVE_HANDLER.contains(&tool.name())
                    && !matches!(tool.name(), "create_worktree" | "create_clone")
                {
                    tools.push((
                        server.to_owned(),
                        tool.name().to_owned(),
                        valid_arguments(tool.input_schema()),
                    ));
                }
            }
        }
        assert_eq!(
            tools.len(),
            if cfg!(unix) { 29 } else { 26 },
            "handled tool count"
        );
        tools
    }
}

/// Point a listed tool's `worktree_id` or `clone_id` at the seeded row.
fn seed_reference(tool: &str, arguments: &mut Value, tools: &[&str]) {
    if tools.contains(&tool) {
        for (key, row) in [("worktree_id", WORKTREE), ("clone_id", CLONE)] {
            if arguments.get(key).is_some() {
                arguments[key] = json!(row);
            }
        }
    }
}

/// Every required string property, plus those of the first `oneOf` branch, set to `MISSING`.
fn valid_arguments(schema: &Value) -> Value {
    let mut arguments = serde_json::Map::new();
    let required = [&schema["required"], &schema["oneOf"][0]["required"]];
    for name in required.into_iter().filter_map(Value::as_array).flatten() {
        let name = name.as_str().expect("required property name");
        arguments.insert(name.to_owned(), json!(MISSING));
    }
    Value::Object(arguments)
}

fn api_key(user: &str) -> Caller {
    Caller::ApiKey {
        user_id: user.into(),
        machine_id: MACHINE.into(),
        key_id: Uuid::nil().to_string(),
    }
}

fn context(
    caller: Option<ToolCaller>,
    session: Option<&str>,
    project: Option<&str>,
) -> ToolContext {
    ToolContext {
        session_id: session.map(str::to_owned),
        project_id: project.map(str::to_owned),
        caller,
        ..ToolContext::default()
    }
}

fn session_caller(user: Option<&str>) -> ToolCaller {
    ToolCaller::Session {
        session_id: SESSION.into(),
        user_id: user.map(str::to_owned),
        project_id: PROJECT.into(),
    }
}

fn agent_caller(user: Option<&str>, run: &str) -> ToolCaller {
    ToolCaller::Agent {
        session_id: SESSION.into(),
        user_id: user.map(str::to_owned),
        project_id: PROJECT.into(),
        agent_run_id: Some(run.into()),
    }
}

fn daemon_owned(launcher: LauncherScope) -> ToolCaller {
    ToolCaller::DaemonOwned { launcher }
}

/// What a context must answer.
enum Expect {
    /// The route answer for this caller and current session.
    Route(Caller, Option<&'static str>),
    /// Python's refusal of a bound caller with no user.
    NoUser,
    /// Python's refusal of a session the caller does not speak for.
    NotCallerSession(&'static str),
    /// A non-session caller with no project: Python's refusal on the tools that resolve a
    /// project, after the hub guard's machine-ownership check that unbound work skips, and
    /// no native answer on the rest.
    NoProject { skips_ownership: bool },
}

fn table() -> Vec<(&'static str, ToolContext, Expect)> {
    let project = Some(PROJECT);
    vec![
        (
            "api key, owner",
            context(
                Some(ToolCaller::ApiKey {
                    user_id: OWNER.into(),
                }),
                Some(SESSION),
                project,
            ),
            Expect::Route(api_key(OWNER), Some(SESSION)),
        ),
        (
            "api key, other user",
            context(
                Some(ToolCaller::ApiKey {
                    user_id: OTHER.into(),
                }),
                Some(SESSION),
                project,
            ),
            Expect::Route(api_key(OTHER), Some(SESSION)),
        ),
        (
            "browser, owner, no session",
            context(
                Some(ToolCaller::Browser {
                    user_id: OWNER.into(),
                }),
                None,
                project,
            ),
            Expect::Route(
                Caller::Browser {
                    user_id: OWNER.into(),
                },
                None,
            ),
        ),
        (
            "session, own session",
            context(Some(session_caller(Some(OWNER))), Some(SESSION), project),
            Expect::Route(api_key(OWNER), Some(SESSION)),
        ),
        (
            "session, no context session",
            context(Some(session_caller(Some(OWNER))), None, project),
            Expect::Route(api_key(OWNER), None),
        ),
        (
            "session, no context project",
            context(Some(session_caller(Some(OWNER))), Some(SESSION), None),
            Expect::Route(api_key(OWNER), Some(SESSION)),
        ),
        (
            "session, a run's successor",
            context(Some(session_caller(Some(OWNER))), Some(SUCCESSOR), project),
            Expect::NotCallerSession(SUCCESSOR),
        ),
        (
            "session, no user",
            context(Some(session_caller(None)), Some(SESSION), project),
            Expect::NoUser,
        ),
        (
            "agent, own session",
            context(Some(agent_caller(Some(OWNER), RUN)), Some(SESSION), project),
            Expect::Route(api_key(OWNER), Some(SESSION)),
        ),
        (
            "agent, live successor",
            context(
                Some(agent_caller(Some(OWNER), RUN)),
                Some(SUCCESSOR),
                project,
            ),
            Expect::Route(api_key(OWNER), Some(SUCCESSOR)),
        ),
        (
            "agent, ended run's child",
            context(
                Some(agent_caller(Some(OWNER), ENDED_RUN)),
                Some(ENDED_CHILD),
                project,
            ),
            Expect::NotCallerSession(ENDED_CHILD),
        ),
        (
            "agent, unrelated session",
            context(
                Some(agent_caller(Some(OWNER), RUN)),
                Some(UNRELATED),
                project,
            ),
            Expect::NotCallerSession(UNRELATED),
        ),
        (
            "agent, no user",
            context(Some(agent_caller(None, RUN)), Some(SESSION), project),
            Expect::NoUser,
        ),
        (
            "daemon-owned, bound to the owner",
            context(
                Some(daemon_owned(LauncherScope::bound(Some(OWNER.into())))),
                Some(SESSION),
                project,
            ),
            Expect::Route(api_key(OWNER), Some(SESSION)),
        ),
        (
            "daemon-owned, bound with no user",
            context(
                Some(daemon_owned(LauncherScope::bound(None))),
                Some(SESSION),
                project,
            ),
            Expect::NoUser,
        ),
        (
            "daemon-owned, unbound",
            context(
                Some(daemon_owned(LauncherScope::unbound())),
                Some(SESSION),
                project,
            ),
            Expect::Route(Caller::BreakGlass, Some(SESSION)),
        ),
        (
            "no caller",
            context(None, Some(SESSION), project),
            Expect::NoUser,
        ),
        (
            "api key, no project",
            context(
                Some(ToolCaller::ApiKey {
                    user_id: OWNER.into(),
                }),
                Some(SESSION),
                None,
            ),
            Expect::NoProject {
                skips_ownership: false,
            },
        ),
        (
            "browser, no project",
            context(
                Some(ToolCaller::Browser {
                    user_id: OWNER.into(),
                }),
                None,
                None,
            ),
            Expect::NoProject {
                skips_ownership: false,
            },
        ),
        (
            "daemon-owned, unbound, no project",
            context(Some(daemon_owned(LauncherScope::unbound())), None, None),
            Expect::NoProject {
                skips_ownership: true,
            },
        ),
    ]
}

/// The no-project answer; the hub guard checks every tool but the list tools for machine
/// ownership first (`hub/remote_workspaces.py:54,305-361`).
fn no_project(tool: &str, passes_ownership: bool) -> Result<Value, (String, String)> {
    if !PROJECT_RESOLVING.contains(&tool) {
        Err(("unavailable".into(), "Checkout tools are not active".into()))
    } else if passes_ownership || tool == "list_worktrees" {
        Ok(json!({"success": false, "error": NO_PROJECT}))
    } else {
        Ok(no_user())
    }
}

fn no_user() -> Value {
    json!({
        "success": false,
        "error": "machine_not_owned",
        "error_code": "machine_not_owned",
        "stage": "none",
    })
}

fn not_caller_session(session: &str) -> (String, String) {
    (
        "forbidden".into(),
        format!(
            "session_id '{session}' is not the authenticated caller's session. Pass your own \
             session; call_tool takes a target session in arguments.session_id."
        ),
    )
}

async fn replay(machine_owner: &'static str) -> Result<Vec<String>> {
    let fixture = Fixture::open(machine_owner).await?;
    let mut failures = Vec::new();
    for (server, tool, arguments) in fixture.handled() {
        for (label, context, expect) in table() {
            let expected = match &expect {
                Expect::Route(caller, session) => {
                    fixture
                        .oracle(caller, *session, &server, &tool, &arguments)
                        .await?
                }
                Expect::NoUser => Ok(no_user()),
                Expect::NotCallerSession(session) => Err(not_caller_session(session)),
                Expect::NoProject { skips_ownership } => {
                    no_project(&tool, *skips_ownership || machine_owner == OWNER)
                }
            };
            let actual = fixture.native(&context, &server, &tool, &arguments).await;
            if actual != expected {
                failures.push(format!(
                    "{server}:{tool} [{label}]\n  expected {expected:?}\n  actual   {actual:?}"
                ));
            }
        }
        // With no context project, a tool that resolves one takes it from `project_path`,
        // once the hub guard has checked machine ownership.
        if PROJECT_RESOLVING.contains(&tool.as_str()) {
            let mut arguments = arguments.clone();
            arguments["project_path"] = json!(fixture.source);
            let expected = if machine_owner == OWNER || tool == "list_worktrees" {
                fixture
                    .oracle(&api_key(OWNER), Some(SESSION), &server, &tool, &arguments)
                    .await?
            } else {
                Ok(no_user())
            };
            let caller = ToolCaller::ApiKey {
                user_id: OWNER.into(),
            };
            let context = context(Some(caller), Some(SESSION), None);
            let actual = fixture.native(&context, &server, &tool, &arguments).await;
            if actual != expected {
                failures.push(format!(
                    "{server}:{tool} [api key, project_path]\n  expected {expected:?}\n  actual   {actual:?}"
                ));
            }
        }
    }
    Ok(failures)
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_callers_answer_as_their_route_caller_on_an_owned_machine() -> Result<()> {
    let failures = replay(OWNER).await?;
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_callers_answer_as_their_route_caller_on_a_strangers_machine() -> Result<()> {
    let failures = replay(STRANGER).await?;
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

/// Python's hub guard checks machine ownership before a guarded tool resolves its
/// `project_path` (`hub/remote_workspaces.py:54,305-361`), so a caller who does not own the
/// machine learns nothing about the path, while its owner gets the path refusal. An explicit
/// `project_path` wins over the context project (`worktrees/_helpers.py:79-96`).
#[tokio::test(flavor = "multi_thread")]
async fn machine_ownership_is_checked_before_a_project_path_is_read() -> Result<()> {
    let missing = "/nonexistent/mcp-caller-project";
    let calls = [
        ("detect_stale_worktrees", json!({"project_path": missing})),
        (
            "delete_worktree",
            json!({"worktree_path": format!("{missing}/worktree"), "project_path": missing}),
        ),
    ];
    let caller = ToolCaller::ApiKey {
        user_id: OWNER.into(),
    };
    let path_refusal =
        json!({"success": false, "error": format!("Project path does not exist: {missing}")});
    for (machine_owner, expected) in [(STRANGER, no_user()), (OWNER, path_refusal)] {
        let fixture = Fixture::open(machine_owner).await?;
        for project in [None, Some(PROJECT)] {
            let context = context(Some(caller.clone()), None, project);
            for (tool, arguments) in &calls {
                let actual = fixture
                    .native(&context, "gobby-worktrees", tool, arguments)
                    .await;
                let label = format!("{machine_owner} {tool} context project {project:?}");
                assert_eq!(actual, Ok(expected.clone()), "{label}");
            }
        }
    }
    Ok(())
}

/// The oracles differ where the caller decides: the owner and another user on an owned
/// machine, and break-glass and the owner on a stranger's, so an answer cannot match by
/// accident of a missing row. The delete tools name the seeded row here, and the refused
/// caller goes first, so the admitted delete runs last.
#[tokio::test(flavor = "multi_thread")]
async fn the_oracles_separate_the_caller_classes_on_every_handled_tool() -> Result<()> {
    let mut same = Vec::new();
    for (machine_owner, admitted, refused) in [
        (OWNER, api_key(OWNER), api_key(OTHER)),
        (STRANGER, Caller::BreakGlass, api_key(OWNER)),
    ] {
        let fixture = Fixture::open(machine_owner).await?;
        for (server, tool, mut arguments) in fixture.handled() {
            seed_reference(&tool, &mut arguments, &["delete_worktree", "delete_clone"]);
            let right = fixture
                .oracle(&refused, Some(SESSION), &server, &tool, &arguments)
                .await?;
            let left = fixture
                .oracle(&admitted, Some(SESSION), &server, &tool, &arguments)
                .await?;
            if left == right {
                same.push(format!("{machine_owner} {server}:{tool}: {left:?}"));
            }
        }
    }
    assert!(
        same.is_empty(),
        "callers not separated:\n{}",
        same.join("\n")
    );
    Ok(())
}

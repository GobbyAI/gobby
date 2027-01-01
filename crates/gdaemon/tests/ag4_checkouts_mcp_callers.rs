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
/// `_cleanup.py:64,128`, `_sync.py:98,176,905`). `list_worktrees` resolves only without a
/// `project_id` argument, and `delete_worktree` only when it adopts a `worktree_path`
/// (`_lifecycle.py:180`).
const PROJECT_RESOLVING: &[&str] = &[
    "list_worktrees",
    "get_worktree_stats",
    "detect_stale_worktrees",
    "cleanup_stale_worktrees",
    "sync_worktree",
    #[cfg(unix)]
    "merge_worktree",
    #[cfg(unix)]
    "push_branch",
];

const NO_PROJECT: &str =
    "No project_path provided and no project context available. Pass project_path parameter.";

/// The clone tools that refuse without the context project's repository, before they look the
/// clone up (`_clones_operations.py:71,273,370`).
const CLONE_REPOSITORY: &[&str] = &[
    "sync_clone",
    "delete_clone",
    #[cfg(unix)]
    "merge_clone",
];

const NO_CLONE_REPOSITORY: &str = "Clone tools require a git repository context";

struct Fixture {
    registry: ToolRegistry,
    context: FamilyContext,
    /// The project checkout root, holding `.gobby/project.json`.
    source: String,
    _temp: TempDir,
    database: RunDatabase,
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
            database,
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
    /// A non-session caller with no project, as Python's daemon without a default project
    /// answers it: a refusal on the tools that need a project, after the hub guard's
    /// machine-ownership check that unbound work skips, and the caller's route answer on the
    /// tools that address their row by id.
    NoProject(Caller, Option<&'static str>),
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
            Expect::NoProject(api_key(OWNER), Some(SESSION)),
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
            Expect::NoProject(
                Caller::Browser {
                    user_id: OWNER.into(),
                },
                None,
            ),
        ),
        (
            "daemon-owned, unbound, no project",
            context(Some(daemon_owned(LauncherScope::unbound())), None, None),
            Expect::NoProject(Caller::BreakGlass, None),
        ),
    ]
}

/// The answer of a tool whose result depends on the project itself when there is none, or
/// `None` for a tool that answers as it does with one. The hub guard checks every tool but the
/// list tools for machine ownership first (`hub/remote_workspaces.py:54,305-361`).
fn no_project(tool: &str, passes_ownership: bool) -> Option<Value> {
    let answer = if PROJECT_RESOLVING.contains(&tool) {
        json!({"success": false, "error": NO_PROJECT})
    } else if CLONE_REPOSITORY.contains(&tool) {
        json!({"success": false, "error": NO_CLONE_REPOSITORY})
    } else if tool == "get_clone_stats" {
        // `count_by_status(None)` matches no row (`_clones_read.py:297-303`).
        json!({"project_id": null, "counts": {}, "total": 0})
    } else {
        return None;
    };
    Some(if passes_ownership || tool == "list_worktrees" {
        answer
    } else {
        no_user()
    })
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
                Expect::NoProject(caller, session) => {
                    let passes = matches!(caller, Caller::BreakGlass) || machine_owner == OWNER;
                    match no_project(&tool, passes) {
                        Some(answer) => Ok(answer),
                        None => {
                            fixture
                                .oracle(caller, *session, &server, &tool, &arguments)
                                .await?
                        }
                    }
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

const OTHER_PROJECT: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a0e";
/// A stale clone of `OTHER_PROJECT` on this machine.
const OTHER_CLONE: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a0f";
/// A `cleanup` clone of `PROJECT` on this machine.
const CLEANUP_CLONE: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a10";
/// A machine of the callers' user that is not this one, with no live node.
const REMOTE: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a11";
const REMOTE_WORKTREE: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a12";
const REMOTE_CLONE: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a13";

/// The caller with an API key of the owner, outside every project.
fn outside_projects() -> ToolContext {
    context(
        Some(ToolCaller::ApiKey {
            user_id: OWNER.into(),
        }),
        Some(SESSION),
        None,
    )
}

/// Rows of a second project and of a second machine.
async fn seed_other_rows(fixture: &Fixture) -> Result<()> {
    let url = fixture.database.url().to_owned();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let id = |text: &str| text.parse::<Uuid>();
        let mut db = connect_readwrite_without_grant(&url)?;
        db.execute(
            "INSERT INTO projects(id, name) VALUES ($1, 'mcp-caller-other-project')",
            &[&id(OTHER_PROJECT)?],
        )?;
        db.execute(
            "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'mcp-caller-remote', $2)",
            &[&id(REMOTE)?, &id(OWNER)?],
        )?;
        for (clone, project, machine, branch, status, age_hours) in [
            (OTHER_CLONE, OTHER_PROJECT, MACHINE, "other-clone", "active", 72),
            (CLEANUP_CLONE, PROJECT, MACHINE, "cleanup-clone", "cleanup", 0),
            (REMOTE_CLONE, PROJECT, REMOTE, "remote-clone", "active", 0),
        ] {
            db.execute(
                "INSERT INTO clones(id, project_id, machine_id, branch_name, clone_path, remote_url, status, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, 'file:///nonexistent', $6, now() - make_interval(hours => $7))",
                &[
                    &id(clone)?,
                    &id(project)?,
                    &id(machine)?,
                    &branch,
                    &format!("/nonexistent/{branch}"),
                    &status,
                    &age_hours,
                ],
            )?;
        }
        db.execute(
            "INSERT INTO worktrees(id, project_id, machine_id, branch_name, worktree_path) \
             VALUES ($1, $2, $3, 'remote-worktree', '/nonexistent/remote-worktree')",
            &[&id(REMOTE_WORKTREE)?, &id(PROJECT)?, &id(REMOTE)?],
        )?;
        Ok(())
    })
    .await?
}

/// Python's clone tools filter by the context project only where they list, and its stats and
/// stale reads match no row without one (`_clones_read.py:33,83-92,222,297`,
/// `storage/clones.py:648-711`). The stats leave out `cleanup` rows.
#[tokio::test(flavor = "multi_thread")]
async fn clone_reads_without_a_project_reach_every_project() -> Result<()> {
    let fixture = Fixture::open(OWNER).await?;
    seed_other_rows(&fixture).await?;
    let outside = outside_projects();
    let clones = "gobby-clones";

    for (clone, project) in [(CLONE, PROJECT), (OTHER_CLONE, OTHER_PROJECT)] {
        let row = fixture
            .native(&outside, clones, "get_clone", &json!({"clone_id": clone}))
            .await
            .map_err(|error| anyhow::anyhow!("get_clone {clone}: {error:?}"))?;
        assert_eq!(row["clone"]["id"], clone, "{row}");
        assert_eq!(row["clone"]["project_id"], project, "{row}");
    }
    let listed = fixture
        .native(&outside, clones, "list_clones", &json!({}))
        .await
        .map_err(|error| anyhow::anyhow!("list_clones: {error:?}"))?;
    let mut ids: Vec<_> = listed["clones"]
        .as_array()
        .context("listed clones")?
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, [CLONE, OTHER_CLONE, CLEANUP_CLONE], "{listed}");

    let stale = |rows: &[&str], answer: Result<Value, (String, String)>| {
        let answer = answer.expect("stale clones answer");
        let found: Vec<_> = answer["stale_clones"]
            .as_array()
            .expect("stale clones")
            .iter()
            .filter_map(|row| row["id"].as_str())
            .collect();
        assert_eq!(found, rows, "{answer}");
        assert_eq!(answer["count"], rows.len(), "{answer}");
    };
    let tool = "detect_stale_clones";
    let mut inside = outside.clone();
    inside.project_id = Some(OTHER_PROJECT.into());
    stale(
        &[OTHER_CLONE],
        fixture.native(&inside, clones, tool, &json!({})).await,
    );
    stale(
        &[],
        fixture.native(&outside, clones, tool, &json!({})).await,
    );

    inside.project_id = Some(PROJECT.into());
    assert_eq!(
        fixture
            .native(&inside, clones, "get_clone_stats", &json!({}))
            .await,
        Ok(json!({"project_id": PROJECT, "counts": {"active": 1}, "total": 1}))
    );
    Ok(())
}

/// A `#N` reference needs a project: Python answers its resolver's text and writes nothing
/// (`storage/tasks/_read.py:29`, `storage/session_resolution.py:120-124`).
#[tokio::test(flavor = "multi_thread")]
async fn numbered_references_without_a_project_are_refused() -> Result<()> {
    let fixture = Fixture::open(OWNER).await?;
    let outside = outside_projects();
    let rows = async || {
        let worktree = fixture
            .native(
                &outside_projects(),
                "gobby-worktrees",
                "get_worktree",
                &json!({"worktree_id": WORKTREE}),
            )
            .await;
        let clone = fixture
            .native(
                &outside_projects(),
                "gobby-clones",
                "get_clone",
                &json!({"clone_id": CLONE}),
            )
            .await;
        (worktree, clone)
    };
    let before = rows().await;
    assert!(before.0.is_ok() && before.1.is_ok(), "{before:?}");
    let task = "Task #7 requires project_id for seq_num lookup";
    let session = "Cannot resolve session #7: project context is required for #N lookups. \
                   Pass a full UUID or ensure project context is set.";
    for (server, tool, arguments, error) in [
        (
            "gobby-worktrees",
            "get_worktree_by_task",
            json!({"task_id": "#7"}),
            task,
        ),
        (
            "gobby-worktrees",
            "link_task_to_worktree",
            json!({"worktree_id": WORKTREE, "task_id": "#7"}),
            task,
        ),
        (
            "gobby-worktrees",
            "claim_worktree",
            json!({"worktree_id": WORKTREE, "session_id": "#7"}),
            session,
        ),
        (
            "gobby-worktrees",
            "list_worktrees",
            json!({"project_id": PROJECT, "agent_session_id": "#7"}),
            session,
        ),
        (
            "gobby-clones",
            "get_clone_by_task",
            json!({"task_id": "#7"}),
            task,
        ),
        (
            "gobby-clones",
            "link_task_to_clone",
            json!({"clone_id": CLONE, "task_id": "#7"}),
            task,
        ),
    ] {
        let actual = fixture.native(&outside, server, tool, &arguments).await;
        assert_eq!(
            actual,
            Ok(json!({"success": false, "error": error})),
            "{server}:{tool}"
        );
    }
    assert_eq!(rows().await, before, "a refused reference writes nothing");
    Ok(())
}

/// The hub guard sends a merge of another machine's row to its node before the tool asks for a
/// project (`hub/remote_workspaces.py:318-326`), so the answer is the node's with and without
/// one. A merge or push of this machine's row asks for the project first.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_row_reaches_its_node_before_a_project_is_asked_for() -> Result<()> {
    let fixture = Fixture::open(OWNER).await?;
    seed_other_rows(&fixture).await?;
    let outside = outside_projects();
    for (server, tool, remote, local, refusal) in [
        (
            "gobby-worktrees",
            "merge_worktree",
            json!({"worktree_id": REMOTE_WORKTREE}),
            json!({"worktree_id": WORKTREE}),
            NO_PROJECT,
        ),
        (
            "gobby-clones",
            "merge_clone",
            json!({"clone_id": REMOTE_CLONE}),
            json!({"clone_id": CLONE}),
            NO_CLONE_REPOSITORY,
        ),
    ] {
        let expected = fixture
            .oracle(&api_key(OWNER), Some(SESSION), server, tool, &remote)
            .await?;
        let actual = fixture.native(&outside, server, tool, &remote).await;
        assert_eq!(actual, expected, "{tool} of a remote row");
        let refused = Ok(json!({"success": false, "error": refusal}));
        assert_ne!(actual, refused, "{tool} of a remote row");
        let actual = fixture.native(&outside, server, tool, &local).await;
        assert_eq!(actual, refused, "{tool} of a local row");
    }
    Ok(())
}

/// A machine of another user, whose worktree ids no answer to the owner may name.
const FOREIGN: &str = "5e1a0b55-0d27-4c6b-9a43-2f1c9d4e7a14";

/// A delete by id prefix sees only the rows its caller may see: another user's rows neither
/// hide the caller's row nor reach the answer. Rows of two projects stay ambiguous, as in
/// Python (`storage/worktrees.py:226`). The caller's rows are on a machine without a live
/// node, so no call deletes anything.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_by_prefix_sees_only_the_callers_rows() -> Result<()> {
    const NOBODYS: &str = "7c3d1e90-5b2a-4f61-8d47-c";
    const SHARED: &str = "7c3d1e90-5b2a-4f61-8d47-a";
    const EVERY: &str = "7c3d1e90-5b2a-4f61-8d47";
    const MINE: &str = "7c3d1e90-5b2a-4f61-8d47-a00000000003";
    const MINE_ELSEWHERE: &str = "7c3d1e90-5b2a-4f61-8d47-b00000000001";

    let fixture = Fixture::open(OWNER).await?;
    seed_other_rows(&fixture).await?;
    let url = fixture.database.url().to_owned();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let id = |text: &str| text.parse::<Uuid>();
        let mut db = connect_readwrite_without_grant(&url)?;
        db.execute(
            "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'mcp-caller-foreign', $2)",
            &[&id(FOREIGN)?, &id(STRANGER)?],
        )?;
        for (worktree, project, machine) in [
            ("7c3d1e90-5b2a-4f61-8d47-a00000000001", PROJECT, FOREIGN),
            ("7c3d1e90-5b2a-4f61-8d47-a00000000002", PROJECT, FOREIGN),
            (MINE, PROJECT, REMOTE),
            (MINE_ELSEWHERE, OTHER_PROJECT, REMOTE),
            ("7c3d1e90-5b2a-4f61-8d47-c00000000001", PROJECT, FOREIGN),
            ("7c3d1e90-5b2a-4f61-8d47-c00000000002", PROJECT, FOREIGN),
        ] {
            db.execute(
                "INSERT INTO worktrees(id, project_id, machine_id, branch_name, worktree_path) \
                 VALUES ($1, $2, $3, $4, $5)",
                &[
                    &id(worktree)?,
                    &id(project)?,
                    &id(machine)?,
                    &worktree,
                    &format!("/nonexistent/{worktree}"),
                ],
            )?;
        }
        Ok(())
    })
    .await??;

    let in_project = context(
        Some(ToolCaller::ApiKey {
            user_id: OWNER.into(),
        }),
        Some(SESSION),
        Some(PROJECT),
    );
    for (place, caller) in [
        ("outside projects", outside_projects()),
        ("in a project", in_project),
    ] {
        let delete = async |reference: &str| {
            let arguments = json!({"worktree_id": reference});
            fixture
                .native(&caller, "gobby-worktrees", "delete_worktree", &arguments)
                .await
        };
        let missing = format!("Worktree '{NOBODYS}' not found");
        assert_eq!(
            delete(NOBODYS).await,
            Ok(json!({"success": false, "error": missing})),
            "another user's rows, {place}"
        );
        assert_eq!(
            delete(SHARED).await,
            delete(MINE).await,
            "the caller's one row, {place}"
        );
        let ambiguous = format!(
            "Ambiguous worktree reference '{EVERY}' matches: {MINE}, {MINE_ELSEWHERE}. Pass the full worktree UUID to disambiguate."
        );
        assert_eq!(
            delete(EVERY).await,
            Ok(json!({"success": false, "error": ambiguous})),
            "the caller's two rows, {place}"
        );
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

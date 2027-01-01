//! The dormant `gobby-tasks-ops` `validate_plan_file`
//! (`mcp_proxy/tools/tasks/_expansion_registry.py:820-862`).
//!
//! Python resolves the caller's project, then its primary checkout on the session's machine (or
//! this daemon's, with no session) through `require_root` (`tasks/_context.py:127-162`), with no
//! worktree overlay. A relative plan path joins that root; an absolute one is taken as given.
//! Validation then requires symbol validation against the hub's code index.
//!
//! Oracles: the descriptor and listing place come from Python's registration and the recorded
//! `tasks_mcp_list_tools_gobby_tasks_ops` case; the invalid answers from the eleven recorded
//! `catalog_plans_mcp_validate_plan_file_*` cases; the checkout refusals from Python's
//! `checkout_unresolved_error` as `CheckoutRefusal::answer` gives it.
//!
//! Named differences from Python, each pinned by a row here: F6 (a plan path outside the
//! checkout is refused with a fixed text, not read), F7 (a path through a symlink is refused),
//! and F9, row 146 (with no verified primary root, the call is refused before any file read with
//! Python's checkout error shapes, where Python reads the path as given, against the daemon's
//! working directory). Row 160: the structural no-phase diagnostic cites the plan-coverage
//! contract where Python cites a bundled skill reference; the replay maps that one text at the
//! recordings' `skill_reference_pointer` fields only.
#![cfg(unix)]
#[path = "plan_file_route/expansion.rs"]
mod expansion;
mod support;

use std::convert::Infallible;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result};
use gobby_core::config::plan_file_limit;
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::tool_outcomes::{ToolOutcomeStatus, classify_raw_tool_result};
use gobby_tasks::mcp::{
    HubConnector, compose, plan_file_candidate_fragments, read_fragments, write_fragments,
};
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio_postgres::Client;
use uuid::Uuid;

use support::{FOREIGN_PROJECT, PROJECT, with_database_url};

const OPS: &str = "gobby-tasks-ops";
const TOOL: &str = "validate_plan_file";
const APPLICATION: &str = "gobby-gdaemon-plan-file-route-test";
const UNREACHABLE: &str = "postgresql://unreachable-user@127.0.0.1:1/unreachable-db";
const MACHINE: &str = "7f000000-0000-4000-8000-000000000001";
const AWAY_MACHINE: &str = "7f000000-0000-4000-8000-000000000002";
/// On this machine, in the primary project.
const CALLER: &str = "7f000000-0000-4000-8000-0000000000a1";
/// On another machine.
const AWAY: &str = "7f000000-0000-4000-8000-0000000000a2";
/// On this machine, working in a registered worktree of the primary project.
const OVERLAID: &str = "7f000000-0000-4000-8000-0000000000a4";
/// On this machine, in a project with no checkout.
const UNCHECKED: &str = "7f000000-0000-4000-8000-0000000000a5";
/// The ops tools already native that this one lists among: Python's order is the slots' order.
const NATIVE_OPS: [&str; 4] = [
    "validate_plan_file",
    "get_affected_files",
    "find_file_overlaps",
    "get_artifacts",
];
/// F9's fixed text.
const NO_PROJECT: &str = "no verified caller project for project checkout";
/// The recording normalizer that puts [`SKILL_REFERENCE`] where Python's text cites a skill
/// reference path.
const SKILL_REFERENCE_POINTER: &str = "skill_reference_pointer";
const SKILL_REFERENCE: &str = "@skill_reference@";
/// Python-differences row 160: where Python's structural diagnostic cites a bundled skill
/// reference, Rust cites this contract (rule 16 keeps skill references out of Rust). It is the
/// one text the normalizer maps; Rust emits no skill reference path for it to replace.
const CONTRACT_POINTER: &str = "docs/contracts/plan-coverage.md";

const PLAN_FILE: &str = ".gobby/plans/task-1-synthetic.md";
const MODULE_FILE: &str = "src/synthetic/module.py";
const MODULE: &str = "def synthetic_function():\n    return 1\n";
/// The plan of the recorded `symbol_validation` case, whose structure and lint pass in Python.
const PLAN: &str = "> **Plan ID:** task-1-synthetic\n\n## P1 Phase\n`kind: framing`\n\n### 1.1 Work [category: code]\n`kind: deliverable`\n\nTarget: `src/synthetic/module.py::synthetic_function`\n\nBody.\n\n**Acceptance:**\n- 1.1.1 \u{2014} The function exists. file: `src/synthetic/module.py`\n";

macro_rules! contract {
    ($name:literal) => {
        include_str!(concat!("../../../tests/contracts/v3/", $name, ".json"))
    };
}

macro_rules! case {
    ($name:literal) => {
        (
            $name,
            include_str!(concat!("../../../tests/contracts/v3/", $name, ".json")),
            include_str!(concat!("../../../tests/contracts/v3/seeds/", $name, ".sql")),
        )
    };
}

/// Every recorded Python answer of the tool: (name, recording, seed SQL).
const RECORDED: [(&str, &str, &str); 11] = [
    case!("catalog_plans_mcp_validate_plan_file_compile_regression_fixture"),
    case!("catalog_plans_mcp_validate_plan_file_marker_without_entries"),
    case!("catalog_plans_mcp_validate_plan_file_missing_acceptance_artifacts"),
    case!("catalog_plans_mcp_validate_plan_file_missing_file"),
    case!("catalog_plans_mcp_validate_plan_file_no_deliverables"),
    case!("catalog_plans_mcp_validate_plan_file_phase_heading_number_form"),
    case!("catalog_plans_mcp_validate_plan_file_phase_heading_p_form"),
    case!("catalog_plans_mcp_validate_plan_file_phase_heading_word_form"),
    case!("catalog_plans_mcp_validate_plan_file_routing_bridge_fixture"),
    case!("catalog_plans_mcp_validate_plan_file_symbol_validation"),
    case!("catalog_plans_mcp_validate_plan_file_warnings_as_errors"),
];

fn parsed(json: &str) -> Value {
    serde_json::from_str(json).expect("recorded case")
}

/// The answer of Python's REST tool route to a tool's bare `result`
/// (`servers/routes/mcp/endpoints/execution.py:79-92`, `:141-193`).
fn rest_payload(result: Value) -> Value {
    let failed = classify_raw_tool_result(&result).status == ToolOutcomeStatus::Failed;
    match result {
        Value::Object(mut map) if failed => {
            map.insert("success".to_owned(), Value::Bool(false));
            Value::Object(map)
        }
        result if failed => panic!("a failed result that is no mapping: {result}"),
        result if result.get("success") == Some(&Value::Bool(true)) => result,
        result => json!({"success": true, "result": result}),
    }
}

fn pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: APPLICATION.into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

fn connector(url: &str) -> HubConnector {
    let url = url.to_owned();
    Arc::new(move || postgres::Client::connect(&url, postgres::NoTls))
}

fn machine() -> Uuid {
    Uuid::parse_str(MACHINE).expect("machine id")
}

fn registry(pool: Arc<Pool>, connect: HubConnector) -> Result<ToolRegistry> {
    registry_with_config(pool, connect, config_channel(ConfigEpoch::unpublished()).1)
}

fn registry_with_config(
    pool: Arc<Pool>,
    connect: HubConnector,
    config: watch::Receiver<ConfigEpoch>,
) -> Result<ToolRegistry> {
    Ok(ToolRegistry::new(compose(plan_file_candidate_fragments(
        pool,
        machine(),
        connect,
        config,
    )))?)
}

fn session_context(session: &str, project: &str) -> ToolContext {
    ToolContext {
        session_id: Some(session.to_owned()),
        project_id: Some(project.to_owned()),
        machine_id: Some(MACHINE.to_owned()),
        caller: Some(ToolCaller::Session {
            session_id: session.to_owned(),
            project_id: project.to_owned(),
            user_id: None,
        }),
        ..Default::default()
    }
}

fn operator_context(project: Option<&str>) -> ToolContext {
    ToolContext {
        project_id: project.map(str::to_owned),
        caller: Some(ToolCaller::ApiKey {
            user_id: "operator".to_owned(),
        }),
        ..Default::default()
    }
}

async fn call(registry: &ToolRegistry, context: ToolContext, plan_file: &str) -> Result<Value> {
    registry
        .call(OPS, TOOL, context, json!({"plan_file": plan_file}))
        .await
        .map_err(|error| anyhow::anyhow!("{TOOL}: {error}"))
}

fn skipped() -> Value {
    json!({"status": "skipped", "checked_targets": [], "checked_symbols": [], "issues": []})
}

fn refused(error: &str) -> Value {
    json!({"valid": false, "errors": [error], "warnings": [], "symbol_validation": skipped()})
}

fn unresolved(error: &str) -> Value {
    json!({"success": false, "error": error, "error_type": "checkout_unresolved"})
}

fn sha256(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

fn write(root: &Path, relative: &str, text: &str) -> Result<()> {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().context("file parent")?)?;
    Ok(fs::write(path, text)?)
}

fn text(path: &Path) -> Result<String> {
    Ok(path.to_str().context("UTF-8 path")?.to_owned())
}

/// A canonical directory removed on drop.
struct Temp(PathBuf);

impl Temp {
    fn new() -> Result<Self> {
        let root = std::env::temp_dir().join(format!("gobby-plan-file-route-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        Ok(Self(root.canonicalize()?))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// This machine and another, the callers' sessions, the primary project's checkout and a
/// registered worktree of it.
struct World {
    client: Client,
    url: String,
    pool: Arc<Pool>,
    registry: ToolRegistry,
    root: PathBuf,
    worktree: PathBuf,
    temp: Temp,
}

impl World {
    async fn new(client: Client, url: String) -> Result<Self> {
        let temp = Temp::new()?;
        let root = temp.0.join("primary");
        let worktree = temp.0.join("worktree");
        fs::create_dir(&root)?;
        fs::create_dir(&worktree)?;
        client
            .batch_execute(&format!(
                "WITH owner AS (
                    INSERT INTO users (id, email, name, password_hash)
                    VALUES (gen_random_uuid(), 'plan-file-route@example.invalid',
                            'plan file route', 'unused')
                    RETURNING id
                 )
                 INSERT INTO machines (id, hostname, owner_user_id)
                 SELECT machine.id::uuid, machine.name, owner.id
                 FROM owner, (VALUES ('{MACHINE}', 'current'), ('{AWAY_MACHINE}', 'away'))
                      AS machine(id, name);
                 INSERT INTO sessions
                    (id, external_id, machine_id, source, project_id, status, seq_num)
                 VALUES
                    ('{CALLER}', 'plan-caller', '{MACHINE}', 'claude', '{PROJECT}', 'active', 1),
                    ('{AWAY}', 'plan-away', '{AWAY_MACHINE}', 'claude', '{PROJECT}', 'active', 2),
                    ('{OVERLAID}', 'plan-overlaid', '{MACHINE}', 'claude', '{PROJECT}',
                     'active', 4),
                    ('{UNCHECKED}', 'plan-unchecked', '{MACHINE}', 'claude',
                     '{FOREIGN_PROJECT}', 'active', 1);"
            ))
            .await?;
        let (root_text, worktree_text) = (text(&root)?, text(&worktree)?);
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &PROJECT, &root_text],
            )
            .await?;
        // `targets::checkout` would choose this overlay for the session; Python's route does not.
        client
            .execute(
                "INSERT INTO worktrees (id, project_id, machine_id, worktree_path)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3)",
                &[&PROJECT, &MACHINE, &worktree_text],
            )
            .await?;
        client
            .execute(
                "UPDATE sessions SET workspace_path = $2, workspace_generation = 1
                 WHERE id = $1::text::uuid",
                &[&OVERLAID, &worktree_text],
            )
            .await?;
        let pool = pool(&url)?;
        let registry = registry(Arc::clone(&pool), connector(&url))?;
        Ok(Self {
            client,
            url,
            pool,
            registry,
            root,
            worktree,
            temp,
        })
    }

    /// The plan and its target module in the primary checkout, indexed for this machine with
    /// `indexed` as the module's indexed text.
    async fn plan_with_index(&self, indexed: &str) -> Result<()> {
        write(&self.root, PLAN_FILE, PLAN)?;
        write(&self.root, MODULE_FILE, MODULE)?;
        let hash = sha256(indexed);
        let root = text(&self.root)?;
        self.client
            .batch_execute(&format!(
                "INSERT INTO code_indexed_projects (id) VALUES ('{PROJECT}');
                 INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
                 VALUES ('{MACHINE}', '{PROJECT}', '{root}');
                 INSERT INTO code_indexed_files
                    (id, project_id, file_path, content_hash, symbol_count, language)
                 VALUES ('7f000000-0000-4000-8000-0000000000f1', '{PROJECT}', '{MODULE_FILE}',
                         '{hash}', 1, 'python');
                 INSERT INTO code_indexed_file_states (machine_id, project_id, file_path,
                                                       content_hash)
                 VALUES ('{MACHINE}', '{PROJECT}', '{MODULE_FILE}', '{hash}');
                 INSERT INTO code_symbols
                    (id, project_id, file_path, file_content_hash, line_start, name,
                     qualified_name, kind, language, byte_start, byte_end, line_end,
                     content_hash)
                 VALUES ('7f000000-0000-4000-8000-0000000000f2', '{PROJECT}', '{MODULE_FILE}',
                         '{hash}', 1, 'synthetic_function', 'synthetic_function', 'function',
                         'python', 0, {end}, 2, 'c');",
                end = MODULE.len(),
            ))
            .await?;
        Ok(())
    }

    async fn call(&self, context: ToolContext, plan_file: &str) -> Result<Value> {
        call(&self.registry, context, plan_file).await
    }

    async fn caller(&self, plan_file: &str) -> Result<Value> {
        self.call(session_context(CALLER, PROJECT), plan_file).await
    }
}

fn run(test: impl AsyncFnOnce(World) -> Result<()>) -> Result<()> {
    with_database_url(async move |client, url| test(World::new(client, url).await?).await)
}

#[test]
fn listed_at_python_place_with_python_descriptor_and_dormant() -> Result<()> {
    let pool = pool("postgresql://test@127.0.0.1:1/test")?;
    let mut production = read_fragments(Arc::clone(&pool));
    production.extend(write_fragments(Arc::clone(&pool)));
    let production = ToolRegistry::new(compose(production))?;
    assert!(production.tool(OPS, TOOL).is_none(), "{TOOL} is dormant");
    // Contributed after the reads: the order comes from the slot, never the contribution order.
    let mut fragments = read_fragments(Arc::clone(&pool));
    fragments.extend(plan_file_candidate_fragments(
        pool,
        machine(),
        connector(UNREACHABLE),
        config_channel(ConfigEpoch::unpublished()).1,
    ));
    let registry = ToolRegistry::new(compose(fragments))?;
    let listing = parsed(contract!("tasks_mcp_list_tools_gobby_tasks_ops"))["response"]["result"]
        ["structuredContent"]["tools"]
        .as_array()
        .context("recorded tools")?
        .clone();
    let expected: Vec<&str> = listing
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .filter(|name| NATIVE_OPS.contains(name))
        .collect();
    let actual: Vec<&str> = registry.tools(OPS).map(|tool| tool.name()).collect();
    assert_eq!(actual, expected);
    let registered = registry.tool(OPS, TOOL).context("plan file tool")?;
    let listed = listing
        .iter()
        .find(|entry| entry["name"] == TOOL)
        .context("plan file tool in recording")?;
    assert_eq!(
        registered.brief().map(Value::from),
        Some(listed["brief"].clone())
    );
    // `_expansion_registry.py:852-862`.
    assert_eq!(
        registered.description(),
        "Validate a Plan-Coverage Contract plan file."
    );
    assert_eq!(
        registered.input_schema(),
        &json!({
            "type": "object",
            "properties": {"plan_file": {"type": "string", "description": "Plan file path"}},
            "required": ["plan_file"],
        })
    );
    Ok(())
}

/// Each recorded case on its own project, checkout and calling session, with its seeded files
/// and SQL; the answer must be Python's, masked where the recording masks it.
#[test]
fn recorded_python_answers_replay() -> Result<()> {
    run(async |world| {
        let project_of = Regex::new(r"'[0-9a-f-]{36}', '([0-9a-f-]{36})'")?;
        for (index, (name, json, sql)) in RECORDED.into_iter().enumerate() {
            let recorded = parsed(json);
            let project = project_of
                .captures(sql)
                .and_then(|captures| captures.get(1))
                .context("case project")?
                .as_str();
            let root = world.temp.0.join(name);
            fs::create_dir(&root)?;
            for seed in recorded["seed"].as_array().context("seed")? {
                if let Some(file) = seed.get("file") {
                    let path = file["path"].as_str().context("file path")?;
                    write(&root, path, file["text"].as_str().context("file text")?)?;
                }
            }
            let session = format!("7f000000-0000-4000-8001-{:012x}", index + 1);
            world
                .client
                .batch_execute(&format!(
                    "INSERT INTO projects (id, name) VALUES ('{project}', '{name}');
                     INSERT INTO project_checkouts (machine_id, project_id, root_path)
                     VALUES ('{MACHINE}', '{project}', '{root}');
                     INSERT INTO sessions
                        (id, external_id, machine_id, source, project_id, status, seq_num)
                     VALUES ('{session}', '{name}', '{MACHINE}', 'claude', '{project}',
                             'active', 1);",
                    root = text(&root)?,
                ))
                .await?;
            world.client.batch_execute(sql).await?;
            let plan_file = recorded["invocation"]["arguments"]["plan_file"]
                .as_str()
                .context("plan_file")?;
            let mut actual = rest_payload(
                world
                    .call(session_context(&session, project), plan_file)
                    .await?,
            );
            // The recording's field normalizers run before its masks, as the replay harness
            // runs them.
            if let Some(normalizers) = recorded.get("normalizers") {
                for (pointer, name) in normalizers.as_object().context("normalizers")? {
                    anyhow::ensure!(
                        name == SKILL_REFERENCE_POINTER,
                        "{name}: unknown normalizer"
                    );
                    let pointer = pointer.strip_prefix("/response").context("response rule")?;
                    let value = actual.pointer_mut(pointer).context("normalized field")?;
                    let text = value.as_str().context("normalized text")?;
                    *value = json!(text.replace(CONTRACT_POINTER, SKILL_REFERENCE));
                }
            }
            for mask in recorded["mask"].as_array().context("mask")? {
                let pointer = mask.as_str().context("mask pointer")?;
                let pointer = pointer.strip_prefix("/response").context("response mask")?;
                if let Some(masked) = actual.pointer_mut(pointer) {
                    *masked = json!("@mask@");
                }
            }
            assert_eq!(actual, recorded["response"], "{name}");
        }
        Ok(())
    })
}

/// A relative plan path joins the primary checkout, an absolute one inside it is read as given,
/// and both answer Python's success shape with the plan's absolute path. A session working in
/// a registered worktree, and an operator with no session, still read the primary checkout.
#[test]
fn a_valid_plan_answers_python_success_shape_from_the_primary_checkout() -> Result<()> {
    run(async |world| {
        world.plan_with_index(MODULE).await?;
        // A broken plan where the overlay would put it.
        write(&world.worktree, PLAN_FILE, "not a plan\n")?;
        let absolute = text(&world.root.join(PLAN_FILE))?;
        let answer = world.caller(PLAN_FILE).await?;
        assert_eq!(answer["valid"], json!(true), "{answer}");
        assert_eq!(answer["path"], json!(absolute));
        assert_eq!(answer["phase_count"], json!(1));
        assert_eq!(
            answer["phases"].as_object().map(|phases| phases.len()),
            Some(1)
        );
        assert_eq!(answer["deliverable_count"], json!(1));
        assert_eq!(answer["contract_plan"], json!(true));
        assert_eq!(
            answer["symbol_validation"]["status"],
            json!("passed"),
            "{answer}"
        );
        assert!(answer.get("errors").is_none(), "{answer}");
        assert_eq!(world.caller(&absolute).await?, answer);
        assert_eq!(
            world
                .call(session_context(OVERLAID, PROJECT), PLAN_FILE)
                .await?,
            answer
        );
        assert_eq!(
            world
                .call(operator_context(Some(PROJECT)), PLAN_FILE)
                .await?,
            answer
        );
        Ok(())
    })
}

#[test]
fn oversize_returns_before_validation() -> Result<()> {
    run(async |world| {
        const MAX_BYTES: usize = 8 * 1024 * 1024;
        world.plan_with_index(MODULE).await?;
        let path = world.root.join(PLAN_FILE);
        let mut exact = PLAN.as_bytes().to_vec();
        exact.resize(MAX_BYTES, b' ');
        fs::write(&path, exact)?;
        let answer = world.caller(PLAN_FILE).await?;
        assert_eq!(answer["valid"], json!(true), "exact limit: {answer}");

        // An invalid oversized document must return the byte refusal before parsing it.
        fs::write(&path, vec![b' '; MAX_BYTES + 1])?;
        let index_calls = Arc::new(AtomicUsize::new(0));
        let observed_calls = Arc::clone(&index_calls);
        let connect = connector(UNREACHABLE);
        let registry = registry(
            Arc::clone(&world.pool),
            Arc::new(move || {
                observed_calls.fetch_add(1, Ordering::Relaxed);
                connect()
            }),
        )?;
        let answer = call(&registry, session_context(CALLER, PROJECT), PLAN_FILE).await?;
        assert_eq!(
            answer,
            refused("Plan file exceeds the configured byte limit")
        );
        assert_eq!(index_calls.load(Ordering::Relaxed), 0);
        Ok(())
    })
}

#[test]
fn file_limit_follows_the_published_epoch() -> Result<()> {
    run(async |world| {
        world.plan_with_index(MODULE).await?;
        let (publisher, config) = config_channel(ConfigEpoch::unpublished());
        let registry =
            registry_with_config(Arc::clone(&world.pool), connector(&world.url), config)?;
        let context = || session_context(CALLER, PROJECT);
        let normal = call(&registry, context(), PLAN_FILE).await?;
        assert_eq!(normal["valid"], json!(true), "default: {normal}");

        for (revision, bytes, expected) in [
            (
                1,
                Some(PLAN.len() - 1),
                refused("Plan file exceeds the configured byte limit"),
            ),
            (2, Some(PLAN.len()), normal.clone()),
            (3, None, normal),
        ] {
            let epoch = ConfigEpoch {
                revision,
                active_values: Arc::new(
                    bytes
                        .into_iter()
                        .map(|bytes| (plan_file_limit::KEY.to_owned(), json!(bytes)))
                        .collect(),
                ),
            };
            assert!(
                publisher
                    .reload(|| async { Ok::<_, Infallible>(epoch) })
                    .await?
            );
            assert_eq!(call(&registry, context(), PLAN_FILE).await?, expected);
        }
        Ok(())
    })
}

#[test]
fn completion_requires_registered_common_directory_owner() -> Result<()> {
    run(async |world| {
        world.plan_with_index(MODULE).await?;
        // The landed section can use its bare target even when the file is indexed.
        let plan = PLAN.replace("src/synthetic/module.py::synthetic_function", MODULE_FILE);
        write(&world.root, PLAN_FILE, &plan)?;
        git(&world.root, &["init", "--quiet"])?;
        git(&world.root, &["add", "."])?;
        git(
            &world.root,
            &["commit", "--quiet", "-m", "fixture evidence"],
        )?;
        let commit = git(&world.root, &["rev-parse", "HEAD"])?;
        world.client.execute(
            "INSERT INTO tasks (id, project_id, title, validation_criteria, labels, commits, seq_num)
             VALUES (gen_random_uuid(), $1::text::uuid, 'Fixture owner', 'Criteria',
                     '[\"covers:task-1-synthetic:1.1:1.1.1\"]'::jsonb, $2::text::jsonb, 200)",
            &[&PROJECT, &json!([commit]).to_string()],
        ).await?;

        let matched = world.caller(PLAN_FILE).await?;
        assert_eq!(matched["valid"], json!(true), "owned: {matched}");

        // Keep the registered spelling and reachable commit. Give the new checkout a
        // Git common directory that belongs to a different checkout.
        let former = world.temp.0.join("former-primary");
        let other = world.temp.0.join("other-primary");
        fs::rename(&world.root, &former)?;
        git(
            &world.temp.0,
            &[
                "clone",
                "--quiet",
                "--no-local",
                &text(&former)?,
                &text(&other)?,
            ],
        )?;
        git(
            &other,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &text(&world.root)?,
            ],
        )?;
        let distinct = world.caller(PLAN_FILE).await?;
        assert_eq!(
            distinct["valid"],
            json!(false),
            "different owner: {distinct}"
        );
        assert_eq!(distinct["symbol_validation"]["status"], json!("failed"));

        fs::remove_file(world.root.join(".git"))?;
        assert_eq!(world.caller(PLAN_FILE).await?, distinct);
        Ok(())
    })
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").context("fixture Git path")?,
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(root)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// F6, F7 and a missing file, each with no read of the file and Python's failure shape.
#[test]
fn outside_symlinked_and_missing_paths_answer_fixed_texts() -> Result<()> {
    run(async |world| {
        write(&world.root, PLAN_FILE, PLAN)?;
        let outside = world.temp.0.join("outside.md");
        fs::write(&outside, PLAN)?;
        let outside_text = refused("Plan file is outside the project checkout");
        assert_eq!(world.caller(&text(&outside)?).await?, outside_text);
        assert_eq!(world.caller("../outside.md").await?, outside_text);
        symlink(world.root.join(".gobby/plans"), world.root.join("linked"))?;
        assert_eq!(
            world.caller("linked/task-1-synthetic.md").await?,
            refused("Plan file path contains a symlink")
        );
        let missing = ".gobby/plans/task-9-absent.md";
        assert_eq!(
            world.caller(missing).await?,
            refused(&format!(
                "Plan file not found: {}",
                text(&world.root.join(missing))?
            ))
        );
        Ok(())
    })
}

/// With no verified primary root, F9 (python-differences row 146) refuses before any file read
/// with Python's checkout error shapes: for a session on another machine, a project with no
/// checkout, and a call with no verified caller project. Python reads the path as given there.
/// Every session has a machine (`sessions.machine_id` is NOT NULL); Python's machine-less path,
/// the project-header call, is the operator call of the success-shape test.
#[test]
fn unresolved_checkouts_answer_python_refusals() -> Result<()> {
    run(async |world| {
        write(&world.root, PLAN_FILE, PLAN)?;
        assert_eq!(
            world
                .call(session_context(AWAY, PROJECT), PLAN_FILE)
                .await?,
            json!({
                "success": false,
                "error": format!(
                    "Project_checkout {PROJECT} belongs to machine {AWAY_MACHINE}, not current \
                     machine {MACHINE}"
                ),
                "error_code": "machine_ownership_mismatch",
                "resource_kind": "project_checkout",
                "resource_id": PROJECT,
                "owner_machine_id": AWAY_MACHINE,
                "current_machine_id": MACHINE,
            })
        );
        assert_eq!(
            world
                .call(session_context(UNCHECKED, FOREIGN_PROJECT), PLAN_FILE)
                .await?,
            unresolved(&format!(
                "no checkout for machine {MACHINE} project {FOREIGN_PROJECT}"
            ))
        );
        // F9: an unverified call names a project it cannot prove, and an operator names none.
        let unverified = ToolContext {
            project_id: Some(PROJECT.to_owned()),
            ..Default::default()
        };
        assert_eq!(
            world.call(unverified, PLAN_FILE).await?,
            unresolved(NO_PROJECT)
        );
        assert_eq!(
            world.call(operator_context(None), PLAN_FILE).await?,
            unresolved(NO_PROJECT)
        );
        Ok(())
    })
}

/// Symbol validation is required: a stale index entry fails the plan, and an index that cannot
/// be reached fails it without naming the connection.
#[test]
fn symbol_validation_is_required() -> Result<()> {
    run(async |world| {
        world
            .plan_with_index("def synthetic_function():\n    return 2\n")
            .await?;
        let stale = world.caller(PLAN_FILE).await?;
        assert_eq!(stale["valid"], json!(false), "{stale}");
        let codes = |answer: &Value| -> Vec<String> {
            answer["symbol_validation"]["issues"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|issue| issue["blocking"] == json!(true))
                .filter_map(|issue| issue["code"].as_str().map(str::to_owned))
                .collect()
        };
        assert!(
            codes(&stale)
                .iter()
                .any(|code| code == "symbol_index_stale"),
            "{stale}"
        );
        let cut_off = registry(Arc::clone(&world.pool), connector(UNREACHABLE))?;
        let unreachable = call(&cut_off, session_context(CALLER, PROJECT), PLAN_FILE).await?;
        assert_eq!(unreachable["valid"], json!(false), "{unreachable}");
        assert!(
            codes(&unreachable)
                .iter()
                .any(|code| code == "symbol_index_unavailable"),
            "{unreachable}"
        );
        let shown = unreachable.to_string();
        for secret in [
            "unreachable-user",
            "unreachable-db",
            "127.0.0.1",
            &world.url,
        ] {
            assert!(!shown.contains(secret), "the answer names the connection");
        }
        Ok(())
    })
}

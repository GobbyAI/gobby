//! Native plan registry tests through the production MCP composition.

mod coverage_snapshot;
mod review_rounds;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use gobby_core::family::Extensions;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolError, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_daemon::mcp::routing::{Backend, BackendTable};
use gobby_test_support::hub_guard::database_url_for_tests;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::common::gw2_harness::{GatewayHarness, HarnessOptions, SEED_MACHINE_ID};

const SERVER: &str = "gobby-plans";
const PLAN: &str = "task-1-synthetic";
const FILE: &str = ".gobby/plans/task-1-synthetic.md";
const COVERAGE: &str = ".gobby/plans/coverage";
const TOKEN: &str = "plans-registry-test-fence";
const TOOLS: &[&str] = &[
    "create_plan",
    "get_plan",
    "list_plans",
    "archive_plan",
    "update_plan_hash",
    "regenerate_coverage_manifest",
    "delete_plan",
    "validate_plan",
];
const WRITES: &[&str] = &[
    "create_plan",
    "archive_plan",
    "update_plan_hash",
    "regenerate_coverage_manifest",
    "delete_plan",
];

fn corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3")
}

fn recording(suffix: &str) -> Result<Value> {
    let file = corpus().join(format!("catalog_plans_mcp_{suffix}.json"));
    Ok(serde_json::from_slice(&fs::read(file)?)?)
}

fn pool(url: &str) -> Result<Pool> {
    Ok(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-plans-registry-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?)
}

fn registry(pool: Pool) -> Result<ToolRegistry> {
    Ok(production_registry(&mut ServeDeps {
        composer_release: None,
        pool: Arc::new(pool),
        services: &mut Extensions::new(),
        worker_ops: WorkerOps::new(tokio::sync::watch::channel(None).1),
    })?)
}

#[test]
fn plans_registry_default_remains_proxy() -> Result<()> {
    let registry = registry(pool("postgresql://test@127.0.0.1:1/test")?)?;
    let routing = BackendTable::compiled_default(&registry);
    for tool in TOOLS {
        assert_eq!(routing.backend(SERVER, tool), Backend::Proxy, "{tool}");
    }
    Ok(())
}

#[test]
fn plans_registry_publishes_the_recorded_tool_surface() -> Result<()> {
    let registry = registry(pool("postgresql://test@127.0.0.1:1/test")?)?;
    let listing = recording("list_tools_gobby_plans")?;
    let expected = listing["response"]["result"]["structuredContent"]["tools"]
        .as_array()
        .context("recorded tool listing")?;
    let tools: Vec<_> = registry
        .tools(SERVER)
        .filter(|tool| TOOLS.contains(&tool.name()))
        .collect();
    assert_eq!(
        tools.iter().map(|tool| tool.name()).collect::<Vec<_>>(),
        TOOLS
    );
    for (tool, entry) in tools.into_iter().zip(expected) {
        assert_eq!(tool.name(), entry["name"].as_str().unwrap());
        assert_eq!(tool.read_only(), !WRITES.contains(&tool.name()));
        assert_eq!(tool.input_schema()["type"], "object");
    }
    let snapshot = registry
        .tool(SERVER, "get_coverage_snapshot")
        .context("native standalone coverage tool")?;
    assert!(snapshot.read_only());
    assert_eq!(snapshot.input_schema()["type"], "object");
    let invalid = recording("create_plan_invalid_kind")?;
    assert_eq!(
        registry.tool(SERVER, "create_plan").unwrap().input_schema(),
        &invalid["response"]["schema"]
    );
    assert!(matches!(
        registry.check(SERVER, "create_plan", &invalid["invocation"]["arguments"]),
        Err(ToolError::InvalidArguments(_))
    ));
    Ok(())
}

struct Hub {
    harness: GatewayHarness,
    runtime: tokio::runtime::Runtime,
}

impl Hub {
    fn open() -> Result<Self> {
        database_url_for_tests().context("plan registry rows require an isolated DATABASE_URL")?;
        let harness = GatewayHarness::start(HarnessOptions::default());
        harness.execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 2, 'fixture-secret')",
            &[&TOKEN],
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self { harness, runtime })
    }

    fn registry(&self, epoch: i64, revoke: bool) -> Result<ToolRegistry> {
        let pool = pool(self.harness.database_url())?.with_fence(WriteFence::new(TOKEN, epoch));
        if revoke {
            pool.revoke_fence();
        }
        registry(pool)
    }
}

struct Fixture {
    checkout: tempfile::TempDir,
    context: ToolContext,
}

impl Fixture {
    fn seed(hub: &GatewayHarness, project: &str, case: &Value) -> Result<Self> {
        let name = case["name"].as_str().context("recorded case name")?;
        let checkout = tempfile::tempdir_in(hub.gobby_home())?;
        let root = checkout.path().canonicalize()?;
        let root_text = root.to_str().context("fixture checkout path")?;
        fs::create_dir(root.join(".gobby"))?;
        fs::write(
            root.join(".gobby/project.json"),
            json!({"id": project, "name": name}).to_string(),
        )?;
        hub.execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
            &[&project, &name],
        );
        hub.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&SEED_MACHINE_ID, &project, &root_text],
        );
        let session = case["fixture_session_id"]
            .as_str()
            .map_or_else(|| Uuid::new_v4().to_string(), str::to_owned);
        hub.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, workspace_path)
             VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active', $4)",
            &[&session, &SEED_MACHINE_ID, &project, &root_text],
        );
        let owner: String = hub.query(
            "SELECT owner_user_id::text FROM machines WHERE id = $1::text::uuid",
            &[&SEED_MACHINE_ID],
        )[0]
        .try_get(0)?;
        let mut db = postgres::Client::connect(hub.database_url(), postgres::NoTls)?;
        for step in case["seed"].as_array().context("case seed")? {
            if let Some(file) = step.get("file") {
                let path = root.join(file["path"].as_str().context("seed file path")?);
                fs::create_dir_all(path.parent().context("file parent")?)?;
                fs::write(path, file["text"].as_str().context("seed file text")?)?;
            } else if let Some(sql) = step["sql"].as_str() {
                db.batch_execute(&fs::read_to_string(corpus().join("seeds").join(sql))?)?;
            } else if step.get("principal").is_none() && step.get("project").is_none() {
                bail!("unsupported seed: {step}");
            }
        }
        Ok(Self {
            checkout,
            context: ToolContext {
                session_id: Some(session.clone()),
                project_id: Some(project.to_owned()),
                machine_id: Some(SEED_MACHINE_ID.to_owned()),
                caller: Some(ToolCaller::Session {
                    session_id: session,
                    project_id: project.to_owned(),
                    user_id: Some(owner),
                }),
                ..ToolContext::default()
            },
        })
    }

    fn root(&self) -> &Path {
        self.checkout.path()
    }

    fn rows(&self, hub: &GatewayHarness) -> Vec<Value> {
        hub.query(
            "SELECT to_jsonb(plans) FROM plans WHERE project_id = $1::text::uuid ORDER BY plan_id",
            &[&self.context.project_id],
        )
        .into_iter()
        .map(|row| row.get(0))
        .collect()
    }
}

fn compare_reply(expected: &Value, actual: &mut Value) -> Result<()> {
    if expected == "@mask@" {
        *actual = expected.clone();
    } else if expected
        .as_str()
        .is_some_and(|text| text.starts_with("@uuid:"))
    {
        Uuid::parse_str(actual.as_str().context("generated UUID")?)?;
        *actual = expected.clone();
    } else if let (Some(expected), Some(actual)) = (expected.as_object(), actual.as_object_mut()) {
        for (key, value) in expected {
            compare_reply(
                value,
                actual
                    .get_mut(key)
                    .with_context(|| format!("missing reply key {key}"))?,
            )?;
        }
    } else if let (Some(expected), Some(actual)) = (expected.as_array(), actual.as_array_mut()) {
        assert_eq!(expected.len(), actual.len());
        for (expected, actual) in expected.iter().zip(actual) {
            compare_reply(expected, actual)?;
        }
    }
    Ok(())
}

fn assert_delta(case: &Value, before: &[Value], after: &[Value]) {
    let recorded = &case["db_delta"][0]["recorded"];
    if recorded.is_null()
        || (recorded["added"] == json!([])
            && recorded["removed"] == json!([])
            && recorded["changed"] == json!([]))
    {
        assert_eq!(before, after);
        return;
    }
    for added in recorded["added"].as_array().unwrap() {
        let row = after
            .iter()
            .find(|row| row["plan_id"] == added["plan_id"])
            .unwrap();
        for (field, value) in added.as_object().unwrap() {
            assert_eq!(&row[field], value, "{field}");
        }
    }
    for removed in recorded["removed"].as_array().unwrap() {
        let id = &removed["plan_id"];
        assert!(before.iter().any(|row| &row["plan_id"] == id));
        assert!(after.iter().all(|row| &row["plan_id"] != id));
    }
    for changed in recorded["changed"].as_array().unwrap() {
        let id = &changed["key"]["plan_id"];
        let field = changed["column"].as_str().unwrap();
        let old = before.iter().find(|row| &row["plan_id"] == id).unwrap();
        let new = after.iter().find(|row| &row["plan_id"] == id).unwrap();
        assert_eq!(old[field], changed["before"], "{field}");
        assert_eq!(new[field], changed["after"], "{field}");
    }
}

fn replay(
    hub: &Hub,
    registry: &ToolRegistry,
    suffix: &str,
    validation_project: &str,
) -> Result<()> {
    let case = recording(suffix)?;
    let mut args = case["invocation"]["arguments"].clone();
    let project = case["invocation"]["arguments"]["project"]
        .as_str()
        .unwrap_or(validation_project);
    let fixture = Fixture::seed(&hub.harness, project, &case)?;
    if let Some(path) = args["plan_path"].as_str() {
        args["plan_path"] = json!(
            path.replace(
                "@checkout@",
                fixture
                    .root()
                    .canonicalize()?
                    .to_str()
                    .context("checkout")?
            )
        );
    }
    let tool = case["invocation"]["tool"]
        .as_str()
        .context("recorded tool")?;
    let before = fixture.rows(&hub.harness);
    let mut actual =
        hub.runtime
            .block_on(registry.call(SERVER, tool, fixture.context.clone(), args))?;
    let mut expected = case["response"]
        .get("result")
        .unwrap_or(&case["response"])
        .clone();
    if expected["ok"] == false {
        // The gateway adds this field to a handler refusal.
        expected.as_object_mut().unwrap().remove("success");
    }
    if tool == "regenerate_coverage_manifest" {
        let manifest = Path::new(actual["manifest_path"].as_str().context("manifest path")?);
        assert_eq!(
            manifest,
            fixture
                .root()
                .canonicalize()?
                .join(COVERAGE)
                .join(project)
                .join("1/task-1-synthetic.coverage.yaml")
        );
        assert!(fs::read_to_string(manifest)?.contains("plan_id: task-1-synthetic"));
    }
    compare_reply(&expected, &mut actual)?;
    assert_eq!(actual, expected, "{suffix}");
    assert_delta(&case, &before, &fixture.rows(&hub.harness));
    if tool == "archive_plan" {
        assert!(!fixture.root().join(FILE).exists());
        let moved = fixture
            .root()
            .join(".gobby/plans/completed/task-1-synthetic.md");
        let recorded_file = case["seed"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|step| step["file"]["text"].as_str())
            .context("original plan bytes")?;
        assert_eq!(fs::read_to_string(moved)?, recorded_file);
    }
    Ok(())
}

#[test]
fn plans_registry_replays_python_responses_and_rows() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    for suffix in [
        "get_plan_by_id",
        "get_plan_by_ref",
        "get_plan_not_found",
        "list_plans_state_filter",
        "list_plans_by_project",
        "create_plan_ok",
        "create_plan_without_root_task_ref",
        "create_plan_duplicate",
        "create_plan_reactivate_archived",
        "archive_plan_ok",
        "archive_plan_with_reason",
        "delete_plan_ok",
        "update_plan_hash_match",
        "update_plan_hash_drift",
        "regenerate_coverage_manifest_ok",
    ] {
        replay(&hub, &registry, suffix, "").with_context(|| suffix.to_owned())?;
    }
    for (suffix, project) in [
        (
            "validate_plan_valid",
            "041b5ff2-183a-5a19-816b-5397d33fe9d2",
        ),
        (
            "validate_plan_missing_file",
            "e88b6674-d0ca-5a81-b7ca-080fbb55965e",
        ),
        (
            "validate_plan_contract_invalid",
            "97c7a41f-d469-5490-b9d8-c312e63a2b5c",
        ),
        (
            "validate_plan_with_warning",
            "b3229a53-8f50-55be-ab4c-ecb844795c08",
        ),
    ] {
        replay(&hub, &registry, suffix, project).with_context(|| suffix.to_owned())?;
    }
    hub.harness.teardown();
    Ok(())
}

fn assert_refused(reply: &Value, why: &str) {
    assert!(
        reply["ok"] == false || reply["valid"] == false,
        "{why}: {reply}"
    );
}

#[test]
fn plans_registry_registers_checkout_root_files_with_legacy_metadata() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let case = recording("create_plan_ok")?;
    let project = case["invocation"]["arguments"]["project"]
        .as_str()
        .context("fixture project")?;
    let fixture = Fixture::seed(&hub.harness, project, &case)?;
    fs::write(fixture.root().join("README.md"), "# Example checkout\n")?;
    fs::remove_dir_all(fixture.root().join(".gobby/plans"))?;
    let call = |tool, args| {
        hub.runtime
            .block_on(registry.call(SERVER, tool, fixture.context.clone(), args))
    };
    let explicit = call(
        "create_plan",
        json!({"plan_id": "cli-v2-readme", "plan_path": "README.md",
            "plan_kind": "strategy", "root_task_ref": "#1"}),
    )?;
    assert_eq!(explicit["ok"], true, "{explicit}");
    assert_eq!(explicit["plan"]["plan_path"], "README.md");
    assert_eq!(explicit["plan"]["root_task_ref"], "1");

    fs::create_dir(fixture.root().join("docs"))?;
    fs::write(
        fixture.root().join("docs/roadmap.md"),
        "---\nroot_task_ref: '#1'\n---\n# Roadmap\n",
    )?;
    let inferred = call(
        "create_plan",
        json!({"plan_id": "roadmap", "plan_path": "docs/roadmap.md", "plan_kind": "strategy"}),
    )?;
    assert_eq!(inferred["ok"], true, "{inferred}");
    let stored = call("get_plan", json!({"plan_id_or_ref": "roadmap"}))?;
    assert_eq!(stored["plan"]["plan_path"], "docs/roadmap.md", "{stored}");
    assert_eq!(stored["plan"]["root_task_ref"], "1");
    let outside = tempfile::tempdir()?;
    let outside_file = outside.path().join("outside.md");
    fs::write(&outside_file, "# Outside the checkout\n")?;
    let refused = call(
        "create_plan",
        json!({"plan_id": "outside", "plan_path": outside_file,
            "plan_kind": "strategy", "root_task_ref": "#1"}),
    )?;
    assert_refused(&refused, "outside the checkout");
    assert_eq!(fixture.rows(&hub.harness).len(), 2);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn plans_registry_manages_implementation_plans_outside_the_managed_folder() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let case = recording("create_plan_ok")?;
    let project = case["invocation"]["arguments"]["project"]
        .as_str()
        .context("fixture project")?;
    let fixture = Fixture::seed(&hub.harness, project, &case)?;
    let source = "docs/task-1-synthetic.md";
    let file = fixture.root().join(source);
    fs::create_dir(fixture.root().join("docs"))?;
    fs::copy(fixture.root().join(FILE), &file)?;
    let call = |tool, args| {
        hub.runtime
            .block_on(registry.call(SERVER, tool, fixture.context.clone(), args))
    };
    let created = call(
        "create_plan",
        json!({"plan_id": PLAN, "plan_path": source, "root_task_ref": "#1"}),
    )?;
    assert_eq!(created["ok"], true, "{created}");
    assert_eq!(created["plan"]["plan_path"], source);

    let edited = fs::read_to_string(&file)?.replace("Body.", "Updated deliverable.");
    fs::write(&file, &edited)?;
    let selector = json!({"plan_id": PLAN});
    let updated = call("update_plan_hash", selector.clone())?;
    assert_eq!(updated["ok"], true, "{updated}");
    assert_ne!(updated["plan"]["plan_hash"], created["plan"]["plan_hash"]);
    let regenerated = call("regenerate_coverage_manifest", selector.clone())?;
    let manifest = PathBuf::from(
        regenerated["manifest_path"]
            .as_str()
            .with_context(|| format!("regenerate coverage: {regenerated}"))?,
    );
    assert!(manifest.starts_with(fixture.root().join(COVERAGE)));
    assert!(manifest.is_file());

    let alias = Path::new(".gobby/plans").join(source);
    fs::create_dir_all(fixture.root().join(alias.parent().context("alias parent")?))?;
    fs::hard_link(&file, fixture.root().join(&alias))?;
    let archived = call("archive_plan", selector.clone())?;
    assert_eq!(archived["ok"], true, "{archived}");
    let destination = ".gobby/plans/completed/docs/task-1-synthetic.md";
    assert_eq!(archived["plan"]["plan_path"], destination);
    assert_eq!(archived["plan"]["state"], "archived");
    assert_eq!(
        fs::read_to_string(fixture.root().join(destination))?,
        edited
    );
    assert!(!file.exists());
    assert!(!manifest.exists());
    let retried = call("archive_plan", selector)?;
    assert_eq!(retried["plan"], archived["plan"]);
    assert_eq!(retried["ok"], true, "{retried}");
    assert_eq!(retried["retained_source_links"], json!([alias]));
    assert_eq!(fs::read_to_string(fixture.root().join(alias))?, edited);
    assert!(!file.exists());
    hub.harness.teardown();
    Ok(())
}

#[test]
fn plans_registry_archives_missing_original_and_removes_coverage() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let case = recording("archive_plan_ok")?;
    let arguments = case["invocation"]["arguments"].clone();
    let project = arguments["project"].as_str().context("fixture project")?;
    let fixture = Fixture::seed(&hub.harness, project, &case)?;
    let call = |tool| {
        hub.runtime.block_on(registry.call(
            SERVER,
            tool,
            fixture.context.clone(),
            arguments.clone(),
        ))
    };
    let updated = call("update_plan_hash")?;
    assert_eq!(updated["ok"], true, "{updated}");
    let regenerated = call("regenerate_coverage_manifest")?;
    let manifest = PathBuf::from(
        regenerated["manifest_path"]
            .as_str()
            .with_context(|| format!("regenerate coverage: {regenerated}"))?,
    );
    assert!(manifest.is_file());
    fs::remove_file(fixture.root().join(FILE))?;
    let archived = call("archive_plan")?;
    assert_eq!(archived["ok"], true, "{archived}");
    assert_eq!(archived["plan"]["state"], "archived");
    let destination = ".gobby/plans/completed/task-1-synthetic.md";
    assert_eq!(archived["plan"]["plan_path"], destination);
    assert!(!fixture.root().join(destination).exists());
    assert!(!manifest.exists());
    assert_eq!(call("archive_plan")?, archived);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn plans_registry_validates_checkout_root_with_standard_and_expansion_modes() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let case = recording("validate_plan_valid")?;
    let project = "041b5ff2-183a-5a19-816b-5397d33fe9d2";
    let fixture = Fixture::seed(&hub.harness, project, &case)?;
    let path = "cli-fixture-plan.md";
    fs::copy(fixture.root().join(FILE), fixture.root().join(path))?;
    fs::remove_dir_all(fixture.root().join(".gobby/plans"))?;
    let call = |args| {
        hub.runtime
            .block_on(registry.call(SERVER, "validate_plan", fixture.context.clone(), args))
    };
    let standard = call(json!({"plan_file": path, "mode": "standard"}))?;
    assert_eq!(standard["valid"], true, "{standard}");
    let expansion = call(json!({"plan_file": path, "mode": "expansion"}))?;
    assert_eq!(expansion["valid"], false, "{expansion}");
    assert!(expansion["errors"].to_string().contains("missing manifest"));
    let selected = call(json!({"plan_file": path, "mode": "standard", "project": fixture.root()}))?;
    assert_eq!(
        selected["symbol_validation"]["status"], "failed",
        "{selected}"
    );

    use std::os::unix::fs::symlink;
    symlink(path, fixture.root().join("linked.md"))?;
    let linked = call(json!({"plan_file": "linked.md", "mode": "standard"}))?;
    assert_eq!(
        linked["errors"],
        json!(["Plan file path contains a symlink"])
    );
    let foreign_project = Uuid::new_v4().to_string();
    let foreign = Fixture::seed(
        &hub.harness,
        &foreign_project,
        &json!({"name": "other-validation-project", "seed": []}),
    )?;
    fs::copy(fixture.root().join(path), foreign.root().join(path))?;
    let outside = call(json!({"plan_file": foreign.root().join(path), "mode": "standard"}))?;
    assert_eq!(outside["valid"], false, "{outside}");
    assert!(
        outside["errors"].to_string().contains("outside"),
        "{outside}"
    );
    let mut agent = fixture.context.clone();
    let Some(ToolCaller::Session {
        session_id,
        user_id,
        project_id,
    }) = agent.caller.take()
    else {
        bail!("fixture requires a verified caller");
    };
    agent.caller = Some(ToolCaller::Agent {
        session_id,
        user_id,
        project_id,
        agent_run_id: None,
    });
    let foreign_selection = hub.runtime.block_on(registry.call(
        SERVER,
        "validate_plan",
        agent,
        json!({"plan_file": path, "project": foreign_project, "mode": "standard"}),
    ))?;
    assert_eq!(foreign_selection["valid"], false, "{foreign_selection}");
    assert!(foreign_selection["errors"].to_string().contains("project"));
    hub.harness.teardown();
    Ok(())
}

#[test]
fn plans_registry_path_and_metadata_refusals_have_no_effects() -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, symlink};

    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let case = recording("regenerate_coverage_manifest_ok")?;
    let project = case["invocation"]["arguments"]["project"].as_str().unwrap();
    let fixture = Fixture::seed(&hub.harness, project, &case)?;
    let call = |tool, args| {
        hub.runtime
            .block_on(registry.call(SERVER, tool, fixture.context.clone(), args))
    };
    let file = fixture.root().join(FILE);
    let original = fs::read(&file)?;
    let outside = tempfile::tempdir()?;
    let target = outside.path().join("outside.md");
    fs::write(&target, &original)?;
    fs::remove_file(&file)?;
    symlink(&target, &file)?;
    let before = fixture.rows(&hub.harness);
    let reply = call("validate_plan", json!({"plan_file": FILE}))?;
    assert_eq!(
        reply["errors"],
        json!(["Plan file path contains a symlink"])
    );
    let args = json!({"plan_id": PLAN, "project": project});
    assert_refused(
        &call("regenerate_coverage_manifest", args.clone())?,
        "symlink",
    );
    for tool in ["archive_plan", "update_plan_hash"] {
        let reply = call(tool, args.clone())?;
        assert_refused(&reply, tool);
        assert_eq!(reply["message"], "Plan file path contains a symlink");
    }
    assert_eq!(fs::read(&target)?, original);
    assert!(fs::symlink_metadata(&file)?.is_symlink());
    assert_eq!(fixture.rows(&hub.harness), before);

    fs::remove_file(&file)?;
    let invalid = b"# Invalid contract\n";
    fs::write(&file, invalid)?;
    let hash = format!("{:x}", Sha256::digest(invalid));
    let set_hash = "UPDATE plans SET plan_hash = $1
                    WHERE project_id = $2::text::uuid AND plan_id = $3";
    hub.harness.execute(set_hash, &[&hash, &project, &PLAN]);
    assert_refused(
        &call("regenerate_coverage_manifest", args.clone())?,
        "invalid contract",
    );
    assert_eq!(fs::read(&file)?, invalid);
    assert_eq!(fixture.rows(&hub.harness)[0]["plan_hash"], hash);
    hub.harness.execute(
        set_hash,
        &[&before[0]["plan_hash"].as_str().unwrap(), &project, &PLAN],
    );
    fs::write(&file, &original)?;
    let recovery = fixture.root().join(".gobby/.project-update-recovery");
    fs::DirBuilder::new().mode(0o700).create(&recovery)?;
    fs::write(recovery.join("pending"), b"interrupted update")?;
    let reply = call("archive_plan", args)?;
    assert_refused(&reply, "project metadata recovery pending");
    assert!(
        reply.to_string().to_lowercase().contains("recovery"),
        "{reply}"
    );
    assert_eq!(fs::read(&file)?, original);
    assert_eq!(fixture.rows(&hub.harness), before);
    assert!(!fixture.root().join(".gobby/plans/completed").exists());
    assert!(!fixture.root().join(COVERAGE).exists());
    hub.harness.teardown();
    Ok(())
}

#[test]
fn plans_registry_writes_refuse_superseded_and_revoked_leases() -> Result<()> {
    let hub = Hub::open()?;
    let case = recording("regenerate_coverage_manifest_ok")?;
    let project = case["invocation"]["arguments"]["project"].as_str().unwrap();
    let fixture = Fixture::seed(&hub.harness, project, &case)?;
    let before = fixture.rows(&hub.harness);
    let file = fixture.root().join(FILE);
    let original = fs::read(&file)?;
    for (lease, epoch, revoke) in [("superseded", 1, false), ("revoked", 2, true)] {
        let registry = hub.registry(epoch, revoke)?;
        for tool in WRITES {
            let args = if *tool == "create_plan" {
                json!({
                    "plan_id": "fresh",
                    "plan_path": FILE,
                    "plan_kind": "strategy",
                    "root_task_ref": "#1",
                    "project": project
                })
            } else {
                json!({"plan_id": PLAN, "project": project})
            };
            match hub
                .runtime
                .block_on(registry.call(SERVER, tool, fixture.context.clone(), args))
            {
                Ok(reply) => assert_refused(&reply, &format!("{lease} {tool}")),
                Err(ToolError::Failed { .. }) => {}
                Err(error) => bail!("{lease} {tool} did not reach the write gate: {error}"),
            }
            assert_eq!(fixture.rows(&hub.harness), before, "{lease} {tool}");
            assert_eq!(fs::read(&file)?, original, "{lease} {tool}");
            assert!(!fixture.root().join(".gobby/plans/completed").exists());
            assert!(!fixture.root().join(COVERAGE).exists());
        }
    }
    hub.harness.teardown();
    Ok(())
}

#[test]
fn plans_registry_archive_commit_failure_leaves_the_source_available_for_retry() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let case = recording("archive_plan_ok")?;
    let args = case["invocation"]["arguments"].clone();
    let project = args["project"].as_str().context("case project")?;
    let fixture = Fixture::seed(&hub.harness, project, &case)?;
    let source = fixture.root().join(FILE);
    let destination = fixture
        .root()
        .join(".gobby/plans/completed/task-1-synthetic.md");
    let original = fs::read(&source)?;
    let before = fixture.rows(&hub.harness);
    let mut db = postgres::Client::connect(hub.harness.database_url(), postgres::NoTls)?;
    db.batch_execute(
        "CREATE FUNCTION refuse_archive_for_test() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN
             RAISE EXCEPTION 'fixture refused archive commit';
           END; $$;
         CREATE CONSTRAINT TRIGGER refuse_archive_for_test
           AFTER UPDATE ON plans DEFERRABLE INITIALLY DEFERRED
           FOR EACH ROW WHEN (NEW.state = 'archived')
           EXECUTE FUNCTION refuse_archive_for_test();",
    )?;
    let call = || {
        hub.runtime.block_on(registry.call(
            SERVER,
            "archive_plan",
            fixture.context.clone(),
            args.clone(),
        ))
    };
    assert_refused(&call()?, "deferred constraint rejected COMMIT");
    assert_eq!(fixture.rows(&hub.harness), before);
    assert_eq!(fs::read(&source)?, original);
    assert!(!destination.exists());

    db.batch_execute("DROP TRIGGER refuse_archive_for_test ON plans")?;
    fs::create_dir_all(destination.parent().context("archive parent")?)?;
    let occupied = b"A different file already lives here.\n";
    fs::write(&destination, occupied)?;
    let collision = call()?;
    assert_refused(&collision, "different file at archive destination");
    assert!(
        collision["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("archive destination already exists:"))
    );
    assert_eq!(fixture.rows(&hub.harness), before);
    assert_eq!(fs::read(&source)?, original);
    assert_eq!(fs::read(&destination)?, occupied);
    fs::remove_file(&destination)?;

    let answer = call()?;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(fixture.rows(&hub.harness)[0]["state"], "archived");
    assert!(!source.exists());
    assert_eq!(fs::read(destination)?, original);
    drop(db);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn plans_registry_explicit_project_uses_that_projects_registered_checkout() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let caller_case = recording("get_plan_by_id")?;
    let caller_project = caller_case["invocation"]["arguments"]["project"]
        .as_str()
        .context("caller project")?;
    let caller = Fixture::seed(&hub.harness, caller_project, &caller_case)?;
    let target_case = recording("archive_plan_ok")?;
    let args = target_case["invocation"]["arguments"].clone();
    let target_project = target_case["invocation"]["arguments"]["project"]
        .as_str()
        .context("target project")?;
    let target = Fixture::seed(&hub.harness, target_project, &target_case)?;
    let caller_before = caller.rows(&hub.harness);
    let caller_bytes = fs::read(caller.root().join(FILE))?;
    let answer = hub.runtime.block_on(registry.call(
        SERVER,
        "archive_plan",
        caller.context.clone(),
        args,
    ))?;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["plan"]["project_id"], target_project);
    assert_eq!(target.rows(&hub.harness)[0]["state"], "archived");
    assert!(!target.root().join(FILE).exists());
    assert_eq!(caller.rows(&hub.harness), caller_before);
    assert_eq!(fs::read(caller.root().join(FILE))?, caller_bytes);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn plans_registry_refuses_unknown_unregistered_and_foreign_machine_targets() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let case = recording("archive_plan_ok")?;
    let args = case["invocation"]["arguments"].clone();
    let project = args["project"].as_str().context("target project")?;
    let fixture = Fixture::seed(&hub.harness, project, &case)?;
    let before = fixture.rows(&hub.harness);
    let file = fixture.root().join(FILE);
    let original = fs::read(&file)?;
    let call = |context, args| {
        hub.runtime
            .block_on(registry.call(SERVER, "archive_plan", context, args))
    };
    let unregistered = fixture.root().join(".gobby/plans");
    for selector in ["unknown-registry-project", unregistered.to_str().unwrap()] {
        let reply = call(
            fixture.context.clone(),
            json!({"plan_id": PLAN, "project": selector}),
        )?;
        assert_refused(&reply, selector);
        assert_eq!(reply["error"], "invalid_project");
    }
    let mut anonymous = fixture.context.clone();
    anonymous.caller = None;
    assert_refused(&call(anonymous, args.clone())?, "unauthenticated");

    let machine = Uuid::new_v4().to_string();
    hub.harness.execute(
        "WITH owner AS (
            INSERT INTO users (id, email, name, password_hash)
            VALUES (gen_random_uuid(), 'other-plan-owner@example.invalid', 'other owner', 'unused')
            RETURNING id
         )
         INSERT INTO machines (id, owner_user_id) SELECT $1::text::uuid, id FROM owner",
        &[&machine],
    );
    hub.harness.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
        &[&machine, &project, &fixture.root().to_str().unwrap()],
    );
    let mut foreign_machine = fixture.context.clone();
    foreign_machine.machine_id = Some(machine);
    assert_refused(
        &call(foreign_machine, args.clone())?,
        "another user's machine",
    );

    hub.harness.execute(
        "DELETE FROM project_checkouts WHERE project_id = $1::text::uuid
         AND machine_id = $2::text::uuid",
        &[&project, &SEED_MACHINE_ID],
    );
    assert_refused(
        &call(fixture.context.clone(), args)?,
        "known project without a checkout on this machine",
    );
    assert_eq!(fixture.rows(&hub.harness), before);
    assert_eq!(fs::read(file)?, original);
    assert!(!fixture.root().join(".gobby/plans/completed").exists());
    hub.harness.teardown();
    Ok(())
}

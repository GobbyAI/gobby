//! The YAML files the agent-definition tools write and remove, through the tools themselves.
//!
//! Oracle: `fixtures/agent_export_oracle.json`, the bytes Python's `write_agent_template`
//! (`src/gobby/workflows/template_writer.py:79-97`) wrote for the same four writes. What has no
//! recorded bytes cites the Python lines it follows. `_agents.py` and `_auto_export.py` are the
//! files under `src/gobby/mcp_proxy/tools/workflows/`. Every credential is synthetic, and the
//! Gobby home and the projects are scratch folders.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_templates::mcp::family;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use postgres::Client;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::runtime::{Builder, Runtime};

const ORACLE: &str = include_str!("fixtures/agent_export_oracle.json");
const SERVER: &str = "gobby-workflows";
const PROJECT: &str = "4b000000-0000-4000-8000-000000000001";
const OTHER_PROJECT: &str = "4b000000-0000-4000-8000-000000000002";
const USER: &str = "4c000000-0000-4000-8000-000000000001";
/// A synthetic endpoint credential, which no file and no answer may carry.
const TOKEN: &str = "synthetic-endpoint-credential";

fn isolated_database() -> Option<RunDatabase> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return None;
        }
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let identity = schema_identity();
    Some(
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("start an isolated migrated database"),
    )
}

struct Tools {
    registry: ToolRegistry,
    runtime: Runtime,
    client: Client,
    /// The scratch folder, with no symlink on its path.
    root: PathBuf,
    _files: TempDir,
    _database: RunDatabase,
}

impl Tools {
    fn open() -> Option<Self> {
        let database = isolated_database()?;
        let mut client = connect_readwrite_without_grant(database.url()).expect("connect");
        for project in [PROJECT, OTHER_PROJECT] {
            client
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $1)",
                    &[&project],
                )
                .expect("seed a project");
        }
        let files = tempfile::tempdir().expect("a scratch folder");
        let root = files.path().canonicalize().expect("a real path");
        fs::create_dir(root.join("home")).expect("a scratch home");
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-agent-export-test".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("fixture pool");
        let tools = family(Arc::new(pool), |_| Vec::new(), root.join("home"));
        Some(Self {
            registry: ToolRegistry::new(vec![tools]).expect("the family registers"),
            runtime: Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime"),
            client,
            root,
            _files: files,
            _database: database,
        })
    }

    /// A new project folder.
    fn project(&self, name: &str) -> PathBuf {
        let project = self.root.join(name);
        fs::create_dir(&project).expect("a scratch project");
        project
    }

    /// The exported file of `name` under the Gobby home.
    fn home_file(&self, name: &str) -> PathBuf {
        exported(&self.root.join("home"), name)
    }

    /// The tool's answer to a caller the writes admit, calling from `PROJECT`.
    fn call(&self, tool: &str, arguments: Value) -> Value {
        let context = ToolContext {
            project_id: Some(PROJECT.to_owned()),
            caller: Some(ToolCaller::ApiKey {
                user_id: USER.to_owned(),
            }),
            ..ToolContext::default()
        };
        let answer = self
            .runtime
            .block_on(self.registry.call(SERVER, tool, context, arguments))
            .unwrap_or_else(|error| panic!("{tool}: {error}"));
        // A refused call exports nothing either, which the tests would read as a pass.
        assert_ne!(answer["success"], false, "{tool}: {answer}");
        answer
    }

    /// A live row.
    fn seed(&mut self, name: &str, project_id: &str, tag: &str) {
        self.client
            .execute(
                "INSERT INTO agent_definitions (id, project_id, name, enabled, source, tags,
                     created_at, updated_at, definition_json)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2, true, 'installed',
                     jsonb_build_array($3::text), now(), now(), $4::text::jsonb)",
                &[&project_id, &name, &tag, &definition(json!({})).to_string()],
            )
            .expect("seed an agent row");
    }

    /// One path of the global row's stored body.
    fn stored(&mut self, name: &str, path: &[&str]) -> Value {
        let path: Vec<String> = path.iter().map(|&key| key.to_owned()).collect();
        let text: String = self
            .client
            .query_one(
                "SELECT (definition_json #> $2)::text FROM agent_definitions
                  WHERE name = $1 AND project_id IS NULL AND deleted_at IS NULL",
                &[&name, &path],
            )
            .expect("read a row")
            .get(0);
        serde_json::from_str(&text).expect("a body is JSON")
    }
}

/// A definition with `extra` keys on top. The model requires the prompt and the selectors.
fn definition(extra: Value) -> Value {
    let mut definition = json!({
        "prompts": {"agent": "Synthetic agent prompt."},
        "workflows": {"rule_selectors": {"include": [], "exclude": []}},
    });
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            definition[key] = value;
        }
    }
    definition
}

/// The file of `name` under a Gobby home or a project's `.gobby` folder.
fn exported(root: &Path, name: &str) -> PathBuf {
    root.join("workflows/agents").join(format!("{name}.yaml"))
}

fn project_file(project: &Path, name: &str) -> PathBuf {
    exported(&project.join(".gobby"), name)
}

fn text(file: &Path) -> Option<String> {
    fs::read_to_string(file).ok()
}

/// Writes `file` as an earlier export would have left it.
fn place(file: &Path) {
    fs::create_dir_all(file.parent().expect("a folder")).expect("the kind folder");
    fs::write(file, "type: agent\n").expect("an exported file");
}

/// `_auto_export.py:46-73,83-96`. A reference that is never resolved names a variable every
/// process has.
#[test]
fn auto_export_refuses_literal_token_and_uses_installed_name_tags() {
    let Some(mut tools) = Tools::open() else {
        return;
    };
    let project = tools.project("project");
    let cases = [
        ("null", Value::Null, "api_token: null"),
        ("empty", json!(""), "api_token: ''"),
        ("reference", json!("${PATH}"), "api_token: ${PATH}"),
    ];
    let mut written = Vec::new();
    for (name, token, line) in &cases {
        tools.call(
            "create_agent_definition",
            json!({
                "name": name,
                "definition": definition(json!({"api_token": token})),
                "project_path": project,
            }),
        );
        let file = text(&project_file(&project, name)).unwrap_or_default();
        written.push((*name, file.lines().any(|shown| shown == *line)));
    }
    assert_eq!(
        written,
        [("null", true), ("empty", true), ("reference", true)]
    );

    let with_default = format!("${{PATH:-{TOKEN}}}");
    let around = format!("${{PATH}}{TOKEN}");
    for (name, token) in [
        ("literal", TOKEN),
        ("defaulted", with_default.as_str()),
        ("empty-default", "${PATH:-}"),
        ("surrounded", around.as_str()),
    ] {
        let created = tools.call(
            "create_agent_definition",
            json!({
                "name": name,
                "definition": definition(json!({"api_token": token})),
                "project_path": project,
            }),
        );
        let edited = tools.call(
            "update_agent_rules",
            json!({"name": name, "add": ["synthetic-rule"], "make_template": true}),
        );
        assert_eq!(created["agent"]["name"], name);
        assert_eq!(edited, json!({"rules": ["synthetic-rule"]}));
        assert!(!created.to_string().contains(TOKEN), "{name}");
        assert_eq!(tools.stored(name, &["api_token"]), token);
        assert_eq!(text(&project_file(&project, name)), None);
        assert_eq!(text(&tools.home_file(name)), None);
    }
    let folder = project.join(".gobby/workflows/agents");
    assert_eq!(fs::read_dir(folder).expect("the kind folder").count(), 3);

    // Another project's row of the same name decides by its tag, while it is live.
    let name = "shared";
    tools.seed(name, OTHER_PROJECT, "gobby");
    tools.call(
        "create_agent_definition",
        json!({"name": name, "definition": definition(json!({})), "project_path": project}),
    );
    let file = project_file(&project, name);
    assert_eq!(text(&file), None);
    for change in [
        "tags = '[\"user\"]'",
        "tags = '[\"gobby\"]', deleted_at = now()",
    ] {
        tools
            .client
            .execute(
                &format!("UPDATE agent_definitions SET {change} WHERE project_id IS NOT NULL"),
                &[],
            )
            .expect("change the other row");
        tools.call(
            "update_agent_rules",
            json!({"name": name, "project_path": project}),
        );
        assert!(file.exists(), "{change}");
        fs::remove_file(&file).expect("remove the export");
    }
}

/// `_agents.py:199,329,378,412` and `_auto_export.py:76-151`: each write exports the whole
/// stored row, to the home when `make_template` is set and to the project otherwise.
#[test]
fn definition_writes_export_the_stored_row_to_the_project_or_the_home() {
    let Some(tools) = Tools::open() else {
        return;
    };
    let oracle: Value = serde_json::from_str(ORACLE).expect("the oracle is JSON");
    let name = oracle["name"].as_str().expect("a name");
    let yaml = |write: &str| oracle["yaml"][write].as_str().map(str::to_owned);
    let project = tools.project("project");
    let (in_project, in_home) = (project_file(&project, name), tools.home_file(name));

    tools.call(
        "create_agent_definition",
        json!({"name": name, "definition": oracle["definition"], "project_path": project}),
    );
    assert_eq!(text(&in_project), yaml("create"));
    assert_eq!(text(&in_home), None);
    tools.call(
        "update_agent_rules",
        json!({
            "name": name,
            "add": oracle["add"],
            "project_path": project,
            "make_template": true,
        }),
    );
    assert_eq!(text(&in_project), yaml("create"));
    assert_eq!(text(&in_home), yaml("rules"));
    tools.call(
        "update_agent_variables",
        json!({"name": name, "set_vars": oracle["set_vars"], "project_path": project}),
    );
    assert_eq!(text(&in_project), yaml("variables"));
    let program = &oracle["step_workflow"];
    tools.call(
        "update_agent_step_workflow",
        json!({"name": name, "step_workflow": program, "make_template": true}),
    );
    assert_eq!(text(&in_home), yaml("step_workflow"));
    fs::remove_file(&in_project).expect("remove the project's export");
    tools.call(
        "update_agent_step_workflow",
        json!({"name": name, "clear_step_workflow": true, "project_path": project}),
    );
    assert_eq!(text(&in_project), yaml("variables"));

    // Nothing below writes a file: a toggle, a step call that only reads, an empty
    // destination, and a project inside the Gobby source tree (`utils/dev.py:43-85`). The
    // marker folder alone makes a source tree; Python also asks for the project file.
    let source = tools.project("source");
    fs::create_dir_all(source.join("src/gobby/install/shared")).expect("the source marker");
    let inside = source.join("src");
    fs::remove_file(&in_project).expect("remove the project's export");
    fs::remove_file(&in_home).expect("remove the home's export");
    tools.call(
        "toggle_agent_definition",
        json!({"name": name, "enabled": false}),
    );
    for arguments in [
        json!({"name": name, "project_path": project, "make_template": true}),
        json!({"name": name, "step_workflow": program, "project_path": ""}),
        json!({"name": name, "step_workflow": program, "project_path": inside}),
        json!({
            "name": name,
            "step_workflow": program,
            "project_path": inside,
            "make_template": true,
        }),
    ] {
        tools.call("update_agent_step_workflow", arguments);
    }
    assert_eq!(text(&in_project), None);
    assert_eq!(text(&in_home), None);
    assert!(!inside.join(".gobby").exists());

    // The project file alone does not make a source tree.
    fs::remove_dir(source.join("src/gobby/install/shared")).expect("drop the marker");
    fs::write(source.join("pyproject.toml"), "name = \"gobby\"\n").expect("the project file");
    tools.call(
        "update_agent_rules",
        json!({"name": name, "project_path": inside}),
    );
    assert!(project_file(&inside, name).exists());
}

/// `_agents.py:46-64`: a failed export never fails the write. Python creates a missing project
/// and follows a symlink; native exports nothing there, as the port record states.
#[test]
fn a_failed_export_leaves_the_row_and_the_answer_alone() {
    let Some(mut tools) = Tools::open() else {
        return;
    };
    let name = "synthetic-agent";
    let project = tools.project("project");
    tools.call(
        "create_agent_definition",
        json!({"name": name, "definition": definition(json!({})), "project_path": project}),
    );
    assert!(project_file(&project, name).exists());

    let missing = tools.root.join("missing");
    let blocked = tools.project("blocked");
    fs::write(blocked.join(".gobby"), "").expect("a file where the folder belongs");
    let (linked, outside) = (tools.project("linked"), tools.project("outside"));
    symlink(&outside, linked.join(".gobby")).expect("a linked folder");
    let mut rules = Vec::new();
    for (index, destination) in [&missing, &blocked, &linked].into_iter().enumerate() {
        let rule = format!("synthetic-rule-{index}");
        let answer = tools.call(
            "update_agent_rules",
            json!({"name": name, "add": [rule], "project_path": destination}),
        );
        rules.push(rule);
        assert_eq!(answer, json!({"rules": rules}));
        assert_eq!(tools.stored(name, &["workflows", "rules"]), json!(rules));
    }
    assert!(!missing.exists());
    assert_eq!(text(&blocked.join(".gobby")).as_deref(), Some(""));
    assert_eq!(fs::read_dir(&outside).expect("the target").count(), 0);

    // A name that is not one file name stores its row and writes nowhere.
    let escaping = "../synthetic-agent";
    let answer = tools.call(
        "create_agent_definition",
        json!({"name": escaping, "definition": definition(json!({})), "project_path": project}),
    );
    assert_eq!(answer["agent"]["name"], escaping);
    assert_eq!(tools.stored(escaping, &["name"]), escaping);
    assert!(!project_file(&project, escaping).exists());
}

/// `_agents.py:268-279`: a delete removes the home's file of a row tagged `user`. The tool
/// passes no project, so a project's file stays.
#[test]
fn a_delete_removes_only_the_home_file_of_a_user_row() {
    let Some(mut tools) = Tools::open() else {
        return;
    };
    for (name, tag) in [
        ("unexported", "user"),
        ("exported", "user"),
        ("bundled", "gobby"),
        ("linked", "user"),
    ] {
        tools.seed(name, PROJECT, tag);
    }
    let delete = |name: &str| {
        let answer = tools.call(
            "delete_agent_definition",
            json!({"name": name, "force": true}),
        );
        assert_eq!(answer["deleted"]["name"], name);
    };
    // A delete with nothing to remove creates no folder.
    delete("unexported");
    assert!(!tools.root.join("home/workflows").exists());

    let project = tools.project("project");
    let in_project = project_file(&project, "exported");
    place(&in_project);
    for name in ["exported", "bundled"] {
        place(&tools.home_file(name));
        delete(name);
    }
    assert!(!tools.home_file("exported").exists());
    assert!(in_project.exists());
    assert!(tools.home_file("bundled").exists());

    // Python unlinks the link itself; native leaves it, as the port record states.
    let link = tools.home_file("linked");
    symlink(&in_project, &link).expect("a linked export");
    delete("linked");
    assert!(link.is_symlink());
    assert!(in_project.exists());
}

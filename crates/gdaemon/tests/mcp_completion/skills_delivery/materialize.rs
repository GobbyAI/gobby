//! `materialize_skill_scripts` over the dormant Skills family, against Python's recordings.
//! The child runner is synthetic: no network, no npm, no browser download.

use super::{
    Backend, BackendTable, Hub, Json, PROJECT, SERVER, SESSION, ToolContext, ToolKey, ToolRegistry,
    connect_readwrite_without_grant, descriptor_fixture, json, selected_registered_tool,
};
use gobby_core::mcp::ToolCaller;
use gobby_skills::mcp::{DeliveryFamily, ScriptMaterializer};
use gobby_skills::runtime::{ChildCommand, ChildEnd, ChildRun, ChildRunner, StderrHead};
use sha2::{Digest, Sha256};
use std::future::Future;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const TOOL: &str = "materialize_skill_scripts";

macro_rules! recording {
    ($case:literal) => {
        include_str!(concat!(
            "../../../../../tests/contracts/v3/catalog_skills_mcp_",
            $case,
            ".json"
        ))
    };
}

macro_rules! seed {
    ($case:literal) => {
        include_str!(concat!(
            "../../../../../tests/contracts/v3/seeds/catalog_skills_mcp_",
            $case,
            ".sql"
        ))
    };
}

/// A child owner that answers Node `v22.0.0` and ends each install with `install_code`,
/// having written `install_stderr`.
#[derive(Clone)]
struct FakeRunner {
    probes: Arc<AtomicUsize>,
    installs: Arc<AtomicUsize>,
    install_code: i32,
    install_stderr: &'static [u8],
    probe_delay: Duration,
}

impl FakeRunner {
    fn new(install_code: i32, probe_delay: Duration) -> Self {
        Self {
            probes: Arc::new(AtomicUsize::new(0)),
            installs: Arc::new(AtomicUsize::new(0)),
            install_code,
            install_stderr: b"",
            probe_delay,
        }
    }

    fn probes(&self) -> usize {
        self.probes.load(Ordering::SeqCst)
    }

    fn installs(&self) -> usize {
        self.installs.load(Ordering::SeqCst)
    }
}

impl ChildRunner for FakeRunner {
    fn which(&self, program: &str) -> Option<PathBuf> {
        Some(PathBuf::from("/synthetic/bin").join(program))
    }

    fn probe(
        &self,
        _command: ChildCommand<'_>,
        _limit: Duration,
    ) -> impl Future<Output = Option<(i32, String)>> + Send {
        self.probes.fetch_add(1, Ordering::SeqCst);
        let delay = self.probe_delay;
        async move {
            tokio::time::sleep(delay).await;
            Some((0, "v22.0.0\n".to_owned()))
        }
    }

    fn run_owned(
        &self,
        _command: ChildCommand<'_>,
        spawned: &(dyn Fn(u32) + Sync),
    ) -> impl Future<Output = ChildRun> + Send {
        spawned(std::process::id());
        self.installs.fetch_add(1, Ordering::SeqCst);
        let code = self.install_code;
        let stderr = StderrHead {
            kept: self.install_stderr.to_vec(),
            total: u64::try_from(self.install_stderr.len()).unwrap_or(u64::MAX),
        };
        async move {
            ChildRun {
                end: ChildEnd::Exited { code },
                teardown_confirmed: true,
                stderr,
            }
        }
    }
}

/// The family with a materializer bound to `home` and `runner`.
fn bound(url: &str, home: &Path, runner: &FakeRunner) -> ToolRegistry {
    let skills = descriptor_fixture(url);
    let materializer =
        ScriptMaterializer::new(Arc::clone(&skills), home.to_path_buf(), runner.clone());
    let tools = ToolRegistry::new(vec![Box::new(
        DeliveryFamily::new(skills).with_script_materializer(Arc::new(materializer)),
    )])
    .expect("the bound family composes");
    assert!(
        tools.tool(SERVER, TOOL).is_some(),
        "materialize_skill_scripts is registered once a materializer is bound"
    );
    tools
}

struct Seeded {
    hub: Hub,
    home: tempfile::TempDir,
}

fn seeded(sql: &str) -> Seeded {
    let hub = Hub::start();
    let mut db = connect_readwrite_without_grant(hub.run.url()).expect("connect the run database");
    db.batch_execute(sql).expect("seed the recorded skills");
    let home = tempfile::tempdir().expect("a private Gobby home");
    Seeded { hub, home }
}

fn canonical_home(home: &Path) -> PathBuf {
    std::fs::canonicalize(home).expect("the private home resolves")
}

/// The gateway reply, and Python's answer for the same call with the host paths unmasked.
fn replay(fixture: &str, sql: &str, runner: &FakeRunner) -> (Json, Json, Seeded) {
    let seeded = seeded(sql);
    let recording: Json = serde_json::from_str(fixture).expect("the Python recording");
    let arguments = recording["invocation"]["arguments"]
        .as_object()
        .expect("recorded call arguments")
        .clone();
    let tools = bound(seeded.hub.run.url(), seeded.home.path(), runner);
    let (reply, phases) = seeded
        .hub
        .runtime
        .block_on(selected_registered_tool(tools, TOOL, arguments));
    assert_eq!(phases, ["before"]);
    let response = &recording["response"];
    let mut expected = if response["success"] == true {
        response["result"].clone()
    } else {
        response.clone()
    };
    if expected.get("environment").is_some() {
        let cache = canonical_home(seeded.home.path()).join("cache/puppeteer");
        expected["environment"] = json!({"PUPPETEER_CACHE_DIR": cache.to_string_lossy()});
        expected["scripts_dir"] = reply["scripts_dir"].clone();
    }
    (reply, expected, seeded)
}

/// The published scripts directory a reply names, checked to sit under the skill's root.
fn scripts_dir(reply: &Json, home: &Path, skill_id: &str) -> PathBuf {
    let dir = PathBuf::from(reply["scripts_dir"].as_str().expect("a scripts directory"));
    let root = canonical_home(home)
        .join("cache/skill-scripts")
        .join(skill_id);
    assert_eq!(dir.parent().and_then(Path::parent), Some(root.as_path()));
    assert_eq!(
        dir.file_name().and_then(|name| name.to_str()),
        Some("scripts")
    );
    assert!(dir.is_dir());
    dir
}

fn sha256(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn skill_row(id: &str, name: &str, project: Option<&str>) -> String {
    let (project, source) = match project {
        Some(project) => (format!("'{project}'"), "project"),
        None => ("NULL".to_owned(), "installed"),
    };
    format!(
        "INSERT INTO skills (id, name, description, content, version, source_type, enabled, \
         always_apply, injection_format, project_id, source, created_at, updated_at) VALUES \
         ('{id}', '{name}', 'Synthetic skill.', '# Synthetic\n', '1.0.0', 'local', true, false, \
         'summary', {project}, '{source}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');"
    )
}

fn script_row(id: &str, skill: &str, path: &str, content: &str) -> String {
    format!(
        "INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, \
         size_bytes, created_at, updated_at) VALUES ('{id}', '{skill}', '{path}', 'script', \
         '{content}', '{}', {}, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
        sha256(content),
        content.len()
    )
}

fn session_context() -> ToolContext {
    ToolContext {
        session_id: Some(SESSION.into()),
        project_id: Some(PROJECT.into()),
        caller_machine: None,
        principal: None,
        caller: Some(ToolCaller::Session {
            session_id: SESSION.into(),
            user_id: None,
            project_id: PROJECT.into(),
        }),
        agent_run_id: None,
        machine_id: None,
        intent: None,
        origin: None,
        dispatch_authority: None,
    }
}

#[test]
fn materialize_descriptor_matches_python_and_stays_proxied() {
    let home = tempfile::tempdir().expect("a private Gobby home");
    let runner = FakeRunner::new(0, Duration::ZERO);
    let tools = bound(
        "postgresql://fixture@127.0.0.1:1/fixture",
        home.path(),
        &runner,
    );
    let recording: Json = serde_json::from_str(recording!("schema_materialize_skill_scripts"))
        .expect("the recorded descriptor");
    let expected = &recording["response"]["result"]["structuredContent"]["tool"];
    let actual = tools.tool(SERVER, TOOL).map_or(Json::Null, |tool| {
        json!({"name": tool.name(), "description": tool.description(), "inputSchema": tool.input_schema()})
    });
    assert_eq!(&actual, expected);
    let defaults = BackendTable::compiled_default(&tools);
    assert!(
        defaults.entries().any(|(key, backend)| {
            key == &ToolKey::new(SERVER, TOOL) && backend == Backend::Proxy
        })
    );
}

#[test]
fn materialize_unknown_matches_python_without_effects() {
    let runner = FakeRunner::new(0, Duration::ZERO);
    let (reply, expected, seeded) =
        replay(recording!("materialize_skill_scripts_unknown"), "", &runner);
    assert_eq!(reply, expected);
    assert!(!seeded.home.path().join("cache").exists());
    assert_eq!(runner.probes(), 0);
}

#[test]
fn materialize_no_scripts_matches_python() {
    let runner = FakeRunner::new(0, Duration::ZERO);
    let (reply, expected, seeded) = replay(
        recording!("materialize_skill_scripts_no_scripts"),
        seed!("materialize_skill_scripts_no_scripts"),
        &runner,
    );
    assert_eq!(reply, expected);
    let dir = scripts_dir(
        &reply,
        seeded.home.path(),
        "db887723-2918-5b2a-bb61-48e8a559d374",
    );
    assert_eq!(std::fs::read_dir(dir).map(Iterator::count).ok(), Some(0));
    assert_eq!(runner.installs(), 0);
}

#[test]
fn materialize_generated_matches_python_and_reuses_the_generation() {
    let runner = FakeRunner::new(0, Duration::ZERO);
    let (reply, expected, seeded) = replay(
        recording!("materialize_skill_scripts_generated"),
        seed!("materialize_skill_scripts_generated"),
        &runner,
    );
    assert_eq!(reply, expected);
    let skill = "96a29db7-4b0a-5379-9e81-8b4e8e465996";
    let dir = scripts_dir(&reply, seeded.home.path(), skill);
    let script = dir.join("run.js");
    assert_eq!(
        std::fs::read_to_string(&script).ok().as_deref(),
        Some("console.log('ok');\n")
    );
    #[cfg(unix)]
    let inode = std::fs::metadata(&script).map(|meta| meta.ino()).ok();
    let tools = bound(seeded.hub.run.url(), seeded.home.path(), &runner);
    let again = seeded
        .hub
        .runtime
        .block_on(tools.call(
            SERVER,
            TOOL,
            session_context(),
            json!({"name": "syn-a-273aebfe7c"}),
        ))
        .expect("the second call answers");
    assert_eq!(again, reply);
    #[cfg(unix)]
    assert_eq!(
        std::fs::metadata(&script).map(|meta| meta.ino()).ok(),
        inode
    );
}

#[test]
fn materialize_node_floor_not_met_matches_python() {
    let runner = FakeRunner::new(0, Duration::ZERO);
    let (reply, expected, _seeded) = replay(
        recording!("materialize_skill_scripts_node_floor_not_met"),
        seed!("materialize_skill_scripts_node_floor_not_met"),
        &runner,
    );
    assert_eq!(reply, expected);
    assert_eq!(runner.installs(), 0);
}

/// The install warning carries npm's trimmed stderr, so the reply replays Python's recording
/// exactly.
#[test]
fn materialize_install_failure_carries_npm_stderr() {
    let runner = FakeRunner {
        install_stderr: b"npm ERR! synthetic install failure\n",
        ..FakeRunner::new(1, Duration::ZERO)
    };
    let (reply, expected, seeded) = replay(
        recording!("materialize_skill_scripts_subprocess_failure"),
        seed!("materialize_skill_scripts_subprocess_failure"),
        &runner,
    );
    assert_eq!(reply, expected);
    assert_eq!(runner.installs(), 1);
    let dir = scripts_dir(
        &reply,
        seeded.home.path(),
        "44053f56-6d2e-5f7a-9712-9efca97308dd",
    );
    assert!(!dir.join("node_modules").exists());
}

#[test]
fn materialize_refuses_an_escaping_script_path_without_effects() {
    let skill = "7a000000-0000-4000-8000-000000000001";
    let sql = [
        skill_row(skill, "fixture-escaping-script", None),
        script_row(
            "7a000000-0000-4000-8000-000000000002",
            skill,
            "scripts/../escape.js",
            "",
        ),
    ]
    .concat();
    let seeded = seeded(&sql);
    let runner = FakeRunner::new(0, Duration::ZERO);
    let tools = bound(seeded.hub.run.url(), seeded.home.path(), &runner);
    let reply = seeded
        .hub
        .runtime
        .block_on(tools.call(
            SERVER,
            TOOL,
            session_context(),
            json!({"name": "fixture-escaping-script"}),
        ))
        .expect("the refusal answers");
    assert_eq!(
        reply,
        json!({"success": false, "error": "Unsafe skill script path: scripts/../escape.js"})
    );
    assert!(!seeded.home.path().join("cache").exists());
    assert_eq!(runner.probes(), 0);
}

/// Python `_parse_payloads` refuses a script whose stored hash disagrees with its content.
#[test]
fn materialize_refuses_a_stored_hash_mismatch_without_effects() {
    let skill = "7a000000-0000-4000-8000-000000000031";
    let sql = [
        skill_row(skill, "fixture-hash-mismatch", None),
        script_row(
            "7a000000-0000-4000-8000-000000000032",
            skill,
            "scripts/run.js",
            "run",
        )
        .replace(&sha256("run"), &sha256("other")),
    ]
    .concat();
    let seeded = seeded(&sql);
    let runner = FakeRunner::new(0, Duration::ZERO);
    let tools = bound(seeded.hub.run.url(), seeded.home.path(), &runner);
    let reply = seeded
        .hub
        .runtime
        .block_on(tools.call(
            SERVER,
            TOOL,
            session_context(),
            json!({"name": "fixture-hash-mismatch"}),
        ))
        .expect("the refusal answers");
    assert_eq!(
        reply,
        json!({"success": false, "error": "Stored content hash mismatch for scripts/run.js"})
    );
    assert!(!seeded.home.path().join("cache").exists());
    assert_eq!(runner.probes(), 0);
}

#[test]
fn materialize_prefers_the_caller_project_skill() {
    let global = "7a000000-0000-4000-8000-000000000011";
    let scoped = "7a000000-0000-4000-8000-000000000012";
    let sql = [
        skill_row(global, "fixture-scoped-scripts", None),
        script_row(
            "7a000000-0000-4000-8000-000000000013",
            global,
            "scripts/one.js",
            "1",
        ),
        skill_row(scoped, "fixture-scoped-scripts", Some(PROJECT)),
        script_row(
            "7a000000-0000-4000-8000-000000000014",
            scoped,
            "scripts/one.js",
            "1",
        ),
        script_row(
            "7a000000-0000-4000-8000-000000000015",
            scoped,
            "scripts/two.js",
            "2",
        ),
    ]
    .concat();
    let seeded = seeded(&sql);
    let runner = FakeRunner::new(0, Duration::ZERO);
    let tools = bound(seeded.hub.run.url(), seeded.home.path(), &runner);
    let reply = seeded
        .hub
        .runtime
        .block_on(tools.call(
            SERVER,
            TOOL,
            session_context(),
            json!({"name": "fixture-scoped-scripts"}),
        ))
        .expect("the scoped call answers");
    assert_eq!(reply["files_written"], 2);
    scripts_dir(&reply, seeded.home.path(), scoped);
}

#[test]
fn materialize_shares_one_run_between_concurrent_calls() {
    let skill = "7a000000-0000-4000-8000-000000000021";
    let sql = [
        skill_row(skill, "fixture-shared-run", None),
        script_row(
            "7a000000-0000-4000-8000-000000000022",
            skill,
            "scripts/run.js",
            "run",
        ),
    ]
    .concat();
    let seeded = seeded(&sql);
    let runner = FakeRunner::new(0, Duration::from_millis(300));
    let tools = bound(seeded.hub.run.url(), seeded.home.path(), &runner);
    let arguments = json!({"name": "fixture-shared-run"});
    let (first, second) = seeded.hub.runtime.block_on(async {
        tokio::join!(
            tools.call(SERVER, TOOL, session_context(), arguments.clone()),
            tools.call(SERVER, TOOL, session_context(), arguments.clone()),
        )
    });
    let first = first.expect("the first call answers");
    assert_eq!(second.expect("the second call answers"), first);
    assert_eq!(runner.probes(), 1);
}

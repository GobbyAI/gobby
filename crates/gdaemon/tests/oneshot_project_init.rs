//! `gdaemon project-init`, which `gobby init` runs.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Output;

use gobby_core::hub_identity::{require_sole_user, upsert_machine_seen};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::database::RunDatabase;
use postgres::Client;
use serde_json::{Value, json};
use uuid::Uuid;

use super::fixture_database::ready_database;
use super::oneshot_content_sync::{assert_succeeded, one_shot, stderr, stdout, write_bootstrap};

const MACHINE: &str = "21000000-0000-4000-8000-0000000276a1";
const USER: &str = "31000000-0000-4000-8000-0000000276a1";
const NO_GCODE: &str = "gcode not installed — skipping initial index. Run `gobby install`.\n";
const CLAWHUB_HINT: &str = "  Warning: clawhub CLI not found. Install: npm i -g clawhub\n";

/// A hub that knows this machine, and an empty directory on the search path, so that neither
/// `git` nor any other installed program takes part.
struct Fixture {
    database: RunDatabase,
    client: Client,
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> anyhow::Result<Self> {
        let database = ready_database().expect("test hub");
        let root = tempfile::tempdir()?;
        for directory in ["home/bin", "path"] {
            std::fs::create_dir_all(root.path().join(directory))?;
        }
        let home = root.path().join("home");
        write_bootstrap(&home, database.url())?;
        std::fs::write(home.join("machine_id"), MACHINE)?;

        let mut client = connect_readwrite_without_grant(database.url())?;
        client.execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'init@example.test', 'Fixture', 'fixture')",
            &[&Uuid::parse_str(USER)?],
        )?;
        let owner = require_sole_user(&mut client)?;
        upsert_machine_seen(&mut client, Uuid::parse_str(MACHINE)?, owner)?;
        Ok(Self {
            database,
            client,
            root,
        })
    }

    /// A new directory, by its resolved path.
    fn directory(&self, name: &str) -> anyhow::Result<PathBuf> {
        let directory = self.root.path().join(name);
        std::fs::create_dir_all(&directory)?;
        Ok(directory.canonicalize()?)
    }

    fn init(&self, directory: &Path, options: &[&str]) -> anyhow::Result<Output> {
        let home = self.root.path().join("home");
        Ok(one_shot("project-init", &home, self.database.url())?
            .args(options)
            .current_dir(directory)
            .env("HOME", &home)
            .env("GOBBY_NATIVE_BIN_DIR", home.join("bin"))
            .env("PATH", self.root.path().join("path"))
            .output()?)
    }

    fn install(&self, program: &str, body: &str) -> anyhow::Result<()> {
        let program = self.root.path().join(program);
        std::fs::write(&program, format!("#!/bin/sh\n{body}\n"))?;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    /// The registered checkouts as (project ID, project name, root), by root.
    fn checkouts(&mut self) -> anyhow::Result<Vec<(String, String, String)>> {
        Ok(self
            .client
            .query(
                "SELECT p.id::text, p.name, c.root_path
                 FROM project_checkouts c JOIN projects p ON p.id = c.project_id
                 WHERE c.machine_id = $1 AND p.deleted_at IS NULL ORDER BY c.root_path",
                &[&Uuid::parse_str(MACHINE)?],
            )?
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect())
    }
}

fn marker_path(directory: &Path) -> PathBuf {
    directory.join(".gobby/project.json")
}

fn marker(directory: &Path) -> anyhow::Result<Value> {
    Ok(serde_json::from_slice(&std::fs::read(marker_path(
        directory,
    ))?)?)
}

fn project_id(directory: &Path) -> anyhow::Result<String> {
    Ok(marker(directory)?["id"]
        .as_str()
        .expect("project ID in the marker")
        .to_owned())
}

fn initialized(name: &str, directory: &Path) -> anyhow::Result<String> {
    let root = directory.display();
    let id = project_id(directory)?;
    Ok(format!(
        "Initialized project '{name}' in {root}\n  Project ID: {id}\n  \
         Config: {root}/.gobby/project.json\n"
    ))
}

fn already_initialized(name: &str, id: &str) -> String {
    format!("Project already initialized: {name}\n  Project ID: {id}\n")
}

/// The directory is no Git repository, so the recorded Git hook line does not apply.
#[test]
fn init_registers_a_named_project_and_prints_the_recorded_text() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let directory = fixture.directory("project")?;
    let golden: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/cli_v1b_init_git_repo.json"
    ))?;
    let recorded: String = golden["response"]["stdout"]
        .as_str()
        .expect("recorded output")
        .split_inclusive('\n')
        .filter(|line| !line.starts_with("Git hooks"))
        .collect();
    let name = "cli-v1b-init-fixture";

    let output = fixture.init(&directory, &["--name", name])?;

    assert_succeeded(&output);
    let id = project_id(&directory)?;
    let root = directory.to_str().expect("UTF-8 path");
    assert_eq!(
        stdout(&output),
        recorded
            .replace("@root:cwd@", root)
            .replace("@uuid:1@", &id)
    );
    assert_eq!(
        stderr(&output),
        golden["response"]["stderr"].as_str().expect("errors")
    );
    assert_eq!(marker(&directory)?["name"], json!(name));
    assert_eq!(fixture.checkouts()?, [(id, name.into(), root.into())]);
    Ok(())
}

#[test]
fn init_uses_the_given_directory_and_its_name() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let elsewhere = fixture.directory("elsewhere")?;
    let directory = fixture.directory("folder-name")?;
    let root = directory.to_str().expect("UTF-8 path");

    let output = fixture.init(&elsewhere, &["--path", root])?;

    assert_succeeded(&output);
    assert_eq!(
        stdout(&output),
        initialized("folder-name", &directory)? + CLAWHUB_HINT
    );
    assert!(!marker_path(&elsewhere).exists());
    assert_eq!(
        fixture.checkouts()?,
        [(project_id(&directory)?, "folder-name".into(), root.into())]
    );
    Ok(())
}

#[test]
fn a_second_init_keeps_the_project_from_any_directory_inside_it() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let directory = fixture.directory("project")?;
    let inside = fixture.directory("project/src/deep")?;
    assert_succeeded(&fixture.init(&directory, &["--name", "first"])?);
    let id = project_id(&directory)?;
    let checkouts = fixture.checkouts()?;

    for current in [&directory, &inside] {
        let output = fixture.init(current, &["--name", "second"])?;

        assert_succeeded(&output);
        assert_eq!(stdout(&output), already_initialized("first", &id));
        assert_eq!(stderr(&output), NO_GCODE);
    }

    assert_eq!(project_id(&directory)?, id);
    assert_eq!(marker(&directory)?["name"], json!("first"));
    assert!(!marker_path(&inside).exists());
    assert_eq!(fixture.checkouts()?, checkouts);
    Ok(())
}

#[test]
fn a_checked_in_marker_names_the_project() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let directory = fixture.directory("clone")?;
    let id = "7f3c0b6e-1d2a-4c55-9e10-0000000276b2";
    std::fs::create_dir(directory.join(".gobby"))?;
    std::fs::write(
        marker_path(&directory),
        json!({"id": id, "name": "from-marker"}).to_string(),
    )?;

    let output = fixture.init(&directory, &["--name", "ignored"])?;

    assert_succeeded(&output);
    assert_eq!(stdout(&output), already_initialized("from-marker", id));
    let root = directory.to_str().expect("UTF-8 path");
    assert_eq!(
        fixture.checkouts()?,
        [(id.into(), "from-marker".into(), root.into())]
    );
    Ok(())
}

#[test]
fn a_taken_name_is_refused_and_leaves_no_marker() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let owner = fixture.directory("owner")?;
    let other = fixture.directory("other")?;
    assert_succeeded(&fixture.init(&owner, &["--name", "taken"])?);
    let id = Uuid::parse_str(&project_id(&owner)?)?;

    for archived in [false, true] {
        if archived {
            fixture.client.execute(
                "UPDATE projects SET deleted_at = now(), updated_at = now() WHERE id = $1",
                &[&id],
            )?;
        }
        let output = fixture.init(&other, &["--name", "taken"])?;

        assert_eq!(output.status.code(), Some(1), "archived: {archived}");
        assert_eq!(stdout(&output), "", "archived: {archived}");
        assert_eq!(
            stderr(&output),
            "Failed to initialize project: project name 'taken' already exists; \
             init is marker-authoritative\n",
            "archived: {archived}"
        );
        assert!(!marker_path(&other).exists(), "archived: {archived}");
    }
    Ok(())
}

#[test]
fn init_indexes_the_project_and_reports_a_failed_index() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let directory = fixture.directory("project")?;
    let root = directory.display();
    fixture.install("home/bin/gcode", "echo \"ran $*\"")?;

    let output = fixture.init(&directory, &[])?;

    assert_succeeded(&output);
    assert_eq!(
        stdout(&output),
        initialized("project", &directory)?
            + &format!("Indexing codebase...\nran index --project {root}\n")
            + CLAWHUB_HINT
    );
    assert_eq!(stderr(&output), "");

    fixture.install("home/bin/gcode", "echo \"no index\" >&2\nexit 4")?;
    let output = fixture.init(&directory, &[])?;

    assert_succeeded(&output);
    assert_eq!(
        stdout(&output),
        already_initialized("project", &project_id(&directory)?) + "Indexing codebase...\n"
    );
    assert_eq!(stderr(&output), "Code indexing failed: no index\n");
    Ok(())
}

#[test]
fn a_new_project_lists_its_detected_commands() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let directory = fixture.directory("project")?;
    fixture.install("path/clawhub", "exit 0")?;
    std::fs::write(
        directory.join("pyproject.toml"),
        "[project]\nname = \"init-fixture\"\nversion = \"0.1.0\"\n",
    )?;

    let output = fixture.init(&directory, &[])?;

    assert_succeeded(&output);
    assert_eq!(
        stdout(&output),
        initialized("project", &directory)?
            + "  Detected verification commands:\n    type_check: mypy .\n    \
               lint: ruff check .\n    format: ruff format --check .\n"
    );
    assert_eq!(
        marker(&directory)?["verification"],
        json!({
            "type_check": "mypy .",
            "lint": "ruff check .",
            "format": "ruff format --check .",
        })
    );
    Ok(())
}

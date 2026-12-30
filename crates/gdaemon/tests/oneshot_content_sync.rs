//! `gdaemon content-sync`, which `gobby sync` runs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Output;
use std::time::Duration;

use assert_cmd::Command;
use gobby_core::pid_file::{Role, claim_pid_file};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::database::RunDatabase;
use postgres::Client;
use serde_json::{Value, json};

use super::fixture_database::{empty_database, ready_database};

/// Each kind `--reinstall` knows and the table that holds it.
const KINDS: [(&str, &str); 4] = [
    ("agents", "agent_definitions"),
    ("pipelines", "pipeline_definitions"),
    ("rules", "rule_definitions"),
    ("variables", "session_variable_defaults"),
];
const NOT_CHECKED: &str = "No integrity check performed (dev mode or --force)\n";
const PROJECT_ID: &str = "7f3c0b6e-1d2a-4c55-9e10-0000000276a1";

struct Hub {
    database: RunDatabase,
    home: tempfile::TempDir,
    client: Client,
}

impl Hub {
    fn new(database: RunDatabase) -> anyhow::Result<Self> {
        let home = tempfile::tempdir()?;
        write_bootstrap(home.path(), database.url())?;
        let client = connect_readwrite_without_grant(database.url())?;
        Ok(Self {
            database,
            home,
            client,
        })
    }

    /// A migrated hub that one sync has already filled.
    fn synced() -> anyhow::Result<Self> {
        let mut hub = Self::new(ready_database().expect("test hub"))?;
        let output = hub.sync(&[])?;
        assert_succeeded(&output);
        for (kind, _) in KINDS {
            assert!(!hub.owned(kind)?.is_empty(), "no bundled {kind} published");
        }
        Ok(hub)
    }

    fn sync(&self, options: &[&str]) -> anyhow::Result<Output> {
        Ok(command(self.home.path(), self.database.url(), options)?.output()?)
    }

    /// Every row of `kind`, whole, by ID.
    fn rows(&mut self, kind: &str) -> anyhow::Result<BTreeMap<String, Value>> {
        let table = table(kind);
        Ok(self
            .client
            .query(
                &format!("SELECT id::text, to_jsonb(d)::text FROM {table} d"),
                &[],
            )?
            .iter()
            .map(|row| {
                let body = serde_json::from_str(row.get(1)).expect("row as JSON");
                (row.get(0), body)
            })
            .collect())
    }

    /// The rows of `kind` that the bundled sync manages.
    fn owned(&mut self, kind: &str) -> anyhow::Result<BTreeMap<String, Value>> {
        let mut rows = self.rows(kind)?;
        rows.retain(|_, row| {
            row["project_id"].is_null()
                && row["tags"]
                    .as_array()
                    .is_some_and(|tags| tags.contains(&json!("gobby")))
        });
        Ok(rows)
    }

    /// Copies one published row of every kind, whole, under each owner that a sync must respect.
    fn add_foreign_definitions(&mut self) -> anyhow::Result<()> {
        self.client.execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'content-sync-fixture')",
            &[&PROJECT_ID],
        )?;
        for (_, table) in KINDS {
            for owner in [
                json!({"name": "fixture-custom", "source": "custom", "tags": []}),
                json!({"name": "fixture-user-template", "tags": ["user"]}),
                json!({
                    "name": "fixture-import",
                    "source": "project",
                    "tags": ["project-workflow-import"],
                    "project_id": PROJECT_ID,
                }),
            ] {
                let inserted = self.client.execute(
                    &format!(
                        "INSERT INTO {table}
                         SELECT (jsonb_populate_record(
                             d, $1::text::jsonb || jsonb_build_object('id', gen_random_uuid())
                         )).*
                         FROM {table} d WHERE project_id IS NULL ORDER BY name LIMIT 1"
                    ),
                    &[&owner.to_string()],
                )?;
                assert_eq!(inserted, 1, "{table}: {owner}");
            }
        }
        // The product's own readers accept the copies: a plain sync leaves everything alone.
        let output = self.sync(&[])?;
        assert_succeeded(&output);
        assert!(
            stdout(&output).ends_with("No changes to sync\n"),
            "{}",
            stdout(&output)
        );
        Ok(())
    }

    /// Rows of `kind` that the bundled sync does not manage.
    fn foreign(&mut self, kind: &str) -> anyhow::Result<BTreeMap<String, Value>> {
        let owned = self.owned(kind)?;
        let mut rows = self.rows(kind)?;
        rows.retain(|id, _| !owned.contains_key(id));
        Ok(rows)
    }
}

fn table(kind: &str) -> &'static str {
    KINDS
        .iter()
        .find(|(name, _)| *name == kind)
        .map(|(_, table)| *table)
        .expect("known kind")
}

pub(super) fn write_bootstrap(home: &Path, url: &str) -> anyhow::Result<()> {
    let bootstrap = home.join("bootstrap.yaml");
    std::fs::write(
        &bootstrap,
        format!("mode: standalone\ndatabase_url: {url}\n"),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        std::fs::set_permissions(&bootstrap, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn command(home: &Path, url: &str, options: &[&str]) -> anyhow::Result<Command> {
    let mut command = one_shot("content-sync", home, url)?;
    command.args(options).current_dir(home);
    Ok(command)
}

/// `gdaemon <subcommand>` on the test's own home and hub, outside any agent run.
pub(super) fn one_shot(subcommand: &str, home: &Path, url: &str) -> anyhow::Result<Command> {
    let mut command = Command::cargo_bin("gdaemon")?;
    command
        .arg(subcommand)
        .env("GOBBY_HOME", home)
        .env("GOBBY_DATABASE_URL", url)
        .env("DATABASE_URL", url)
        .env("GOBBY_TEST_PROTECT", "1")
        .env_remove("GOBBY_SCHEMA_TEST_DATABASE_URL")
        .env_remove("GOBBY_AGENT_RUN_ID")
        .env_remove("GOBBY_MANAGED_EXECUTION_ID")
        .env_remove("GOBBY_MANAGED_EXECUTION_BOOTSTRAP")
        .env_remove("GOBBY_AGENT_API_TOKEN")
        .timeout(Duration::from_secs(60));
    Ok(command)
}

pub(super) fn stdout(output: &Output) -> &str {
    std::str::from_utf8(&output.stdout).expect("UTF-8 output")
}

pub(super) fn stderr(output: &Output) -> &str {
    std::str::from_utf8(&output.stderr).expect("UTF-8 errors")
}

pub(super) fn assert_succeeded(output: &Output) {
    assert_eq!(output.status.code(), Some(0), "{}", stderr(output));
}

fn names(rows: &BTreeMap<String, Value>) -> BTreeSet<&str> {
    rows.values()
        .map(|row| row["name"].as_str().expect("definition name"))
        .collect()
}

/// Every row of `after` replaced one of `before` under the same name.
fn assert_replaced(kind: &str, before: &BTreeMap<String, Value>, after: &BTreeMap<String, Value>) {
    assert_eq!(names(before), names(after), "{kind}");
    assert!(
        before.keys().all(|id| !after.contains_key(id)),
        "{kind}: a bundled row was kept"
    );
}

/// The content is compiled in, so there is nothing to compare and no hub to open.
#[test]
fn verify_only_reports_that_nothing_was_checked() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let url = "postgresql://fixture@127.0.0.1:1/absent";
    write_bootstrap(home.path(), url)?;
    for options in [
        &["--verify-only"][..],
        &["--verify-only", "--force"],
        &["--verify-only", "--fail-on-verify"],
    ] {
        let output = command(home.path(), url, options)?.output()?;
        assert_succeeded(&output);
        assert_eq!(stdout(&output), NOT_CHECKED, "{options:?}");
        assert_eq!(stderr(&output), "", "{options:?}");
    }
    Ok(())
}

#[test]
fn an_unreachable_hub_is_reported() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let url = "postgresql://fixture@127.0.0.1:1/absent";
    write_bootstrap(home.path(), url)?;

    let output = command(home.path(), url, &[])?.output()?;

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    assert!(
        stderr(&output).starts_with("Database unavailable: "),
        "{}",
        stderr(&output)
    );
    Ok(())
}

#[test]
fn a_sync_publishes_the_bundled_content_once() -> anyhow::Result<()> {
    let hub = Hub::new(ready_database().expect("test hub"))?;

    let first = hub.sync(&["--verbose"])?;
    assert_succeeded(&first);
    let mut lines = stdout(&first).lines();
    assert_eq!(lines.next(), Some("Syncing bundled content to database..."));
    let total: usize = lines
        .next()
        .and_then(|line| line.strip_prefix("Synced "))
        .and_then(|line| line.strip_suffix(" bundled items to database"))
        .expect("total line")
        .parse()?;
    let mut counted = BTreeMap::new();
    for line in lines {
        let (kind, count) = line
            .strip_prefix("  ")
            .and_then(|line| line.strip_suffix(" items"))
            .and_then(|line| line.split_once(": "))
            .unwrap_or_else(|| panic!("unexpected line {line:?}"));
        counted.insert(kind.to_owned(), count.parse::<usize>()?);
    }
    assert_eq!(counted.values().sum::<usize>(), total);
    for kind in [
        "agents",
        "pipelines",
        "prompts",
        "rules",
        "skills",
        "variables",
    ] {
        assert!(counted.contains_key(kind), "{kind} missing: {counted:?}");
    }

    let second = hub.sync(&["--verbose"])?;
    assert_succeeded(&second);
    assert_eq!(
        stdout(&second),
        "Syncing bundled content to database...\nNo changes to sync\n"
    );
    Ok(())
}

#[test]
fn a_type_option_limits_the_sync_to_its_kinds() -> anyhow::Result<()> {
    let mut hub = Hub::new(ready_database().expect("test hub"))?;

    let output = hub.sync(&["--type", "workflows"])?;

    assert_succeeded(&output);
    for (kind, published) in [
        ("agents", false),
        ("pipelines", true),
        ("rules", false),
        ("variables", true),
    ] {
        assert_eq!(!hub.owned(kind)?.is_empty(), published, "{kind}");
    }
    Ok(())
}

#[test]
fn reinstall_replaces_only_the_bundled_definitions() -> anyhow::Result<()> {
    let mut hub = Hub::synced()?;
    hub.add_foreign_definitions()?;
    let mut before = Vec::new();
    for (kind, _) in KINDS {
        before.push((kind, hub.owned(kind)?, hub.foreign(kind)?));
    }
    let deleted: usize = before.iter().map(|(_, owned, _)| owned.len()).sum();

    let output = hub.sync(&["--reinstall", "all", "--force"])?;

    assert_succeeded(&output);
    assert!(
        stdout(&output).starts_with(&format!(
            "Syncing bundled content to database...\nDeleted {deleted} existing definitions\n"
        )),
        "{}",
        stdout(&output)
    );
    for (kind, owned, foreign) in before {
        assert_eq!(foreign.len(), 3, "{kind}");
        assert_eq!(hub.foreign(kind)?, foreign, "{kind}");
        assert_replaced(kind, &owned, &hub.owned(kind)?);
    }
    Ok(())
}

#[test]
fn a_kind_that_cannot_be_reinstalled_keeps_its_rows() -> anyhow::Result<()> {
    let mut hub = Hub::synced()?;
    hub.client.batch_execute(
        "CREATE FUNCTION refuse_fixture_write() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'fixture refuses the new row'; END $$;
         CREATE TRIGGER refuse_fixture_write BEFORE INSERT ON pipeline_definitions
             FOR EACH ROW EXECUTE FUNCTION refuse_fixture_write();",
    )?;
    let pipelines = hub.rows("pipelines")?;
    let mut others = Vec::new();
    for kind in ["agents", "rules", "variables"] {
        others.push((kind, hub.owned(kind)?));
    }

    let output = hub.sync(&["--reinstall", "all", "--force"])?;

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("Failed to reinstall bundled pipelines: "),
        "{}",
        stderr(&output)
    );
    assert_eq!(hub.rows("pipelines")?, pipelines);
    for (kind, owned) in others {
        assert_replaced(kind, &owned, &hub.owned(kind)?);
    }
    Ok(())
}

/// The delivery migration runs on its own connection, so its error has to stop the kind before
/// anything is deleted.
#[test]
fn a_failed_delivery_migration_keeps_every_rule() -> anyhow::Result<()> {
    let mut hub = Hub::synced()?;
    let ambiguous = json!({
        "event": "before_agent",
        "when": "not variables.get('fixture_seen')",
        "effects": [
            {"type": "inject_context", "template": "synthetic"},
            {
                "type": "set_variable",
                "variable": "fixture_seen",
                "value": true,
                "when": "variables.get('fixture_ready')",
            },
        ],
    });
    hub.client.execute(
        "INSERT INTO rule_definitions
         SELECT (jsonb_populate_record(d, jsonb_build_object(
             'id', gen_random_uuid(), 'name', 'fixture-ambiguous', 'source', 'custom',
             'tags', '[]'::jsonb, 'definition_json', $1::text::jsonb
         ))).*
         FROM rule_definitions d WHERE project_id IS NULL ORDER BY name LIMIT 1",
        &[&ambiguous.to_string()],
    )?;
    let rules = hub.rows("rules")?;

    let output = hub.sync(&["--reinstall", "rules", "--force"])?;

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("delivery disposition: Rule 'fixture-ambiguous'"),
        "{}",
        stderr(&output)
    );
    assert_eq!(hub.rows("rules")?, rules);
    Ok(())
}

#[test]
fn reinstall_asks_before_it_deletes() -> anyhow::Result<()> {
    const QUESTION: &str = "This will delete and reinstall only bundled variables definitions. \
                            User and project definitions will be preserved. Continue? [y/N]: ";
    let mut hub = Hub::synced()?;
    let before = hub.rows("variables")?;
    let options = ["--reinstall", "variables"];

    for answer in ["n\n", "\n", ""] {
        let output = command(hub.home.path(), hub.database.url(), &options)?
            .write_stdin(answer)
            .output()?;
        assert_eq!(output.status.code(), Some(1), "{answer:?}");
        assert!(stdout(&output).starts_with(QUESTION), "{answer:?}");
        assert!(!stdout(&output).contains("Syncing"), "{answer:?}");
        assert!(stderr(&output).ends_with("Aborted!\n"), "{answer:?}");
        assert_eq!(hub.rows("variables")?, before, "{answer:?}");
    }

    let output = command(hub.home.path(), hub.database.url(), &options)?
        .write_stdin("y\n")
        .output()?;
    assert_succeeded(&output);
    assert_replaced("variables", &before, &hub.rows("variables")?);
    Ok(())
}

#[test]
fn templates_in_the_gobby_home_are_published_as_the_users_own() -> anyhow::Result<()> {
    let mut hub = Hub::synced()?;
    let directory = hub.home.path().join("workflows").join("variables");
    std::fs::create_dir_all(&directory)?;
    std::fs::write(
        directory.join("fixture.yaml"),
        "variables:\n  fixture_home_variable:\n    value: 3\n    description: Fixture\n",
    )?;
    let bundled = hub.owned("variables")?;

    let output = hub.sync(&[])?;

    assert_succeeded(&output);
    let foreign = hub.foreign("variables")?;
    let row = foreign.values().next().expect("the user's variable");
    assert_eq!(foreign.len(), 1);
    assert_eq!(row["name"], "fixture_home_variable");
    assert_eq!(row["default_value"], 3);
    assert!(row["project_id"].is_null());
    assert!(
        row["tags"]
            .as_array()
            .is_some_and(|tags| tags.contains(&json!("user")))
    );
    assert_eq!(hub.owned("variables")?, bundled);
    Ok(())
}

/// Only the holder of the home's daemon claim may change the schema.
#[test]
fn an_empty_hub_is_prepared_only_under_the_daemon_claim() -> anyhow::Result<()> {
    let mut hub = Hub::new(empty_database().expect("test hub"))?;
    let pid_file = hub.home.path().join("gobby.pid");
    let mut claim = claim_pid_file(&pid_file, Role::Daemon)?.expect("free claim");

    let refused = hub.sync(&[])?;

    assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
    let projects = "SELECT to_regclass('projects') IS NOT NULL";
    assert!(!hub.client.query_one(projects, &[])?.get::<_, bool>(0));

    claim.release();
    drop(claim);
    let output = hub.sync(&[])?;

    assert_succeeded(&output);
    let personal: i64 = hub
        .client
        .query_one(
            "SELECT count(*) FROM projects WHERE name = '_personal' AND deleted_at IS NULL",
            &[],
        )?
        .get(0);
    assert_eq!(personal, 1);
    assert!(!hub.owned("rules")?.is_empty());
    assert!(
        claim_pid_file(&pid_file, Role::Daemon)?.is_some(),
        "the sync kept its claim"
    );
    Ok(())
}

#[test]
fn a_running_daemon_does_not_stop_a_sync_of_a_current_hub() -> anyhow::Result<()> {
    let mut hub = Hub::new(ready_database().expect("test hub"))?;
    let _daemon =
        claim_pid_file(&hub.home.path().join("gobby.pid"), Role::Daemon)?.expect("free claim");

    let output = hub.sync(&[])?;

    assert_succeeded(&output);
    assert!(!hub.owned("rules")?.is_empty());
    Ok(())
}

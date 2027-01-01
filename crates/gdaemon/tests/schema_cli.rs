use std::collections::BTreeSet;
use std::env;
use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Output;

use anyhow::{Context, Result};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::project::find_project_root;
use gobby_core::schema::{SchemaIdentityContract, SchemaRunner};
use gobby_test_support::hub_guard::{DbUrlError, database_url_for_tests, database_url_with_env};
use tempfile::TempDir;

use super::common::fixture_isolation::{CHILD_PATH, isolated_command, outside_any_project};

const TEST_HUB: &str = "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test";
const LIVE_HUB: &str = "postgresql://gobby:gobby@localhost:60891/gobby";

/// Every environment entry a schema CLI child gets, and nothing else.
const SCHEMA_CHILD_ALLOWLIST: [&str; 6] = [
    "GOBBY_DATABASE_URL",
    "GOBBY_HOME",
    "GOBBY_TEST_PROTECT",
    "HOME",
    "PATH",
    "TMPDIR",
];

/// The fixed text the schema CLI prints for any failed connect, in place of its cause.
const SCHEMA_CONNECT_REFUSED: &str = "failed to connect to the Gobby PostgreSQL hub at";

/// A private directory, outside any Gobby project, that one schema CLI child runs in.
struct SchemaChildHome {
    _dir: TempDir,
    /// The directory's physical path, the one the child runs at.
    physical: PathBuf,
}

impl SchemaChildHome {
    fn new() -> Result<Self> {
        let dir = TempDir::new().context("a private directory for the schema CLI child")?;
        let physical = dir
            .path()
            .canonicalize()
            .context("the private directory's physical path")?;
        Ok(Self {
            _dir: dir,
            physical,
        })
    }

    fn path(&self) -> &Path {
        &self.physical
    }
}

/// The command every schema CLI child goes through: `program` with the environment cleared,
/// only the allowlist set inside `home`, `database_url` as its hub, and `home` as its working
/// directory.
fn schema_child_command(
    program: &Path,
    home: &SchemaChildHome,
    database_url: &str,
) -> std::process::Command {
    let mut command = isolated_command(program, home.path());
    command.env("GOBBY_DATABASE_URL", database_url);
    command
}

/// Runs `gdaemon <args>` against `database_url` through [`schema_child_command`], after the
/// static isolation check, in a private directory that lives until the child exits.
fn schema_cli_output(args: &[&str], database_url: &str) -> Result<Output> {
    let home = SchemaChildHome::new()?;
    let mut command = schema_child_command(gdaemon_program(), &home, database_url);
    command.args(args);
    assert_schema_child_isolation(&home, &command, database_url);
    command.output().context("run the schema CLI child")
}

fn gdaemon_program() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_gdaemon"))
}

fn explicit_env(command: &std::process::Command, key: &str) -> Option<PathBuf> {
    command
        .get_envs()
        .find(|(name, _)| *name == OsStr::new(key))
        .and_then(|(_, value)| value.map(PathBuf::from))
}

/// Panics unless `command` runs in `home`, with no Gobby project above it, and its explicit
/// environment is exactly [`SCHEMA_CHILD_ALLOWLIST`] with every path inside `home`.
fn assert_schema_child_isolation(
    home: &SchemaChildHome,
    command: &std::process::Command,
    database_url: &str,
) {
    let base = home.path();
    let keys: BTreeSet<String> = command
        .get_envs()
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .collect();
    let allowed: BTreeSet<String> = SCHEMA_CHILD_ALLOWLIST
        .iter()
        .map(|key| (*key).to_owned())
        .collect();
    assert_eq!(
        keys, allowed,
        "the schema child's explicit environment is the allowlist"
    );
    assert_eq!(
        command.get_current_dir(),
        Some(base),
        "the schema child runs in its private directory"
    );
    assert_eq!(
        outside_any_project(base),
        Ok(base.to_path_buf()),
        "the schema child's working directory is a physical path with no Gobby project above it"
    );
    for key in ["GOBBY_HOME", "HOME"] {
        assert_eq!(
            explicit_env(command, key).as_deref(),
            Some(base),
            "{key} is the private directory"
        );
    }
    let tmp = explicit_env(command, "TMPDIR").expect("TMPDIR is set");
    assert!(
        tmp.starts_with(base),
        "TMPDIR is inside the private directory"
    );
    assert_eq!(
        explicit_env(command, "PATH").as_deref(),
        Some(Path::new(CHILD_PATH))
    );
    assert_eq!(
        explicit_env(command, "GOBBY_TEST_PROTECT").as_deref(),
        Some(Path::new("1"))
    );
    assert_eq!(
        explicit_env(command, "GOBBY_DATABASE_URL").as_deref(),
        Some(Path::new(database_url)),
        "the schema child's hub is the given database URL"
    );
}

/// `database_url` with its password replaced, so the hub refuses it with SQLSTATE 28P01.
fn with_wrong_password(database_url: &str) -> String {
    let (scheme, rest) = database_url
        .split_once("://")
        .expect("the database URL has a scheme");
    let (userinfo, host) = rest.split_once('@').expect("the database URL names a user");
    let user = userinfo.split(':').next().unwrap_or(userinfo);
    format!("{scheme}://{user}:not-the-password-3c9e@{host}")
}

#[test]
fn schema_child_runs_in_a_private_directory_outside_any_project_with_only_the_allowlist()
-> Result<()> {
    let home = SchemaChildHome::new()?;
    let command = schema_child_command(gdaemon_program(), &home, TEST_HUB);
    assert_schema_child_isolation(&home, &command, TEST_HUB);
    Ok(())
}

/// A Gobby project, with its marker, and a directory inside it that a symlink in a second
/// directory names; no project lies on the symlink's lexical parents.
#[cfg(unix)]
struct AliasedProjectDir {
    project: TempDir,
    aliases: TempDir,
}

#[cfg(unix)]
impl AliasedProjectDir {
    fn new() -> Result<Self> {
        let project = TempDir::new().context("a temporary project")?;
        std::fs::create_dir(project.path().join(".gobby"))
            .context("create the project's .gobby")?;
        std::fs::write(project.path().join(".gobby").join("project.json"), "{}")
            .context("write the project marker")?;
        std::fs::create_dir(project.path().join("inside"))
            .context("create a project subdirectory")?;
        let aliases = TempDir::new().context("a directory outside the project")?;
        symlink(project.path().join("inside"), aliases.path().join("alias"))
            .context("link the alias to the project subdirectory")?;
        Ok(Self { project, aliases })
    }

    fn alias(&self) -> PathBuf {
        self.aliases.path().join("alias")
    }

    fn physical_project(&self) -> Result<PathBuf> {
        self.project
            .path()
            .canonicalize()
            .context("the project's physical path")
    }
}

#[cfg(unix)]
#[test]
fn outside_project_guard_refuses_a_project_reached_through_a_symlink_alias() -> Result<()> {
    let fixture = AliasedProjectDir::new()?;
    let alias = fixture.alias();
    assert_eq!(
        find_project_root(&alias),
        None,
        "the alias's lexical parents hold no project: {}",
        alias.display()
    );

    let guarded = outside_any_project(&alias);

    assert_eq!(
        guarded,
        Err(fixture.physical_project()?),
        "the guard refuses the alias, whose physical path lies under the project"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn isolated_builder_refuses_a_working_directory_under_a_project_reached_through_a_symlink_alias()
-> Result<()> {
    let fixture = AliasedProjectDir::new()?;
    let alias = fixture.alias();

    let built = std::panic::catch_unwind(|| isolated_command(gdaemon_program(), &alias));

    assert!(
        built.is_err(),
        "the builder refuses a working directory whose physical path lies under a project: {}",
        alias.display()
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn isolated_builder_runs_the_child_at_the_physical_path_of_an_aliased_root() -> Result<()> {
    let root = TempDir::new().context("a temporary root")?;
    let aliases = TempDir::new().context("a directory for the alias")?;
    let alias = aliases.path().join("root");
    symlink(root.path(), &alias).context("link the alias to the root")?;
    let physical = root
        .path()
        .canonicalize()
        .context("the root's physical path")?;

    let command = isolated_command(gdaemon_program(), &alias);

    assert_eq!(
        command.get_current_dir(),
        Some(physical.as_path()),
        "the child runs at the root's physical path"
    );
    for key in ["GOBBY_HOME", "HOME"] {
        assert_eq!(
            explicit_env(&command, key),
            Some(physical.clone()),
            "{key} is the root's physical path"
        );
    }
    assert_eq!(
        explicit_env(&command, "TMPDIR"),
        Some(physical.join("tmp")),
        "TMPDIR is inside the root's physical path"
    );
    Ok(())
}

#[test]
fn schema_child_environment_is_cleared_to_the_allowlist() -> Result<()> {
    let home = SchemaChildHome::new()?;

    let output = schema_child_command(Path::new("/usr/bin/env"), &home, TEST_HUB).output()?;

    // Only the names are compared and shown: an inherited value may be a secret. A line
    // whose text before '=' is not a variable name may be part of a multi-line value, so
    // it is counted, never printed.
    let printed = String::from_utf8(output.stdout)?;
    let (keys, other_lines) = environment_names(&printed);
    assert!(
        output.status.success(),
        "the environment-printing child succeeds: {}, names {keys:?}, {other_lines} other lines",
        output.status
    );
    let allowed: BTreeSet<&str> = SCHEMA_CHILD_ALLOWLIST.into_iter().collect();
    assert_eq!(
        (keys, other_lines),
        (allowed, 0),
        "the schema child's environment is the allowlist and no other line is printed"
    );
    Ok(())
}

/// The variable names in `env` output, and the number of lines that do not start with one.
fn environment_names(printed: &str) -> (BTreeSet<&str>, usize) {
    let mut names = BTreeSet::new();
    let mut other_lines = 0;
    for line in printed.lines() {
        match line.split_once('=') {
            Some((name, _)) if is_variable_name(name) => {
                names.insert(name);
            }
            _ => other_lines += 1,
        }
    }
    (names, other_lines)
}

/// Whether `name` matches `[A-Za-z_][A-Za-z0-9_]*`.
fn is_variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|rest| rest.is_ascii_alphanumeric() || rest == '_')
}

#[test]
fn environment_names_count_value_fragments_without_naming_them() {
    let printed = "HOME=/tmp/a\nPEM=-----BEGIN\nAbC/de+f=\n=x\n9X=1\nno equals\n_ok_1=v\n";
    let (names, other_lines) = environment_names(printed);
    assert_eq!(
        names,
        BTreeSet::from(["HOME", "PEM", "_ok_1"]),
        "only lines that start with a variable name count as names"
    );
    assert_eq!(
        other_lines, 4,
        "the value fragment, the empty name, the digit-led name and the line with no '=' are counted"
    );
}

#[test]
fn schema_child_with_a_refused_password_fails_with_the_fixed_text_outside_any_project() -> Result<()>
{
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    let wrong_password = with_wrong_password(&database_url);
    let home = SchemaChildHome::new()?;
    let schema = format!("gdaemon_refused_password_{}", std::process::id());
    let mut command = schema_child_command(gdaemon_program(), &home, &wrong_password);
    command.args(["schema", "plan", "--schema", &schema]);
    // Checked before the spawn: a child outside the private directory could reach a daemon.
    assert_schema_child_isolation(&home, &command, &wrong_password);

    let output = command.output()?;

    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        !output.status.success(),
        "the refused connect fails: {stderr}"
    );
    // The schema CLI replaces the connect cause with this fixed text, so the cause is shown
    // by the no-grant connect below and the working directory by the child that prints it.
    assert!(
        stderr.contains(SCHEMA_CONNECT_REFUSED),
        "the child reports the refused connect: {stderr}"
    );
    let refused = connect_readwrite_without_grant(&wrong_password)
        .err()
        .expect("the test hub refuses the wrong password");
    assert!(
        is_invalid_password(&refused),
        "the hub refuses the wrong password with SQLSTATE 28P01, the code that starts a grant \
         rehandshake"
    );

    let printed = schema_child_command(Path::new("/bin/pwd"), &home, &wrong_password).output()?;
    assert!(printed.status.success(), "{printed:?}");
    let cwd = PathBuf::from(String::from_utf8(printed.stdout)?.trim_end());
    assert_eq!(
        find_project_root(&cwd),
        None,
        "no Gobby project lies above the directory the child ran in: {}",
        cwd.display()
    );
    Ok(())
}

/// Whether `error`'s chain holds a server refusal of the password (SQLSTATE 28P01).
fn is_invalid_password(error: &anyhow::Error) -> bool {
    error.chain().any(|source| {
        source
            .downcast_ref::<postgres::Error>()
            .and_then(postgres::Error::as_db_error)
            .is_some_and(|db_error| db_error.code() == &postgres::error::SqlState::INVALID_PASSWORD)
    })
}

/// `DATABASE_URL` from `env` through the shared guard entry.
fn database_url_from(env: &dyn Fn(&str) -> Option<String>) -> Result<String, DbUrlError> {
    database_url_with_env(env)
}

/// The test hub from the process environment. Always `Some`: a missing or refused hub panics.
fn test_database_url() -> Option<String> {
    Some(database_url_for_tests().unwrap_or_else(|error| panic!("{error}")))
}

#[test]
fn database_url_comes_from_the_shared_entry() {
    let only_database_url = |name: &str| (name == "DATABASE_URL").then(|| TEST_HUB.to_string());
    assert_eq!(
        database_url_from(&only_database_url),
        Ok(TEST_HUB.to_string())
    );
    let live_hub = |name: &str| (name == "DATABASE_URL").then(|| LIVE_HUB.to_string());
    assert!(matches!(
        database_url_from(&live_hub),
        Err(DbUrlError::Refused(_))
    ));
}

#[test]
fn data_preflight_cli_preserves_initialized_schema_version() -> Result<()> {
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    let scratch = ScratchSchema {
        database_url: database_url.clone(),
        name: format!("gdaemon_data_preflight_{}", std::process::id()),
    };
    let mut admin = connect_readwrite_without_grant(&database_url)?;
    SchemaRunner::new(&mut admin, &scratch.name)?.apply()?;
    let before = SchemaRunner::new(&mut admin, &scratch.name)?.current_version()?;
    let output = schema_cli_output(
        &["schema", "preflight", "--schema", &scratch.name],
        &database_url,
    )?;
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("preflight:"), "{stdout}");
    assert_eq!(
        SchemaRunner::new(&mut admin, &scratch.name)?.current_version()?,
        before
    );
    Ok(())
}

/// The preflight runs before a daemon is stopped, so it refuses the routes the start refuses.
/// The explicit pair passes that check and reaches the hub, which refuses the password.
#[test]
fn preflight_refuses_native_memory_without_native_hooks() -> Result<()> {
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    let wrong_password = with_wrong_password(&database_url);
    for (routes, expected) in [
        ("{hooks: proxy}", "set front_door.routes.memory to proxy"),
        ("{hooks: proxy, memory: proxy}", SCHEMA_CONNECT_REFUSED),
    ] {
        let home = SchemaChildHome::new()?;
        let mut command = schema_child_command(gdaemon_program(), &home, &wrong_password);
        command.args(["schema", "preflight"]);
        assert_schema_child_isolation(&home, &command, &wrong_password);
        let gobby_home = explicit_env(&command, "GOBBY_HOME").context("GOBBY_HOME is set")?;
        gobby_core::durable_file::durable_replace(
            &gobby_home.join("bootstrap.yaml"),
            format!("front_door:\n  routes: {routes}\n").as_bytes(),
            0o600,
        )?;
        let output = command.output()?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(!output.status.success(), "{routes}: {stderr}");
        assert!(stderr.contains(expected), "{routes}: {stderr}");
    }
    Ok(())
}

struct ScratchSchema {
    database_url: String,
    name: String,
}

impl Drop for ScratchSchema {
    fn drop(&mut self) {
        if let Ok(mut client) = connect_readwrite_without_grant(&self.database_url) {
            let _ =
                client.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{}\" CASCADE", self.name));
        }
    }
}

fn scoped_database_url(database_url: &str, schema: &str) -> String {
    let separator = if database_url.contains('?') { '&' } else { '?' };
    format!("{database_url}{separator}options=-csearch_path%3D{schema}")
}

#[test]
fn apply_builds_verified_baseline_in_named_schema() -> Result<()> {
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    let scratch = ScratchSchema {
        database_url: database_url.clone(),
        name: format!("gdaemon_cli_{}", std::process::id()),
    };
    let mut admin =
        connect_readwrite_without_grant(&database_url).context("connect to test PostgreSQL")?;
    admin.batch_execute(&format!(
        "DROP SCHEMA IF EXISTS \"{}\" CASCADE",
        scratch.name
    ))?;

    let output = schema_cli_output(
        &["schema", "apply", "--schema", &scratch.name],
        &database_url,
    )?;
    assert!(
        output.status.success(),
        "gdaemon apply failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let report = SchemaRunner::new(&mut admin, &scratch.name)?.verify()?;
    assert!(report.checked_receipts > 0);
    assert!(report.checked_seed_rows > 0);
    assert!(report.checked_catalog_objects > 0);
    Ok(())
}

#[test]
fn apply_uses_connection_current_schema_by_default() -> Result<()> {
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    let scratch = ScratchSchema {
        database_url: database_url.clone(),
        name: format!("gdaemon_current_schema_{}", std::process::id()),
    };
    let mut admin =
        connect_readwrite_without_grant(&database_url).context("connect to test PostgreSQL")?;
    admin.batch_execute(&format!(
        "DROP SCHEMA IF EXISTS \"{}\" CASCADE; CREATE SCHEMA \"{}\"",
        scratch.name, scratch.name
    ))?;
    let scoped_url = scoped_database_url(&database_url, &scratch.name);

    let output = schema_cli_output(&["schema", "apply"], &scoped_url)?;
    assert!(
        output.status.success(),
        "gdaemon apply failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let report = SchemaRunner::new(&mut admin, &scratch.name)?.verify()?;
    assert!(report.checked_receipts > 0);
    assert!(report.checked_seed_rows > 0);
    assert!(report.checked_catalog_objects > 0);
    Ok(())
}

#[test]
fn sweep_drops_only_aged_unlocked_test_schemas() -> Result<()> {
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    let process_id = std::process::id();
    let authority = ScratchSchema {
        database_url: database_url.clone(),
        name: format!("gdaemon_sweep_authority_{process_id}"),
    };
    let stale = ScratchSchema {
        database_url: database_url.clone(),
        name: format!("gobby_test_0_{process_id}_stale_deadbeef"),
    };
    let live = ScratchSchema {
        database_url: database_url.clone(),
        name: format!("gobby_test_0_{process_id}_live_cafebabe"),
    };
    let stale_auth = ScratchSchema {
        database_url: database_url.clone(),
        name: format!("{}_agent_auth", stale.name),
    };
    let live_auth = ScratchSchema {
        database_url: database_url.clone(),
        name: format!("{}_agent_auth", live.name),
    };
    let mut admin =
        connect_readwrite_without_grant(&database_url).context("connect to test PostgreSQL")?;
    SchemaRunner::new(&mut admin, &authority.name)?.apply()?;
    admin.batch_execute(&format!(
        "CREATE SCHEMA \"{}\"; CREATE SCHEMA \"{}\"; \
         CREATE SCHEMA \"{}\"; CREATE SCHEMA \"{}\"",
        stale.name, live.name, stale_auth.name, live_auth.name,
    ))?;
    admin.query_one("SELECT pg_advisory_lock(hashtext($1))", &[&live.name])?;

    let scoped_url = scoped_database_url(&database_url, &authority.name);
    let output = schema_cli_output(
        &["schema", "sweep-test-schemas", "--age-hours", "1"],
        &scoped_url,
    )?;

    assert!(
        output.status.success(),
        "gdaemon sweep failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stale_exists: bool = admin
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname = $1)",
            &[&stale.name],
        )?
        .get(0);
    let live_exists: bool = admin
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname = $1)",
            &[&live.name],
        )?
        .get(0);
    let stale_auth_exists: bool = admin
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname = $1)",
            &[&stale_auth.name],
        )?
        .get(0);
    let live_auth_exists: bool = admin
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname = $1)",
            &[&live_auth.name],
        )?
        .get(0);
    admin.query_one("SELECT pg_advisory_unlock(hashtext($1))", &[&live.name])?;

    assert!(!stale_exists);
    assert!(live_exists);
    assert!(!stale_auth_exists);
    assert!(
        live_auth_exists,
        "a live hub's lease must protect its auth schema"
    );
    Ok(())
}

#[test]
fn sweep_rejects_database_schema_identity_mismatch() -> Result<()> {
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    let scratch = ScratchSchema {
        database_url: database_url.clone(),
        name: format!("gdaemon_sweep_mismatch_{}", std::process::id()),
    };
    let mut admin =
        connect_readwrite_without_grant(&database_url).context("connect to test PostgreSQL")?;
    SchemaRunner::new(&mut admin, &scratch.name)?.apply()?;
    let embedded_version = SchemaIdentityContract::embedded().latest_version;
    admin.execute(
        &format!(
            "DELETE FROM \"{}\".schema_migrations WHERE version = $1",
            scratch.name
        ),
        &[&embedded_version],
    )?;

    let scoped_url = scoped_database_url(&database_url, &scratch.name);
    let output = schema_cli_output(
        &["schema", "sweep-test-schemas", "--age-hours", "1"],
        &scoped_url,
    )?;
    let stderr = String::from_utf8(output.stderr)?;

    assert!(!output.status.success());
    assert!(
        stderr.contains(&format!(
            "binary-embedded schema identity v{embedded_version} does not match database schema v{}",
            embedded_version - 1
        )),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn plan_reports_fresh_schema_without_creating_it() -> Result<()> {
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    let scratch = ScratchSchema {
        database_url: database_url.clone(),
        name: format!("gdaemon_plan_fresh_{}", std::process::id()),
    };
    let mut admin =
        connect_readwrite_without_grant(&database_url).context("connect to test PostgreSQL")?;
    admin.batch_execute(&format!(
        "DROP SCHEMA IF EXISTS \"{}\" CASCADE",
        scratch.name
    ))?;

    let output = schema_cli_output(
        &["schema", "plan", "--schema", &scratch.name],
        &database_url,
    )?;
    assert!(
        output.status.success(),
        "gdaemon plan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("baseline_pending=true"), "{stdout}");

    let exists: bool = admin
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)",
            &[&scratch.name],
        )?
        .get(0);
    assert!(!exists, "plan must not create the schema it reports on");
    Ok(())
}

#[test]
fn plan_after_apply_reports_no_pending() -> Result<()> {
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    let scratch = ScratchSchema {
        database_url: database_url.clone(),
        name: format!("gdaemon_plan_applied_{}", std::process::id()),
    };
    let mut admin =
        connect_readwrite_without_grant(&database_url).context("connect to test PostgreSQL")?;
    admin.batch_execute(&format!(
        "DROP SCHEMA IF EXISTS \"{}\" CASCADE",
        scratch.name
    ))?;

    let applied = schema_cli_output(
        &["schema", "apply", "--schema", &scratch.name],
        &database_url,
    )?;
    assert!(
        applied.status.success(),
        "gdaemon apply failed: {}",
        String::from_utf8_lossy(&applied.stderr)
    );

    let output = schema_cli_output(
        &["schema", "plan", "--schema", &scratch.name],
        &database_url,
    )?;
    assert!(
        output.status.success(),
        "gdaemon plan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("pending_migrations=0"), "{stdout}");
    assert!(stdout.contains("baseline_pending=false"), "{stdout}");
    Ok(())
}

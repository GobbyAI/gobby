//! `gdaemon pack` and `gdaemon unpack`.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use assert_cmd::Command;
use clap::Parser as _;
use gobby_core::activation;
use gobby_daemon::oneshot::pack::{ArchiveCommand, run_admitted};
use serde_json::json;

use crate::http_replay::text_alias::{alias_response, run_text, with_run_database};

// gobby-client formats this file with edition 2021, which orders its imports differently.
#[rustfmt::skip]
#[path = "../../gclient/tests/support/cli_golden.rs"]
mod cli_golden;
#[path = "../../gclient/tests/support/pack_goldens.rs"]
mod pack_goldens;

const AGENT_MARKERS: [&str; 4] = [
    "GOBBY_AGENT_RUN_ID",
    "GOBBY_MANAGED_EXECUTION_ID",
    "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
    "GOBBY_AGENT_API_TOKEN",
];
const ACCOUNT_FIXTURE: &str = "GOBBY_TEST_PACK_ACCOUNT_FIXTURE";
const ARGV_FIXTURE: &str = "GOBBY_TEST_PACK_ARGV_FIXTURE";
const FIXTURE_DATABASE: &str =
    "postgresql://archive_fixture_user@127.0.0.1:60892/archive_fixture_database";

#[derive(clap::Parser)]
struct FixtureCommand {
    #[command(subcommand)]
    action: ArchiveCommand,
}

#[test]
fn one_shot_fixture() -> anyhow::Result<()> {
    let Some(account) = std::env::var_os(ACCOUNT_FIXTURE) else {
        return Ok(());
    };
    let arguments: Vec<String> = serde_json::from_str(&std::env::var(ARGV_FIXTURE)?)?;
    let fixture =
        FixtureCommand::try_parse_from(std::iter::once("gdaemon".to_owned()).chain(arguments))?;
    std::process::exit(run_admitted(fixture.action, |operation| {
        activation::refusal_for_test(operation, Path::new(&account))
    }));
}

fn fixture_process(
    account: &Path,
    home: &Path,
    cwd: &Path,
    arguments: &[String],
) -> anyhow::Result<Command> {
    let (_, module) = module_path!().split_once("::").expect("suite test module");
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--exact", "--nocapture", "--quiet"])
        .arg(format!("{module}::one_shot_fixture"))
        .env_clear()
        .env(ACCOUNT_FIXTURE, account)
        .env(ARGV_FIXTURE, serde_json::to_string(arguments)?)
        .env("GOBBY_HOME", home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("PATH", cwd.join("empty-path"))
        .current_dir(cwd)
        .timeout(Duration::from_secs(30));
    Ok(command)
}

#[test]
fn callers_are_admitted_first() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    fs::create_dir(&home)?;
    let account = root.path().join("account-without-credential");
    fs::create_dir(&account)?;

    for verb in ["pack", "unpack"] {
        let mut arguments = vec![verb.to_owned()];
        if verb == "unpack" {
            arguments.push("fixture-missing.tar.gz".to_owned());
        }
        for marker in AGENT_MARKERS {
            let result = Command::cargo_bin("gdaemon")?
                .args(&arguments)
                .env_clear()
                .env("GOBBY_HOME", &home)
                .env("GOBBY_TEST_PROTECT", "1")
                .env(marker, "fixture-marker")
                .current_dir(root.path())
                .timeout(Duration::from_secs(30))
                .output()?;
            let stderr = String::from_utf8(result.stderr)?;
            assert_eq!(result.status.code(), Some(1), "{verb} {marker}: {stderr}");
            assert!(
                stderr.contains("spawned_agent_refused: spawned agents may not stop or start"),
                "{verb} {marker}: {stderr}"
            );
            assert!(result.stdout.is_empty(), "{verb} {marker}");
            assert_eq!(fs::read_dir(&home)?.count(), 0, "{verb} touched Gobby home");
        }
        let result = fixture_process(&account, &home, root.path(), &arguments)?.output()?;
        let stderr = String::from_utf8(result.stderr)?;
        assert_eq!(result.status.code(), Some(1), "{verb}: {stderr}");
        assert!(
            stderr.contains("no spawn marker and no readable operator credential"),
            "{verb}: {stderr}"
        );
        assert_eq!(fs::read_dir(&home)?.count(), 0, "{verb} touched Gobby home");
    }
    Ok(())
}

fn corpus_archive(directory: &Path, variant: &str) -> anyhow::Result<()> {
    let code = "import sys\nfrom pathlib import Path\nfrom tests.contracts.recorder_v3_cli_fixtures import build_archive_fixture\nbuild_archive_fixture(Path(sys.argv[1]), sys.argv[2])";
    python_archive_fixture(code, directory, variant)
}

fn python_archive_fixture(code: &str, path: &Path, argument: &str) -> anyhow::Result<()> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fixture = std::process::Command::new("uv")
        .args(["run", "--no-sync", "--offline", "python", "-B", "-c", code])
        .arg(path)
        .arg(argument)
        .current_dir(repo)
        .env_remove("DATABASE_URL")
        .env_remove("GOBBY_SCHEMA_TEST_DATABASE_URL")
        .env_remove("VIRTUAL_ENV")
        .env("GOBBY_TEST_PROTECT", "1")
        .output()?;
    anyhow::ensure!(
        fixture.status.success(),
        "Python archive fixture: {}",
        String::from_utf8_lossy(&fixture.stderr)
    );
    Ok(())
}

#[test]
fn archive_goldens_replay() -> anyhow::Result<()> {
    pack_goldens::assert_all_cases_assigned(Path::new(env!("CARGO_MANIFEST_DIR")))?;
    for name in pack_goldens::ONE_SHOT_CASES {
        let mut golden = cli_golden::CliGolden::load(name)?;
        if name == "cli_v1a_pack_archive" {
            // The recorder aliased the fixed policy name when it matched the hub user.
            let policy = "protected @run:hub_user@ database";
            anyhow::ensure!(
                golden.response.stderr.contains(policy),
                "{name} policy text"
            );
            golden.response.stderr =
                golden
                    .response
                    .stderr
                    .replacen(policy, "protected gobby_test database", 1);
        }
        assert!(
            golden.invocation.stdin.is_none(),
            "{name} requires a stdin fixture"
        );
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let cwd = root.join("cwd");
        let home = root.join("home");
        let account = root.join("operator");
        fs::create_dir(&cwd)?;
        fs::create_dir(&home)?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        fs::create_dir_all(account.join(".gobby"))?;
        fs::write(account.join(".gobby/bootstrap.yaml"), b"{}\n")?;

        let archive = cwd.join("gobby-pack-fixture.tar.gz");
        if golden.invocation.cwd.as_deref() == Some("archive") {
            let variant = if name == "cli_v1a_unpack_without_manifest" {
                "without_manifest"
            } else {
                "with_manifest"
            };
            corpus_archive(&cwd, variant)?;
        } else {
            write_pack_fixture_bootstrap(&home, Some(FIXTURE_DATABASE))?;
            fs::write(
                home.join("machine_id"),
                b"00000000-0000-4000-8000-000000000001",
            )?;
            fs::write(
                home.join(".secret_kek"),
                b"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            )?;
        }
        let arguments = golden
            .invocation
            .argv
            .iter()
            .map(|argument| argument.replace("@root:cwd@", &cwd.to_string_lossy()))
            .collect::<Vec<_>>();
        let child = fixture_process(&account, &home, &cwd, &arguments)?.output()?;
        let stdout = String::from_utf8(child.stdout)?;
        // The child exits inside the test function, so the only harness text is its opening line.
        let stdout = stdout
            .strip_prefix("\nrunning 1 test\n")
            .context("one-shot fixture did not enter its test function")?;
        let stderr = String::from_utf8(child.stderr)?;
        let mut roots = json!({"home": home, "cwd": cwd});
        if golden.response.stdout.contains("@root:archive@") {
            roots["archive"] = json!(archive);
        }
        let aliases = with_run_database(run_text(&roots, &json!({}))?, FIXTURE_DATABASE)?;
        let actual = alias_response(
            &json!({"exit": child.status.code(), "stdout": stdout, "stderr": stderr}),
            &aliases,
        );
        golden.assert_output(
            serde_json::from_value(actual["exit"].clone())
                .with_context(|| format!("{name} exit"))?,
            actual["stdout"]
                .as_str()
                .with_context(|| format!("{name} stdout"))?,
            actual["stderr"]
                .as_str()
                .with_context(|| format!("{name} stderr"))?,
        );
        if name == "cli_v1a_unpack_no_postgres" {
            assert_eq!(
                fs::read(home.join("session_summaries/cli-fixture.md"))?,
                b"# CLI fixture summary\n"
            );
        } else {
            assert!(
                !home.join("session_summaries").exists(),
                "{name} wrote archive contents"
            );
        }
        assert!(
            !cwd.join("cli-v1a-pack.tar.gz").exists(),
            "{name} published an archive"
        );
    }
    Ok(())
}

#[test]
fn unpack_disposes_of_docker_volume_members_explicitly() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let account = root.path().join("operator");
    fs::create_dir(&home)?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
    fs::create_dir_all(account.join(".gobby"))?;
    fs::write(account.join(".gobby/bootstrap.yaml"), b"{}\n")?;

    let member = "gobby/docker-volumes/fixture-volume.tar.gz";
    let archive = root.path().join("with-volume.tar.gz");
    let code = r#"
import io
import sys
import tarfile

data = b"isolated volume fixture\n"
with tarfile.open(sys.argv[1], "w:gz") as archive:
    member = tarfile.TarInfo(sys.argv[2])
    member.size = len(data)
    archive.addfile(member, io.BytesIO(data))
"#;
    python_archive_fixture(code, &archive, member)?;
    let arguments = [
        "unpack".to_owned(),
        archive.display().to_string(),
        "--no-postgres".to_owned(),
    ];
    let child = fixture_process(&account, &home, root.path(), &arguments)?.output()?;
    if child.status.success() {
        let stdout = String::from_utf8(child.stdout)?;
        assert!(
            stdout.contains("fixture-volume") && stdout.to_ascii_lowercase().contains("skip"),
            "unreported skipped volume: {stdout}"
        );
    } else {
        let stderr = String::from_utf8(child.stderr)?;
        assert!(
            stderr.to_ascii_lowercase().contains("docker volume"),
            "volume refusal did not explain the unsupported operation: {stderr}"
        );
    }
    assert!(!home.join("docker-volumes").exists());
    Ok(())
}

#[test]
fn pack_refuses_unusable_output_before_postgres_probe() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let account = root.path().join("operator");
    fs::create_dir(&home)?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
    fs::create_dir_all(account.join(".gobby"))?;
    fs::write(account.join(".gobby/bootstrap.yaml"), b"{}\n")?;
    write_pack_fixture_bootstrap(&home, Some(FIXTURE_DATABASE))?;
    let existing_directory = root.path().join("a-directory.tar.gz");
    fs::create_dir(&existing_directory)?;
    for output in [
        root.path().join("missing-parent/backup.tar.gz"),
        existing_directory,
    ] {
        let arguments = [
            "pack".to_owned(),
            "--dry-run".to_owned(),
            output.display().to_string(),
        ];
        let child = fixture_process(&account, &home, root.path(), &arguments)?
            .env("GOBBY_ARCHIVE_PREFLIGHT", "1")
            .output()?;
        let stderr = String::from_utf8(child.stderr)?;
        assert_eq!(child.status.code(), Some(1));
        assert!(
            stderr.contains("archive output") && stderr.contains("directory"),
            "{stderr}"
        );
        assert!(
            !stderr.contains("PostgreSQL"),
            "preflight probed PostgreSQL: {stderr}"
        );
        assert!(
            !home.join("gobby.pid").exists(),
            "preflight acquired a maintenance claim"
        );
    }
    Ok(())
}

fn write_pack_fixture_bootstrap(home: &Path, database_url: Option<&str>) -> anyhow::Result<()> {
    let files_home = home.join("files");
    fs::create_dir(&files_home)?;
    fs::set_permissions(&files_home, fs::Permissions::from_mode(0o700))?;
    let files_home = files_home.canonicalize()?;
    let mut bootstrap = format!("files_home: {}\n", serde_json::to_string(&files_home)?);
    if let Some(url) = database_url {
        bootstrap.push_str(&format!("database_url: {url}\n"));
    }
    let path = home.join("bootstrap.yaml");
    fs::write(&path, bootstrap)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn pack_fixture_home(
    root: &Path,
    database_url: Option<&str>,
) -> anyhow::Result<(PathBuf, PathBuf)> {
    let home = root.join("home");
    let account = root.join("operator");
    fs::create_dir(&home)?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
    fs::create_dir_all(account.join(".gobby"))?;
    fs::write(account.join(".gobby/bootstrap.yaml"), b"{}\n")?;
    write_pack_fixture_bootstrap(&home, database_url)?;
    fs::create_dir(root.join(".gobby"))?;
    fs::write(root.join(".gobby/project.json"), b"{}\n")?;
    Ok((home, account))
}

#[test]
fn pack_dry_run_lists_the_current_project_state() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let (home, account) = pack_fixture_home(root.path(), Some(FIXTURE_DATABASE))?;
    let arguments = [
        "pack".to_owned(),
        "--dry-run".to_owned(),
        "--no-docker".to_owned(),
    ];
    let child = fixture_process(&account, &home, root.path(), &arguments)?.output()?;
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stderr)
    );
    let stdout = String::from_utf8(child.stdout)?;
    assert!(
        stdout.contains("project-gobby/ (3B, 1 file"),
        "project state was absent from preview: {stdout}"
    );
    Ok(())
}

#[test]
fn pack_without_a_database_includes_project_state_and_no_postgres_payload() -> anyhow::Result<()> {
    const NO_POSTGRES_BACKUP: &str = "No PostgreSQL backup: no database is configured.";
    let root = tempfile::tempdir()?;
    let (home, account) = pack_fixture_home(root.path(), None)?;
    let output = root.path().join("out.tar.gz");
    let arguments = [
        "pack".to_owned(),
        output.display().to_string(),
        "--no-docker".to_owned(),
    ];
    let preview = [arguments.as_slice(), &["--dry-run".to_owned()]].concat();
    let child = fixture_process(&account, &home, root.path(), &arguments)?.output()?;
    assert!(
        child.status.success(),
        "pack requires a database even though none is configured: {}",
        String::from_utf8_lossy(&child.stderr)
    );
    let stdout = String::from_utf8(child.stdout)?;
    assert!(stdout.contains(NO_POSTGRES_BACKUP), "{stdout}");
    let listing = std::process::Command::new("tar")
        .arg("-tzf")
        .arg(&output)
        .output()?;
    assert!(listing.status.success(), "cannot list the produced archive");
    let listing = String::from_utf8(listing.stdout)?;
    assert!(
        listing
            .lines()
            .any(|name| name == "project-gobby/project.json"),
        "{listing}"
    );
    assert!(!listing.contains("gobby/postgres/"), "{listing}");
    let manifest = std::process::Command::new("tar")
        .arg("-xOzf")
        .arg(&output)
        .arg("gobby/manifest.json")
        .output()?;
    assert!(
        manifest.status.success(),
        "cannot read the produced archive manifest"
    );
    let manifest: serde_json::Value = serde_json::from_slice(&manifest.stdout)?;
    assert_eq!(manifest["postgres_backup"], false, "{manifest}");

    let child = fixture_process(&account, &home, root.path(), &preview)?
        .env("GOBBY_ARCHIVE_PREFLIGHT", "1")
        .output()?;
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stderr)
    );
    let child = fixture_process(&account, &home, root.path(), &preview)?.output()?;
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stderr)
    );
    let stdout = String::from_utf8(child.stdout)?;
    assert!(stdout.contains(NO_POSTGRES_BACKUP), "{stdout}");
    assert!(!stdout.contains("gobby/postgres/"), "{stdout}");
    Ok(())
}

fn init_hook_fixture_repository(cwd: &Path, account: &Path) -> anyhow::Result<()> {
    let git_path = std::env::var_os("PATH").context("PATH contains Git for the fixture")?;
    let output = std::process::Command::new("git")
        .args(["init", "--quiet", "--template="])
        .env_clear()
        .env("PATH", git_path)
        .env("HOME", account)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", account.join("absent-gitconfig"))
        .current_dir(cwd)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "initialize isolated Git repository: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn hook_fixture_archive(account: &Path, home: &Path, cwd: &Path) -> anyhow::Result<PathBuf> {
    let archive = cwd.join("hooks-restore.tar.gz");
    let arguments = [
        "pack".to_owned(),
        archive.display().to_string(),
        "--no-docker".to_owned(),
    ];
    let output = fixture_process(account, home, cwd, &arguments)?.output()?;
    anyhow::ensure!(
        output.status.success(),
        "create the isolated archive: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(archive)
}

fn unpack_hook_fixture(
    account: &Path,
    home: &Path,
    cwd: &Path,
    archive: &Path,
    dry_run: bool,
) -> anyhow::Result<Command> {
    let mut arguments = vec![
        "unpack".to_owned(),
        archive.display().to_string(),
        "--force".to_owned(),
        "--no-docker".to_owned(),
        "--no-postgres".to_owned(),
    ];
    if dry_run {
        arguments.push("--dry-run".to_owned());
    }
    let mut command = fixture_process(account, home, cwd, &arguments)?;
    command
        .env("HOME", account)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", account.join("absent-gitconfig"));
    Ok(command)
}

#[test]
fn unpack_refreshes_git_hooks_only_after_restore() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let cwd = root.path().canonicalize()?;
    let (home, account) = pack_fixture_home(&cwd, None)?;
    init_hook_fixture_repository(&cwd, &account)?;
    let hooks = cwd.join(".git/hooks");
    fs::create_dir_all(&hooks)?;
    let stale = hooks.join("pre-push");
    let stale_bytes =
        b"#!/bin/sh\n\n# >>> GOBBY HOOK START >>>\n# stale fixture\n# <<< GOBBY HOOK END <<<\n";
    fs::write(&stale, stale_bytes)?;
    let user = hooks.join("post-merge");
    let user_bytes = b"#!/bin/sh\nprintf 'my own hook\\n'\n";
    fs::write(&user, user_bytes)?;
    let archive = hook_fixture_archive(&account, &home, &cwd)?;
    unpack_hook_fixture(&account, &home, &cwd, &archive, true)?
        .assert()
        .success();
    assert_eq!(fs::read(&stale)?, stale_bytes);

    let project = cwd.join(".gobby/project.json");
    fs::remove_file(&project)?;
    unpack_hook_fixture(&account, &home, &cwd, &archive, false)?
        .assert()
        .success();
    assert_eq!(fs::read(project)?, b"{}\n");
    let installed = fs::read_to_string(stale)?;
    assert!(installed.contains("GOBBY HOOK START"), "{installed}");
    assert!(!installed.contains("stale fixture"), "{installed}");
    let retained = fs::read(user)?;
    assert!(retained.ends_with(&user_bytes[b"#!/bin/sh\n".len()..]));
    Ok(())
}

#[test]
fn unpack_reports_git_hook_failure_after_a_successful_restore() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let cwd = root.path().canonicalize()?;
    let (home, account) = pack_fixture_home(&cwd, None)?;
    init_hook_fixture_repository(&cwd, &account)?;
    let outside = cwd.join("external-hooks");
    fs::create_dir(&outside)?;
    let private = outside.join("pre-push");
    fs::write(&private, b"outside hook")?;
    std::os::unix::fs::symlink(&outside, cwd.join(".git/hooks"))?;
    let archive = hook_fixture_archive(&account, &home, &cwd)?;
    let project = cwd.join(".gobby/project.json");
    fs::remove_file(&project)?;

    let output = unpack_hook_fixture(&account, &home, &cwd, &archive, false)?.output()?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(output.status.success(), "{stderr}");
    assert_eq!(fs::read(project)?, b"{}\n");
    assert_eq!(fs::read(private)?, b"outside hook");
    assert!(
        stderr.contains("Warning: Could not open the Git hooks directory"),
        "{stderr}"
    );
    Ok(())
}

use std::fs::File;
use std::io::ErrorKind;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::child::{
    self, CancelSignal, Capture, ChildSpec, Cleanup, EnvPolicy, LeaderExit, ProviderEnvironment,
    RunOutcome, RunSpec,
};
use gobby_core::git_child::run_git_in_held_directory_capped;
use gobby_core::postgres_pool::Pool;
use gobby_core::project_metadata::{self, Metadata};
use gobby_core::validation_detection::ValidationDetectionConfig;
use gobby_runtime::classifier::{classify_validation_command, default_validation_detection_config};
use serde_json::{Value, json};
use uuid::Uuid;

use super::GitVerificationError;
use super::operation::{Checkout, Error, Owner, Result};
use super::repository::{FILE_MAX, git_command};
use super::tools::text;

const OUTPUT_LIMIT: usize = 64 * 1024;
const GIT_OUTPUT_LIMIT: u64 = 8 * 1024 * 1024;
const SAFE_ENV: &[&str] = &["HOME", "LANG", "LC_ALL", "PATH", "TERM", "TMPDIR"];
const SLOTS: &[&str] = &[
    "unit_tests",
    "integration",
    "doc_tests",
    "lint",
    "format",
    "type_check",
    "build",
    "security",
    "code_review",
];
const PRIMARY_ROOT: &str =
    "SELECT root_path FROM project_checkouts WHERE machine_id=$1 AND project_id=$2";

pub(super) async fn verify(
    pool: &Pool,
    root: &Path,
    owner: &Owner,
    id: Uuid,
    args: &Value,
) -> Result<Value> {
    Checkout::admit(pool, root, id, owner.project, Some(owner)).await?;
    let command = text(args, "command");
    let argv = match direct_argv(command) {
        Ok(argv) => argv,
        Err(rejection) => return Ok(rejection),
    };
    let seconds = args.get("timeout").map_or(Some(300), Value::as_u64);
    let Some(seconds) = seconds.filter(|seconds| (1..=300).contains(seconds)) else {
        return Ok(rejected("timeout must be between 1 and 300 seconds"));
    };
    let timeout = Duration::from_secs(seconds);
    let git = match git_args(&argv) {
        Ok(git) => git,
        Err(rejection) => return Ok(rejection),
    };
    let primary = if git.is_none() {
        if unscoped_test(command, &argv, None, false) {
            return Ok(unscoped());
        }
        let path: Option<String> = pool
            .get()
            .await
            .map_err(|_| Error::Store)?
            .query_opt(PRIMARY_ROOT, &[&owner.machine, &owner.project])
            .await
            .map_err(|_| Error::Store)?
            .map(|row| row.get(0));
        let Some(path) = path else {
            return Ok(undeclared(command));
        };
        let Some(marker) = primary_marker(path.clone(), owner.project).await? else {
            return Ok(undeclared(command));
        };
        let Some(test_slot) = exact_declaration(&marker, &argv) else {
            return Ok(undeclared(command));
        };
        let config = detection_config(&marker)?;
        if unscoped_test(command, &argv, Some(&config), test_slot) {
            return Ok(unscoped());
        }
        Some(path)
    } else {
        None
    };

    // The primary marker was read and released before acquiring the checkout's guard.
    let checkout = Checkout::open(pool, root, id, owner.project, Some(owner)).await?;
    checkout
        .transaction(async |tx| {
            checkout.lock(tx).await?;
            if let Some(primary) = &primary {
                let current = tx
                    .query_opt(PRIMARY_ROOT, &[&owner.machine, &owner.project])
                    .await?;
                if current.as_ref().map(|row| row.get::<_, &str>(0)) != Some(primary.as_str()) {
                    return Err(Error::Refused);
                }
            }
            if git.is_some() {
                checkout.repo.config().await?;
                checkout.repo.check_attrs(None).await?;
            }
            checkout.lock(tx).await?;
            Ok(())
        })
        .await?;
    let (directory, identity) = checkout.repo.into_verification_directory()?;
    // Only the directory descriptor and identity cross the process boundary, with no lock held.
    if !identity.is_current() {
        return Err(Error::Refused);
    }
    let mut result = if let Some(git) = git {
        run_git(&directory, &git, timeout).await?
    } else {
        run_configured(directory, root, &argv, timeout).await
    };
    if !identity.is_current() {
        return Err(Error::Refused);
    }
    if result["success"] == true && args["final"] == true {
        let checkout = Checkout::open(pool, root, id, owner.project, Some(owner)).await?;
        checkout.repo.config().await?;
        checkout.repo.check_attrs(None).await?;
        let (directory, current) = checkout.repo.into_verification_directory()?;
        if current.directory_ids() != identity.directory_ids() || !identity.is_current() {
            return Err(Error::Refused);
        }
        let status = run_git(
            &directory,
            &["status", "--porcelain"],
            Duration::from_secs(10),
        )
        .await?;
        if !identity.is_current() {
            return Err(Error::Refused);
        }
        if status["success"] != true {
            result["success"] = json!(false);
            result["error"] = json!("git status failed after verification");
            result["failure_category"] = json!("environment");
        } else if let Some(dirty) = status["stdout"].as_str().filter(|s| !s.is_empty()) {
            result["success"] = json!(false);
            result["error"] = json!("final verification failed: worktree is dirty");
            result["dirty_files"] = json!(dirty.lines().collect::<Vec<_>>());
            result["failure_category"] = json!("code");
        }
    }
    Ok(result)
}

async fn primary_marker(path: String, project: Uuid) -> Result<Option<Metadata>> {
    tokio::task::spawn_blocking(move || {
        let root = Path::new(&path);
        if !root.is_absolute() || root.canonicalize().ok().as_deref() != Some(root) {
            return Err(Error::Refused);
        }
        let guard = project_metadata::lock(root, project_metadata::MAX_LOCK_WAIT)
            .map_err(GitVerificationError::Metadata)?;
        let marker = guard
            .read_bounded(FILE_MAX)
            .map_err(GitVerificationError::Metadata)?;
        if let Some(marker) = &marker {
            let id = marker
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok());
            if id != Some(project) {
                return Err(Error::Refused);
            }
        }
        Ok(marker)
    })
    .await
    .map_err(|_| Error::Refused)?
}

fn exact_declaration(marker: &Metadata, argv: &[String]) -> Option<bool> {
    let verification = marker.get("verification")?.as_object()?;
    let ordinary = verification
        .iter()
        .filter(|(name, _)| SLOTS.contains(&name.as_str()));
    let custom = verification.get("custom").and_then(Value::as_object);
    let mut matched = None;
    for (name, value) in ordinary.chain(custom.into_iter().flatten()) {
        if value.as_str().and_then(shlex::split).as_deref() == Some(argv) {
            let test = matches!(name.as_str(), "unit_tests" | "integration" | "doc_tests");
            matched = Some(matched.unwrap_or(false) || test);
        }
    }
    matched
}

fn detection_config(marker: &Metadata) -> Result<ValidationDetectionConfig> {
    let defaults = default_validation_detection_config();
    let Some(overrides) = marker.get("validation_detection") else {
        return Ok(defaults);
    };
    let mut config: ValidationDetectionConfig =
        serde_json::from_value(overrides.clone()).map_err(|_| Error::Refused)?;
    config
        .recognized_wrappers
        .extend(defaults.recognized_wrappers);
    Ok(config)
}

fn unscoped_test(
    command: &str,
    argv: &[String],
    config: Option<&ValidationDetectionConfig>,
    test_slot: bool,
) -> bool {
    let classified = classify_validation_command(command, config);
    let execution = classified
        .as_ref()
        .is_some_and(|matched| matched.categories.iter().any(|category| category == "test"));
    let normalized = classified.as_ref().map_or(argv, |m| &m.normalized_argv);
    (test_slot || execution) && !has_test_scope(normalized)
}

fn has_test_scope(argv: &[String]) -> bool {
    const SCOPE_FLAGS: &[&str] = &[
        "--filter",
        "--grep",
        "--include",
        "--package",
        "--run",
        "--test",
        "--test-name-pattern",
        "--test-path-pattern",
        "--testNamePattern",
        "--testPathPattern",
        "-k",
        "-m",
        "-p",
        "-t",
    ];
    const WIDE: &[&str] = &[".", "./", "...", "./...", "all"];
    const COMMAND_WORDS: &[&str] = &[
        "exec", "jest", "nextest", "phpunit", "pytest", "rspec", "run", "test", "tests", "vitest",
    ];
    let scoped = |arg: &str| !arg.is_empty() && !arg.starts_with('-') && !WIDE.contains(&arg);
    for (index, token) in argv.iter().enumerate().skip(1) {
        if SCOPE_FLAGS.contains(&token.as_str()) {
            return argv.get(index + 1).is_some_and(|arg| scoped(arg));
        }
        if let Some((flag, value)) = token.split_once('=')
            && SCOPE_FLAGS.contains(&flag)
        {
            return scoped(value);
        }
    }
    argv.iter()
        .skip(1)
        .map(String::as_str)
        .find(|arg| !arg.starts_with('-') && !COMMAND_WORDS.contains(arg))
        .is_some_and(scoped)
}

fn direct_argv(command: &str) -> std::result::Result<Vec<String>, Value> {
    let argv = shlex::split(command)
        .ok_or_else(|| rejected("failed to parse command: No closing quotation"))?;
    let Some(program) = argv.first().filter(|arg| !arg.is_empty()) else {
        return Err(rejected("command is required"));
    };
    let basename = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program);
    let wrapped = basename == "env";
    if let Some((name, _)) = argv
        .get(usize::from(wrapped))
        .and_then(|arg| arg.split_once('='))
    {
        return Err(rejected(&format!(
            "verification environment variable '{name}' is not permitted"
        )));
    }
    if wrapped {
        return Err(rejected(
            "env wrapper requires KEY=VALUE assignments before the command",
        ));
    }
    if matches!(
        basename,
        "sh" | "bash" | "dash" | "zsh" | "ksh" | "fish" | "csh" | "tcsh" | "ash"
    ) {
        return Err(rejected(
            "shell launchers are not permitted for verification",
        ));
    }
    if basename == "git" && program != "git" {
        return Err(rejected("use the built-in git verification probes"));
    }
    Ok(argv)
}

fn git_args(argv: &[String]) -> std::result::Result<Option<Vec<&str>>, Value> {
    let words = argv.iter().map(String::as_str).collect::<Vec<_>>();
    let git = match words.as_slice() {
        ["git", "status"] | ["git", "status", "--porcelain"] => words[1..].to_vec(),
        ["git", "diff", flags @ ..] => {
            for flag in flags {
                if !matches!(
                    *flag,
                    "--stat"
                        | "--check"
                        | "--cached"
                        | "--name-only"
                        | "--exit-code"
                        | "--quiet"
                        | "--no-ext-diff"
                        | "--no-textconv"
                ) {
                    return Err(rejected(&format!(
                        "git diff flag '{flag}' is not permitted for verification"
                    )));
                }
            }
            let mut safe = words[1..].to_vec();
            safe.extend(["--no-ext-diff", "--no-textconv"]);
            safe
        }
        ["git", subcommand, ..] => {
            return Err(rejected(&format!(
                "git subcommand '{subcommand}' is not permitted for verification"
            )));
        }
        ["git"] => return Err(rejected("git subcommand is required for verification")),
        _ => return Ok(None),
    };
    Ok(Some(git))
}

async fn run_git(directory: &OwnedFd, args: &[&str], timeout: Duration) -> Result<Value> {
    match run_git_in_held_directory_capped(
        directory,
        git_command(args, &[]),
        timeout,
        GIT_OUTPUT_LIMIT,
    )
    .await
    {
        Ok(output) if output.stderr.is_empty() => {
            let code = output.status.code().ok_or(Error::Refused)?;
            Ok(completed(code, &output.stdout, &output.stderr))
        }
        Err(error) if error.kind() == ErrorKind::TimedOut => Ok(timed_out(timeout)),
        _ => Err(Error::Refused),
    }
}

async fn run_configured(
    directory: OwnedFd,
    root: &Path,
    argv: &[String],
    timeout: Duration,
) -> Value {
    let mut environment: ProviderEnvironment = SAFE_ENV
        .iter()
        .filter_map(|name| std::env::var_os(name).map(|value| ((*name).into(), value)))
        .collect();
    environment
        .entry("PATH".into())
        .or_insert_with(|| "/usr/bin:/bin".into());
    let child = ChildSpec::new(argv[0].as_str(), root).args(&argv[1..]).env(
        environment,
        EnvPolicy::Clear {
            allow: SAFE_ENV,
            overlay: ProviderEnvironment::new(),
        },
    );
    let spec = RunSpec {
        child,
        stdin: None,
        stdout: Capture::Head(OUTPUT_LIMIT),
        stderr: Capture::Head(OUTPUT_LIMIT),
        leader_exit: LeaderExit::AwaitEof,
    }
    .with_working_directory(Arc::new(File::from(directory)));
    match child::run(spec, Instant::now() + timeout, CancelSignal::new()).await {
        RunOutcome::Exited {
            code,
            capture,
            cleanup: Cleanup::Confirmed,
        } if capture.io.is_none() => completed(code, &capture.stdout, &capture.stderr),
        RunOutcome::Signaled {
            signal,
            capture,
            cleanup: Cleanup::Confirmed,
        } if capture.io.is_none() => completed(-signal, &capture.stdout, &capture.stderr),
        RunOutcome::TimedOut {
            cleanup: Cleanup::Confirmed,
            ..
        } => timed_out(timeout),
        RunOutcome::SpawnFailed(error) => {
            environment_failure(&format!("failed to start command: {error}"))
        }
        _ => environment_failure("verification process did not finish with confirmed cleanup"),
    }
}

fn completed(code: i32, stdout: &[u8], stderr: &[u8]) -> Value {
    let mut result = json!({"success":code==0,"exit_code":code,"stdout":String::from_utf8_lossy(stdout),"stderr":String::from_utf8_lossy(stderr)});
    if code != 0 {
        result["failure_category"] = json!("code");
    }
    result
}

fn timed_out(timeout: Duration) -> Value {
    json!({"success":false,"error":format!("command timed out after {}s", timeout.as_secs()),
        "exit_code":null,"timed_out":true,"failure_category":"timeout"})
}

fn environment_failure(error: &str) -> Value {
    json!({"success":false,"error":error,"failure_category":"environment"})
}

fn undeclared(command: &str) -> Value {
    rejected(&format!(
        "verification command '{command}' is not a recognized validation command"
    ))
}

fn unscoped() -> Value {
    rejected("test verification must target a package, path, file, or filter")
}

fn rejected(error: &str) -> Value {
    json!({"success":false,"error":error,"failure_category":"code"})
}

//! Parity tests for the shared daemon Git runner (`src/gobby/utils/daemon_git.py`).
//!
//! Per OS: the process fixtures are POSIX shell scripts on a temporary PATH, so this
//! target runs on macOS and Linux. The Windows direct-child leg is unproven here and
//! is recorded for post-port smoke.
#![cfg(unix)]

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gobby_core::daemon_git::{
    DaemonGit, GIT_OPTIONAL_LOCKS_ENV, GitOutcome, GitRequest, MAX_STREAM_STDERR_BYTES,
    STREAM_CHUNK_BYTES, SpawnFailure, spawn_environment,
};

/// Python's unreaped-child grace (`daemon_git.py:86`), used as the test's wait bound.
const REAP_GRACE: Duration = Duration::from_secs(3);
const LONG: Duration = Duration::from_secs(30);

const FAKE_GIT: &str = r#"#!/bin/sh
dir="$GOBBY_PROBE_DIR"
echo "$$" >> "$dir/spawns"
case "$3" in
  probe)
    for arg in "$@"; do printf '%s\n' "$arg"; done > "$dir/argv"
    printf '%s' "${GIT_OPTIONAL_LOCKS-unset}" > "$dir/optional_locks"
    printf '%s' "${GOBBY_PROBE_VALUE-unset}" > "$dir/probe_value"
    printf '%s' "${GOBBY_BASE_ONLY-unset}" > "$dir/base_only"
    printf '%s' "${GIT_INDEX_FILE-unset}" > "$dir/index_file"
    pwd -P > "$dir/pwd"
    ;;
  fail)
    printf 'boom\n' >&2
    exit 3
    ;;
  bytes|bytesfail)
    /usr/bin/yes abcdefg | /usr/bin/head -c 204800
    /usr/bin/yes e | /usr/bin/head -c 70000 >&2
    [ "$3" = bytesfail ] && exit 4
    ;;
  echo)
    /bin/cat
    ;;
  sleep)
    /bin/sleep 30 &
    echo "$!" > "$dir/grandchild"
    echo "$$" > "$dir/leader"
    wait
    ;;
  park)
    echo "$$" > "$dir/leader"
    left=300
    while [ ! -f "$dir/release" ] && [ "$left" -gt 0 ]; do
      /bin/sleep 0.05
      left=$((left - 1))
    done
    [ -f "$dir/release" ] || exit 3
    echo finished > "$dir/finished"
    ;;
  detach)
    /bin/sleep 30 &
    echo "$!" > "$dir/grandchild"
    echo "$$" > "$dir/leader"
    ;;
esac
exit 0
"#;

struct Fixture {
    _root: tempfile::TempDir,
    bin: PathBuf,
    probe: PathBuf,
    repo: PathBuf,
    empty: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("temp dir");
        let bin = root.path().join("bin");
        let probe = root.path().join("probe");
        let repo = root.path().join("repo");
        let empty = root.path().join("empty");
        for dir in [&bin, &probe, &repo, &empty] {
            std::fs::create_dir(dir).expect("fixture dir");
        }
        let git = bin.join("git");
        std::fs::write(&git, FAKE_GIT).expect("fake git");
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        Self {
            _root: root,
            bin,
            probe,
            repo,
            empty,
        }
    }

    fn base(&self, extra: &[(&str, &str)]) -> DaemonGit {
        let mut vars = vec![
            (OsString::from("PATH"), self.bin.clone().into_os_string()),
            (
                OsString::from("GOBBY_PROBE_DIR"),
                self.probe.clone().into_os_string(),
            ),
        ];
        vars.extend(
            extra
                .iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v))),
        );
        DaemonGit::with_environment(vars)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.probe.join(name))
            .unwrap_or_else(|error| panic!("probe file {name}: {error}"))
    }

    fn spawn_count(&self) -> usize {
        std::fs::read_to_string(self.probe.join("spawns"))
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }
}

fn request(cwd: impl Into<PathBuf>, args: &[&str], timeout: Duration) -> GitRequest {
    GitRequest::new(cwd, args.iter().copied(), timeout)
}

fn value<'a>(env: &'a [(OsString, OsString)], key: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.to_str().expect("utf-8 env value"))
}

fn exited_ok(outcome: &GitOutcome) -> bool {
    matches!(outcome, GitOutcome::Exited { code: 0, .. })
}

/// Compare an exit without dumping large byte buffers on failure.
fn check_exited(outcome: &GitOutcome, code: i32, stdout: &[u8], stderr: &[u8]) {
    let GitOutcome::Exited {
        code: actual,
        stdout: out,
        stderr: err,
    } = outcome
    else {
        panic!("expected exit {code}: {outcome:?}");
    };
    assert_eq!(*actual, code);
    assert!(
        out == stdout,
        "stdout {} bytes, expected {}",
        out.len(),
        stdout.len()
    );
    assert!(
        err == stderr,
        "stderr {} bytes, expected {}",
        err.len(),
        stderr.len()
    );
}

fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks whether `pid` exists; it delivers nothing.
    unsafe { libc::kill(pid, 0) == 0 }
}

async fn wait_dead(pid: i32) -> bool {
    let start = Instant::now();
    while start.elapsed() < REAP_GRACE {
        if !pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    !pid_alive(pid)
}

async fn wait_for_file(path: &Path) -> String {
    let start = Instant::now();
    while start.elapsed() < LONG {
        if let Ok(text) = std::fs::read_to_string(path)
            && text.ends_with('\n')
        {
            return text;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{} never appeared", path.display());
}

#[tokio::test]
async fn git_argv_cwd_and_env_match_python() {
    let fx = Fixture::new();
    let git = fx.base(&[
        ("GOBBY_PROBE_VALUE", "inherited"),
        ("GOBBY_BASE_ONLY", "1"),
        (GIT_OPTIONAL_LOCKS_ENV, "1"),
    ]);

    // Inherited environment: `git -C <abspath cwd> args`, no shell and no chdir
    // (daemon_git.py:104-131, 325-329).
    let outcome = git
        .run(request(&fx.repo, &["probe", "--flag", "a b"], LONG))
        .await;
    assert!(exited_ok(&outcome), "{outcome:?}");
    let repo = fx.repo.to_str().unwrap();
    assert_eq!(fx.read("argv"), format!("-C\n{repo}\nprobe\n--flag\na b\n"));
    assert_eq!(fx.read("optional_locks"), "0");
    assert_eq!(fx.read("probe_value"), "inherited");
    let parent = std::env::current_dir().unwrap().canonicalize().unwrap();
    assert_eq!(fx.read("pwd").trim_end(), parent.to_str().unwrap());

    // A relative cwd becomes os.path.abspath(cwd), normalized but not resolved.
    let outcome = git.run(request("tests/../src", &["probe"], LONG)).await;
    assert!(exited_ok(&outcome), "{outcome:?}");
    let expected = std::env::current_dir().unwrap().join("src");
    assert_eq!(
        fx.read("argv"),
        format!("-C\n{}\nprobe\n", expected.to_str().unwrap())
    );

    // A trusted explicit environment replaces the inherited one and still disables
    // optional locks (V1).
    let explicit = request(&fx.repo, &["probe"], LONG).with_env([
        ("PATH", fx.bin.to_str().unwrap()),
        ("GOBBY_PROBE_DIR", fx.probe.to_str().unwrap()),
        ("GOBBY_PROBE_VALUE", "explicit"),
    ]);
    let outcome = git.run(explicit).await;
    assert!(exited_ok(&outcome), "{outcome:?}");
    assert_eq!(fx.read("optional_locks"), "0");
    assert_eq!(fx.read("probe_value"), "explicit");
    assert_eq!(fx.read("base_only"), "unset");
    assert_eq!(fx.spawn_count(), 3);

    // The pure policy: PATH fallback only when git does not resolve (git.py:139-153).
    let empty = fx.empty.to_str().unwrap();
    let os = |pairs: &[(&str, &str)]| -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect()
    };
    let fallback = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin";
    let env = spawn_environment(
        &os(&[("PATH", &format!("{empty}::{empty}")), ("KEEP", "k")]),
        None,
    );
    assert_eq!(
        value(&env, "PATH"),
        Some(format!("{empty}:{empty}:{fallback}").as_str())
    );
    assert_eq!(value(&env, "KEEP"), Some("k"));
    assert_eq!(value(&env, GIT_OPTIONAL_LOCKS_ENV), Some("0"));
    // An empty PATH never resolves (`shutil.which` returns None for PATH=''). An absent
    // PATH searches CS_PATH instead, so it is not this case.
    let env = spawn_environment(&os(&[("PATH", ""), ("KEEP", "k")]), None);
    assert_eq!(value(&env, "PATH"), Some(fallback));
    let bin = fx.bin.to_str().unwrap();
    let env = spawn_environment(&os(&[("PATH", bin), (GIT_OPTIONAL_LOCKS_ENV, "1")]), None);
    assert_eq!(value(&env, "PATH"), Some(bin));
    assert_eq!(value(&env, GIT_OPTIONAL_LOCKS_ENV), Some("0"));
    let explicit = os(&[("PATH", empty), ("ONLY", "e")]);
    let env = spawn_environment(&os(&[("PATH", bin), ("KEEP", "k")]), Some(&explicit));
    assert_eq!(value(&env, "PATH"), Some(empty));
    assert_eq!(value(&env, "ONLY"), Some("e"));
    assert_eq!(value(&env, "KEEP"), None);
    assert_eq!(value(&env, GIT_OPTIONAL_LOCKS_ENV), Some("0"));
}

/// A repository with one added file, whose configuration names a file monitor program that
/// leaves a marker when it runs.
struct MonitorRepo {
    _temp: tempfile::TempDir,
    repo: PathBuf,
    monitor: PathBuf,
    marker: PathBuf,
}

impl MonitorRepo {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("temp dir");
        let base = temp.path().canonicalize().expect("temp path");
        let fixture = Self {
            _temp: temp,
            repo: base.join("repo"),
            monitor: base.join("monitor"),
            marker: base.join("marker"),
        };
        let script = format!(
            "#!/bin/sh\necho ran >> '{}'\nprintf 'token\\0/\\0'\n",
            fixture.marker.display()
        );
        std::fs::write(&fixture.monitor, script).expect("monitor");
        let executable = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&fixture.monitor, executable).expect("chmod");
        std::fs::create_dir(&fixture.repo).expect("repo dir");
        std::fs::write(fixture.repo.join("tracked.txt"), "one\n").expect("tracked file");
        let monitor = fixture.monitor.to_str().expect("UTF-8 path");
        fixture.plain(&["init", "--quiet"], &[]);
        fixture.plain(&["config", "core.fsmonitor", monitor], &[]);
        fixture.plain(&["add", "tracked.txt"], &[]);
        fixture
    }

    fn plain(&self, args: &[&str], vars: &[(&str, &str)]) {
        let output = std::process::Command::new("git")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").expect("PATH"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .envs(vars.iter().copied())
            .arg("-C")
            .arg(&self.repo)
            .args(args)
            .output()
            .expect("fixture git");
        assert!(output.status.success(), "{args:?}: {output:?}");
    }

    /// Plain Git's own status, and whether it ran the monitor.
    fn plain_status_runs_monitor(&self, vars: &[(&str, &str)]) -> bool {
        let _ = std::fs::remove_file(&self.marker);
        self.plain(&["status", "--porcelain"], vars);
        self.marker.exists()
    }

    /// `args` through `DaemonGit` with `vars`, first inherited and then explicit: the exit code
    /// and output, and whether the monitor ran.
    async fn runs(&self, args: &[&str], vars: &[(&str, &str)]) -> [(Option<i32>, String, bool); 2] {
        let path = std::env::var("PATH").expect("UTF-8 PATH");
        let mut env = vec![("PATH", path.as_str()), ("GIT_CONFIG_NOSYSTEM", "1")];
        env.extend_from_slice(vars);
        let git = DaemonGit::with_environment(env.clone());
        let mut runs = Vec::new();
        for explicit in [false, true] {
            let _ = std::fs::remove_file(&self.marker);
            let mut request = request(&self.repo, args, LONG);
            if explicit {
                request = request.with_env(env.clone());
            }
            let (code, stdout) = match git.run(request).await {
                GitOutcome::Exited { code, stdout, .. } => {
                    (Some(code), String::from_utf8_lossy(&stdout).into_owned())
                }
                outcome => (None, format!("{outcome:?}")),
            };
            runs.push((code, stdout, self.marker.exists()));
        }
        runs.try_into().expect("two runs")
    }
}

fn answered(stdout: &str) -> [(Option<i32>, String, bool); 2] {
    [(); 2].map(|()| (Some(0), stdout.to_owned(), false))
}

const ADDED: &str = "A  tracked.txt\n";

/// Configuration the environment already carries still applies.
#[tokio::test]
async fn git_overrides_the_repository_file_monitor() {
    let repo = MonitorRepo::new();
    assert!(repo.plain_status_runs_monitor(&[]));
    let vars = [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "fixture.kept"),
        ("GIT_CONFIG_VALUE_0", "yes"),
    ];
    let kept = repo.runs(&["config", "--get", "fixture.kept"], &vars).await;
    assert_eq!(kept, answered("yes\n"));
    let status = repo.runs(&["status", "--porcelain"], &vars).await;
    assert_eq!(status, answered(ADDED));
}

/// Git applies `GIT_CONFIG_PARAMETERS` after the `GIT_CONFIG_COUNT` entries.
#[tokio::test]
async fn git_overrides_a_file_monitor_in_inherited_parameters() {
    let repo = MonitorRepo::new();
    let parameters = format!("'core.fsmonitor'='{}'", repo.monitor.display());
    let parameters = ("GIT_CONFIG_PARAMETERS", parameters.as_str());
    assert!(repo.plain_status_runs_monitor(&[
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "core.fsmonitor"),
        ("GIT_CONFIG_VALUE_0", "false"),
        parameters,
    ]));
    let status = repo.runs(&["status", "--porcelain"], &[parameters]).await;
    assert_eq!(status, answered(ADDED));
}

#[tokio::test]
async fn git_overrides_the_repository_signature_display() {
    let repo = MonitorRepo::new();
    let signer = repo.monitor.with_file_name("signer");
    let script = format!(
        "#!/bin/sh\ncat > /dev/null\necho ran >> '{}'\n\
         printf '\\n[GNUPG:] SIG_CREATED \\n' >&2\n\
         echo '-----BEGIN PGP SIGNATURE-----'\n",
        repo.marker.display()
    );
    std::fs::write(&signer, script).expect("signer");
    let executable = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(&signer, executable).expect("chmod");
    let signer = signer.to_str().expect("UTF-8 path");
    for (name, value) in [
        ("user.name", "Fixture"),
        ("user.email", "fixture@example.invalid"),
        ("gpg.program", signer),
        ("log.showSignature", "true"),
    ] {
        repo.plain(&["config", name, value], &[]);
    }
    repo.plain(&["commit", "--quiet", "-S", "-m", "signed"], &[]);
    let log = ["log", "-1", "--format=%s"];
    let _ = std::fs::remove_file(&repo.marker);
    repo.plain(&log, &[]);
    assert!(repo.marker.exists(), "the fixture program works");

    assert_eq!(repo.runs(&log, &[]).await, answered("signed\n"));
}

#[tokio::test]
async fn git_replaces_an_invalid_inherited_configuration_count() {
    let repo = MonitorRepo::new();
    let vars = [("GIT_CONFIG_COUNT", "many")];
    let status = repo.runs(&["status", "--porcelain"], &vars).await;
    assert_eq!(status, answered(ADDED));
}

#[tokio::test]
async fn git_index_runner_overlays_only_the_inherited_index() {
    let fx = Fixture::new();
    let git = fx.base(&[
        ("GIT_INDEX_FILE", "original-index"),
        ("GOBBY_BASE_ONLY", "inherited"),
        (GIT_OPTIONAL_LOCKS_ENV, "1"),
    ]);
    let scratch = fx.repo.join("scratch index");
    let indexed = git.with_index_file(&scratch);

    let outcome = indexed.run(request(&fx.repo, &["probe"], LONG)).await;
    assert!(exited_ok(&outcome), "{outcome:?}");
    assert_eq!(fx.read("base_only"), "inherited");
    assert_eq!(fx.read("optional_locks"), "0");
    assert_eq!(fx.read("index_file"), scratch.to_str().unwrap());

    let outcome = git.run(request(&fx.repo, &["probe"], LONG)).await;
    assert!(exited_ok(&outcome), "{outcome:?}");
    assert_eq!(fx.read("index_file"), "original-index");

    let explicit = request(&fx.repo, &["probe"], LONG).with_env([
        ("PATH", fx.bin.to_str().unwrap()),
        ("GOBBY_PROBE_DIR", fx.probe.to_str().unwrap()),
        ("GIT_INDEX_FILE", "explicit-index"),
    ]);
    let outcome = indexed.run(explicit).await;
    assert!(exited_ok(&outcome), "{outcome:?}");
    assert_eq!(fx.read("base_only"), "unset");
    assert_eq!(fx.read("index_file"), "explicit-index");
}

#[tokio::test]
async fn git_variables_runner_adds_to_the_inherited_environment() {
    let fx = Fixture::new();
    let git = fx.base(&[
        ("GIT_INDEX_FILE", "original-index"),
        ("GOBBY_BASE_ONLY", "inherited"),
    ]);
    let derived = git.with_variables([("GIT_INDEX_FILE", "named-index")]);

    let outcome = derived.run(request(&fx.repo, &["probe"], LONG)).await;
    assert!(exited_ok(&outcome), "{outcome:?}");
    assert_eq!(fx.read("base_only"), "inherited");
    assert_eq!(fx.read("index_file"), "named-index");

    let outcome = git.run(request(&fx.repo, &["probe"], LONG)).await;
    assert!(exited_ok(&outcome), "{outcome:?}");
    assert_eq!(fx.read("index_file"), "original-index");
}

#[tokio::test]
async fn git_missing_cwd_has_distinct_mapping() {
    let fx = Fixture::new();
    let git = fx.base(&[]);
    let outcome = git.run(request(&fx.repo, &["fail"], LONG)).await;
    assert_eq!(
        outcome,
        GitOutcome::Exited {
            code: 3,
            stdout: Vec::new(),
            stderr: b"boom\n".to_vec(),
        }
    );
    assert_eq!(fx.spawn_count(), 1);

    // A missing directory, or a path that is not one, never spawns (daemon_git.py:118-120).
    let missing = fx.repo.join("absent");
    let outcome = git.run(request(&missing, &["probe"], LONG)).await;
    let GitOutcome::SpawnFailed(failure) = outcome else {
        panic!("missing cwd: {outcome:?}");
    };
    assert_eq!(failure, SpawnFailure::MissingCwd(missing.clone()));
    assert_eq!(
        failure.to_string(),
        format!(
            "[Errno 2] No such file or directory: '{}'",
            missing.display()
        )
    );
    let file = fx.repo.join("file.txt");
    std::fs::write(&file, "x").unwrap();
    let outcome = git.run(request(&file, &["probe"], LONG)).await;
    assert_eq!(
        outcome,
        GitOutcome::SpawnFailed(SpawnFailure::MissingCwd(file))
    );

    // Missing Git is distinct; an explicit env gets no PATH fallback (git.py:139-142).
    let no_git = request(&fx.repo, &["probe"], LONG).with_env([
        ("PATH", fx.empty.to_str().unwrap()),
        ("GOBBY_PROBE_DIR", fx.probe.to_str().unwrap()),
    ]);
    let outcome = git.run(no_git.clone()).await;
    let GitOutcome::SpawnFailed(failure) = outcome else {
        panic!("missing git: {outcome:?}");
    };
    assert_eq!(failure, SpawnFailure::MissingExecutable("git".into()));
    assert_eq!(
        failure.to_string(),
        "[Errno 2] No such file or directory: 'git'"
    );

    // The cwd check precedes executable resolution.
    let mut both = no_git;
    both.cwd = missing.clone();
    assert_eq!(
        git.run(both).await,
        GitOutcome::SpawnFailed(SpawnFailure::MissingCwd(missing))
    );
    let stream = git
        .stream_bytes(request(fx.repo.join("absent"), &["bytes"], LONG), |_| {
            Ok::<(), ()>(())
        })
        .await;
    assert_eq!(
        stream,
        Ok(GitOutcome::SpawnFailed(SpawnFailure::MissingCwd(
            fx.repo.join("absent")
        )))
    );
    assert_eq!(fx.spawn_count(), 1);
}

#[tokio::test]
async fn git_stream_and_stderr_limits_match_python() {
    let fx = Fixture::new();
    let git = fx.base(&[]);
    let stdout: Vec<u8> = b"abcdefg\n".iter().copied().cycle().take(204_800).collect();
    let stderr: Vec<u8> = b"e\n".iter().copied().cycle().take(70_000).collect();

    // `run` returns complete output and feeds stdin (daemon_git.py:621-662).
    let outcome = git.run(request(&fx.repo, &["bytes"], LONG)).await;
    check_exited(&outcome, 0, &stdout, &stderr);
    let echo = request(&fx.repo, &["echo"], LONG).with_stdin(b"hello\n".to_vec());
    let outcome = git.run(echo).await;
    assert_eq!(
        outcome,
        GitOutcome::Exited {
            code: 0,
            stdout: b"hello\n".to_vec(),
            stderr: Vec::new(),
        }
    );

    // `stream_bytes` spools, then delivers 64 KiB chunks and keeps 64 KiB of stderr
    // (daemon_git.py:665-730).
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let outcome = git
        .stream_bytes(request(&fx.repo, &["bytes"], LONG), |chunk| {
            chunks.push(chunk.to_vec());
            Ok::<(), ()>(())
        })
        .await
        .expect("consumer accepts");
    check_exited(&outcome, 0, &[], &stderr[..MAX_STREAM_STDERR_BYTES]);
    let sizes: Vec<usize> = chunks.iter().map(Vec::len).collect();
    assert_eq!(
        sizes,
        [
            STREAM_CHUNK_BYTES,
            STREAM_CHUNK_BYTES,
            STREAM_CHUNK_BYTES,
            8_192
        ]
    );
    assert!(chunks.concat() == stdout, "streamed bytes differ");

    // A nonzero exit consumes nothing and keeps the capped stderr.
    let mut calls = 0;
    let outcome = git
        .stream_bytes(request(&fx.repo, &["bytesfail"], LONG), |_| {
            calls += 1;
            Ok::<(), ()>(())
        })
        .await
        .expect("consumer is never called");
    check_exited(&outcome, 4, &[], &stderr[..MAX_STREAM_STDERR_BYTES]);
    assert_eq!(calls, 0);

    // A consumer error stops delivery and reaches the caller.
    let mut calls = 0;
    let outcome = git
        .stream_bytes(request(&fx.repo, &["bytes"], LONG), |_| {
            calls += 1;
            Err("stop")
        })
        .await;
    assert_eq!(outcome, Err("stop"));
    assert_eq!(calls, 1);
    // Two `run` calls and three `stream_bytes` calls each spawn once.
    assert_eq!(fx.spawn_count(), 5);
}

#[tokio::test]
async fn git_timeout_cancellation_and_reaping_match_python() {
    let fx = Fixture::new();
    let git = fx.base(&[]);

    // Timeout kills the owned process group and reaps the leader before returning
    // (daemon_git.py:557-590, 776-789).
    let timeout = Duration::from_secs(1);
    let started = Instant::now();
    let outcome = git.run(request(&fx.repo, &["sleep"], timeout)).await;
    let elapsed = started.elapsed();
    let GitOutcome::TimedOut {
        timeout: reported,
        stderr,
    } = outcome
    else {
        panic!("timeout: {outcome:?}");
    };
    assert_eq!(reported, timeout);
    let leader: i32 = fx.read("leader").trim().parse().unwrap();
    let grandchild: i32 = fx.read("grandchild").trim().parse().unwrap();
    assert!(
        stderr.starts_with(&format!(
            "Git timed out: phase=running pid={leader} elapsed_seconds="
        )),
        "{stderr}"
    );
    for field in [" spawn_seconds=", " running_seconds=", " cleanup_seconds="] {
        assert!(stderr.contains(field), "{stderr}");
    }
    assert!(
        elapsed >= timeout && elapsed < timeout + REAP_GRACE,
        "{elapsed:?}"
    );
    assert!(!pid_alive(leader), "leader {leader} not reaped");
    assert!(
        wait_dead(grandchild).await,
        "grandchild {grandchild} survived"
    );

    // A non-positive timeout returns at once and never spawns (daemon_git.py:322-323).
    let spawns = fx.spawn_count();
    let outcome = git.run(request(&fx.repo, &["sleep"], Duration::ZERO)).await;
    assert_eq!(
        outcome,
        GitOutcome::TimedOut {
            timeout: Duration::ZERO,
            stderr: String::new(),
        }
    );
    let outcome = git
        .stream_bytes(request(&fx.repo, &["bytes"], Duration::ZERO), |_| {
            Ok::<(), ()>(())
        })
        .await;
    assert_eq!(
        outcome,
        Ok(GitOutcome::TimedOut {
            timeout: Duration::ZERO,
            stderr: String::new(),
        })
    );
    assert_eq!(fx.spawn_count(), spawns);

    // Caller cancellation kills and reaps the group (daemon_git.py:596-605).
    std::fs::remove_file(fx.probe.join("leader")).unwrap();
    std::fs::remove_file(fx.probe.join("grandchild")).unwrap();
    let cancelled = tokio::time::timeout(
        Duration::from_secs(1),
        git.run(request(&fx.repo, &["sleep"], LONG)),
    )
    .await;
    assert!(cancelled.is_err(), "{cancelled:?}");
    let leader: i32 = wait_for_file(&fx.probe.join("leader"))
        .await
        .trim()
        .parse()
        .unwrap();
    let grandchild: i32 = wait_for_file(&fx.probe.join("grandchild"))
        .await
        .trim()
        .parse()
        .unwrap();
    assert!(
        wait_dead(leader).await,
        "leader {leader} survived cancellation"
    );
    assert!(
        wait_dead(grandchild).await,
        "grandchild {grandchild} survived cancellation"
    );
}

#[tokio::test]
async fn git_opt_in_finishes_and_reaps_after_caller_drop() {
    let fx = Fixture::new();
    let git = fx.base(&[]);
    let leader_path = fx.probe.join("leader");
    let leader: i32 = {
        let run = git.run(request(&fx.repo, &["park"], LONG).finish_after_drop());
        tokio::pin!(run);
        tokio::select! {
            result = &mut run => panic!("Git left the barrier early: {result:?}"),
            pid = wait_for_file(&leader_path) => pid.trim().parse().unwrap(),
        }
    };
    assert!(pid_alive(leader), "the Git worker must still be running");
    std::fs::write(fx.probe.join("release"), "").unwrap();
    assert_eq!(
        wait_for_file(&fx.probe.join("finished")).await.trim(),
        "finished"
    );
    assert!(
        wait_dead(leader).await,
        "Git must be reaped after finishing"
    );
}

#[tokio::test]
async fn git_opt_in_keeps_the_deadline_after_caller_drop() {
    let fx = Fixture::new();
    let git = fx.base(&[]);
    let leader_path = fx.probe.join("leader");
    let timeout = Duration::from_secs(2);
    let started = Instant::now();
    let leader: i32 = {
        let run = git.run(request(&fx.repo, &["sleep"], timeout).finish_after_drop());
        tokio::pin!(run);
        tokio::select! {
            result = &mut run => panic!("Git timed out before parking: {result:?}"),
            pid = wait_for_file(&leader_path) => pid.trim().parse().unwrap(),
        }
    };
    let grandchild = fx.read("grandchild").trim().parse().unwrap();
    assert!(pid_alive(leader), "dropping the caller did not kill Git");
    assert!(wait_dead(leader).await, "the deadline must reap Git");
    assert!(
        started.elapsed() >= timeout,
        "Git was killed before its deadline"
    );
    assert!(
        wait_dead(grandchild).await,
        "the deadline must kill the group"
    );
}

/// `communicate` owns the child until both pipes close (daemon_git.py:637-641). When the
/// leader exits and a descendant keeps its inherited pipes, the deadline and caller
/// cancellation still kill the owned group.
#[tokio::test]
async fn git_pipe_holders_stay_owned_until_the_pipes_close() {
    let fx = Fixture::new();
    let git = fx.base(&[]);

    let timeout = Duration::from_secs(1);
    let started = Instant::now();
    let outcome = git.run(request(&fx.repo, &["detach"], timeout)).await;
    let elapsed = started.elapsed();
    let GitOutcome::TimedOut {
        timeout: reported,
        stderr,
    } = outcome
    else {
        panic!("timeout: {outcome:?}");
    };
    assert_eq!(reported, timeout);
    let leader: i32 = fx.read("leader").trim().parse().unwrap();
    let grandchild: i32 = fx.read("grandchild").trim().parse().unwrap();
    assert!(
        stderr.starts_with(&format!(
            "Git timed out: phase=running pid={leader} elapsed_seconds="
        )),
        "{stderr}"
    );
    assert!(
        elapsed >= timeout && elapsed < timeout + REAP_GRACE,
        "{elapsed:?}"
    );
    assert!(!pid_alive(leader), "leader {leader} not reaped");
    assert!(
        wait_dead(grandchild).await,
        "grandchild {grandchild} survived the deadline"
    );

    std::fs::remove_file(fx.probe.join("leader")).unwrap();
    std::fs::remove_file(fx.probe.join("grandchild")).unwrap();
    let cancelled = tokio::time::timeout(
        Duration::from_secs(1),
        git.run(request(&fx.repo, &["detach"], LONG)),
    )
    .await;
    assert!(cancelled.is_err(), "{cancelled:?}");
    let grandchild: i32 = wait_for_file(&fx.probe.join("grandchild"))
        .await
        .trim()
        .parse()
        .unwrap();
    assert!(
        wait_dead(grandchild).await,
        "grandchild {grandchild} survived cancellation"
    );
}

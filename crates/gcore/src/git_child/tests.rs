use super::{
    CLONE_ENV_ALLOW, GitChildError, GitExit, GitHubRepository, clone_github, github_clone_command,
    is_git_variable, run_git,
};
#[cfg(unix)]
use super::{run_git_in_c_locale, run_git_with_protocols};
use crate::child::{EnvPolicy, ProviderEnvironment, compose_env};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const GIT_TIMEOUT: Duration = Duration::from_secs(10);

#[test]
fn scrub_removes_every_git_variable() {
    let names = ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GITX", "PATH"].map(OsString::from);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;

        let invalid_git_name = OsString::from_vec(b"GIT_\xff".to_vec());
        let invalid_other_name = OsString::from_vec(b"OTHER_\xff".to_vec());
        assert!(is_git_variable(&invalid_git_name, false));
        assert!(!is_git_variable(&invalid_other_name, false));
    }

    let kept: Vec<_> = names
        .iter()
        .filter(|name| !is_git_variable(name, false))
        .map(OsString::as_os_str)
        .collect();
    assert_eq!(kept, [OsStr::new("GITX"), OsStr::new("PATH")]);
    assert!(!is_git_variable(OsStr::new("git_dir"), false));
    assert!(is_git_variable(OsStr::new("git_dir"), true));
}

#[test]
fn runs_in_root_with_binary_stdin_and_stdout() -> anyhow::Result<()> {
    let repo = init_repo()?;
    let root = repo.path().canonicalize()?;
    let bytes = b"binary\0blob\xff\n";
    fs::write(root.join("payload.bin"), bytes)?;
    let expected_hash = fixture_git(&root, &["hash-object", "--", "payload.bin"])?;
    let expected_top = fixture_git(&root, &["rev-parse", "--show-toplevel"])?;
    let actual_hash = run_git(
        &root,
        &["hash-object", "-w", "--stdin"].map(OsString::from),
        Some(bytes),
        GIT_TIMEOUT,
    );
    assert_eq!(
        actual_hash
            .as_ref()
            .map(|output| (output.status, output.stdout.as_slice())),
        Ok((GitExit::Code(0), expected_hash.as_slice())),
        "binary stdin must produce the same stored blob as hashing the fixture file",
    );

    let oid = OsString::from(std::str::from_utf8(&expected_hash)?.trim());
    let raw = run_git(
        &root,
        &[OsString::from("cat-file"), OsString::from("-p"), oid],
        None,
        GIT_TIMEOUT,
    );
    assert_eq!(
        raw.as_ref()
            .map(|output| (output.status, output.stdout.as_slice())),
        Ok((GitExit::Code(0), bytes.as_slice())),
        "cat-file stdout must preserve NUL and non-UTF-8 bytes",
    );

    let top = run_git(
        &root,
        &["rev-parse", "--show-toplevel"].map(OsString::from),
        None,
        GIT_TIMEOUT,
    );
    assert_eq!(
        top.as_ref()
            .map(|output| (output.status, output.stdout.as_slice())),
        Ok((GitExit::Code(0), expected_top.as_slice())),
        "Git must select the canonical temporary checkout",
    );
    Ok(())
}

#[test]
fn nonzero_exit_is_a_completed_result() -> anyhow::Result<()> {
    let repo = init_repo()?;
    let result = run_git(
        repo.path(),
        &["rev-parse", "--verify", "--quiet", "refs/heads/missing"].map(OsString::from),
        None,
        GIT_TIMEOUT,
    );
    assert_eq!(result.map(|output| output.status), Ok(GitExit::Code(1)));
    Ok(())
}

#[cfg(unix)]
#[test]
fn timeout_kills_and_reaps_the_leader() -> anyhow::Result<()> {
    let repo = init_repo()?;
    let leader_pid = repo.path().join("git-leader.pid");
    let args = [
        "-c",
        "alias.wait-for-test=!printf '%s\\n' \"$PPID\" >git-leader.pid; exec sleep 5",
        "wait-for-test",
    ]
    .map(OsString::from);
    let result = run_git(repo.path(), &args, None, Duration::from_secs(2));

    assert_eq!(result, Err(GitChildError::TimedOut));
    let pid = read_recorded_pid(&leader_pid).ok_or_else(|| anyhow::anyhow!("missing Git PID"))?;
    assert!(pid > 0);
    // SAFETY: Signal 0 queries the exact positive PID without delivering a signal.
    let status = unsafe { libc::kill(pid, 0) };
    let error = std::io::Error::last_os_error();
    assert_eq!(status, -1, "the direct Git child must be gone");
    assert_eq!(
        error.raw_os_error(),
        Some(libc::ESRCH),
        "the leader must be reaped"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn timeout_reaps_the_whole_git_tree() -> anyhow::Result<()> {
    use std::thread;
    use std::time::Instant;

    // Git runs the alias shell, and the shell's inner `sh` (exec'd into sleep) is a
    // grandchild of Git. `; true` stops the alias shell from exec-ing the inner shell
    // as its last command, which would make the descendant the direct child itself.
    // The alias shell first points its own streams at /dev/null, so neither it nor the
    // descendant holds a pipe the runner reads, and only the timeout, never a pipe left
    // open, decides when `run_git` returns.
    // The 5s timeout leaves the pid file ~4s to appear, far beyond a shell start.
    // The test never signals the descendant: on a failing run the bounded sleep exits
    // by itself within 25s.
    const TREE_TIMEOUT: Duration = Duration::from_secs(5);
    const PID_READY: Duration = Duration::from_secs(4);
    const GONE: Duration = Duration::from_secs(2);

    let repo = init_repo()?;
    let pid_file = repo.path().join("descendant.pid");
    let args = [
        "-c",
        "alias.tree-test=!exec </dev/null >/dev/null 2>&1; sh -c 'echo $$ > descendant.pid; exec sleep 25'; true",
        "tree-test",
    ]
    .map(OsString::from);
    let root = repo.path().to_path_buf();
    let runner = thread::spawn(move || run_git(&root, &args, None, TREE_TIMEOUT));

    let ready_deadline = Instant::now() + PID_READY;
    let pid = loop {
        if let Some(pid) = read_recorded_pid(&pid_file) {
            break pid;
        }
        anyhow::ensure!(
            Instant::now() < ready_deadline,
            "the descendant must record its pid before the timeout fires",
        );
        thread::sleep(Duration::from_millis(10));
    };

    let result = runner
        .join()
        .map_err(|_| anyhow::anyhow!("run_git thread panicked"))?;
    assert_eq!(result, Err(GitChildError::TimedOut));

    let gone_deadline = Instant::now() + GONE;
    while process_alive(pid) && Instant::now() < gone_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !process_alive(pid),
        "descendant {pid} of the timed-out Git command is still alive",
    );
    Ok(())
}

#[cfg(unix)]
fn read_recorded_pid(path: &Path) -> Option<i32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Whether `pid` exists and is not a zombie.
#[cfg(unix)]
fn process_alive(pid: i32) -> bool {
    // SAFETY: Signal 0 queries the exact PID without delivering a signal.
    let exists = unsafe { libc::kill(pid, 0) == 0 };
    let zombie = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|out| {
            String::from_utf8_lossy(&out.stdout)
                .trim_start()
                .starts_with('Z')
        });
    exists && !zombie
}

#[test]
fn github_repository_accepts_only_origin_safe_names_and_references() {
    let accepted = GitHubRepository::new("example", "skills.v2", Some("release/stable"));
    assert_eq!(
        accepted.as_ref().map(|repository| (
            repository.owner(),
            repository.repository(),
            repository.reference()
        )),
        Some(("example", "skills.v2", Some("release/stable")))
    );
    for (owner, repository, reference) in [
        ("", "skills", None),
        ("..", "skills", None),
        ("example", ".", None),
        ("exa mple", "skills", None),
        ("example@host", "skills", None),
        ("example", "skills/extra", None),
        ("example", "skills", Some("")),
        ("example", "skills", Some("--upload-pack=marker")),
        ("example", "skills", Some("main..marker")),
        ("example", "skills", Some("main;marker")),
    ] {
        assert_eq!(GitHubRepository::new(owner, repository, reference), None);
    }
}

#[test]
fn github_clone_refuses_unconfined_destination_before_launch() {
    let Some(repository) = GitHubRepository::new("example", "skills", None) else {
        panic!("fixture repository must validate");
    };
    for (stage, destination) in [
        (
            Path::new("relative-stage"),
            Path::new("relative-stage/checkout"),
        ),
        (
            Path::new("/stage-marker"),
            Path::new("/other-marker/checkout"),
        ),
        (
            Path::new("/stage-marker"),
            Path::new("/stage-marker/nested/checkout"),
        ),
    ] {
        assert_eq!(
            clone_github(&repository, stage, destination, GIT_TIMEOUT),
            Err(GitChildError::SpawnFailed)
        );
    }
}

#[cfg(unix)]
#[test]
fn github_clone_policy_pins_isolated_profile_without_launch() {
    let Some(repository) = GitHubRepository::new("example", "skills", Some("stable")) else {
        panic!("fixture repository must validate");
    };
    let stage = Path::new("/stage-parent-marker/stage-marker");
    let (args, overlay) = github_clone_command(&repository, stage, &stage.join("checkout"));
    let expected: Vec<OsString> = [
        "-c",
        "credential.helper=",
        "-c",
        "core.askPass=",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "http.proxy=",
        "-c",
        "http.followRedirects=false",
        "-c",
        "http.sslVerify=true",
        "-c",
        "protocol.allow=never",
        "-c",
        "protocol.https.allow=always",
        "-c",
        "gc.auto=0",
        "-c",
        "maintenance.auto=false",
        "clone",
        "--quiet",
        "--no-tags",
        "--single-branch",
        "--depth=1",
        "--no-recurse-submodules",
        "--template=",
        "--branch=stable",
        "--",
        "https://github.com/example/skills.git",
        "/stage-parent-marker/stage-marker/checkout",
    ]
    .map(OsString::from)
    .to_vec();
    assert_eq!(args, expected);

    let ambient: ProviderEnvironment = [
        ("PATH", "/path-marker"),
        ("HOME", "/home-marker"),
        ("XDG_CONFIG_HOME", "/xdg-marker"),
        (
            "GIT_CONFIG_PARAMETERS",
            "'url.marker.insteadOf'='https://github.com/'",
        ),
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_SSL_NO_VERIFY", "1"),
        ("GIT_ASKPASS", "/askpass-marker"),
        ("SSH_ASKPASS", "/askpass-marker"),
        ("HTTPS_PROXY", "http://proxy-marker"),
        ("https_proxy", "http://proxy-marker"),
        ("ALL_PROXY", "http://proxy-marker"),
        ("NO_PROXY", "marker"),
        ("SSL_CERT_FILE", "/ca-marker"),
        ("CURL_CA_BUNDLE", "/ca-marker"),
        ("GITHUB_TOKEN", "token-marker"),
    ]
    .into_iter()
    .map(|(name, value)| (OsString::from(name), OsString::from(value)))
    .collect();
    let child = compose_env(
        &ambient,
        &EnvPolicy::Clear {
            allow: CLONE_ENV_ALLOW,
            overlay,
        },
    );
    let expected: ProviderEnvironment = [
        ("PATH", "/path-marker"),
        ("HOME", "/stage-parent-marker/stage-marker"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_SYSTEM", "/dev/null"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CEILING_DIRECTORIES", "/stage-parent-marker"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_ASKPASS", ""),
        ("GCM_INTERACTIVE", "never"),
    ]
    .into_iter()
    .map(|(name, value)| (OsString::from(name), OsString::from(value)))
    .collect();
    assert_eq!(child, expected);
}

#[cfg(unix)]
fn write_program(path: &Path, body: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::write(path, format!("#!/bin/sh\n{body}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// A repository with one commit, and a marker file outside it that its programs append to.
#[cfg(unix)]
struct ProgramRepo {
    _temp: tempfile::TempDir,
    root: std::path::PathBuf,
    programs: std::path::PathBuf,
    marker: std::path::PathBuf,
}

#[cfg(unix)]
impl ProgramRepo {
    fn new() -> anyhow::Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let repo = Self {
            root: base.join("repo"),
            programs: base.join("programs"),
            marker: base.join("marker"),
            _temp: temp,
        };
        fs::create_dir(&repo.root)?;
        fs::create_dir(&repo.programs)?;
        let programs = repo.programs.to_string_lossy().into_owned();
        for args in [
            &["init", "--quiet", "-b", "main"][..],
            &["config", "user.name", "Fixture"],
            &["config", "user.email", "fixture@example.invalid"],
            &["config", "commit.gpgSign", "false"],
            &["config", "core.hooksPath", &programs],
        ] {
            fixture_git(&repo.root, args)?;
        }
        repo.commit("tracked.txt", "one\n")?;
        Ok(repo)
    }

    fn commit(&self, name: &str, text: &str) -> anyhow::Result<()> {
        fs::write(self.root.join(name), text)?;
        fixture_git(&self.root, &["add", name])?;
        fixture_git(&self.root, &["commit", "--quiet", "-m", name])?;
        Ok(())
    }

    /// Writes a program that records each run, then runs `body`.
    fn program(&self, name: &str, body: &str) -> anyhow::Result<String> {
        let path = self.programs.join(name);
        let marker = self.marker.display();
        write_program(&path, &format!("echo {name} >> '{marker}'\n{body}"))?;
        Ok(path.to_string_lossy().into_owned())
    }

    /// The programs that ran since the last call.
    fn take_runs(&self) -> anyhow::Result<String> {
        let runs = match fs::read_to_string(&self.marker) {
            Ok(runs) => runs,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error.into()),
        };
        fs::write(&self.marker, "")?;
        Ok(runs)
    }

    /// Makes the index's stat data for the tracked file stale without a content change.
    fn age_tracked_file(&self, seconds: u64) -> anyhow::Result<()> {
        let time = std::time::UNIX_EPOCH + Duration::from_secs(seconds);
        fs::File::options()
            .write(true)
            .open(self.root.join("tracked.txt"))?
            .set_modified(time)?;
        Ok(())
    }

    fn run(&self, args: &[&str]) -> anyhow::Result<super::GitOutput> {
        let args: Vec<_> = args.iter().map(OsString::from).collect();
        let output = run_git(&self.root, &args, None, GIT_TIMEOUT)?;
        anyhow::ensure!(output.status == GitExit::Code(0), "{output:?}");
        Ok(output)
    }
}

#[cfg(unix)]
#[test]
fn run_git_overrides_the_repository_file_monitor() -> anyhow::Result<()> {
    for scope in ["--local", "--worktree"] {
        let repo = ProgramRepo::new()?;
        let monitor = repo.program("monitor", r"printf 'token\0/\0'")?;
        fixture_git(&repo.root, &["config", "extensions.worktreeConfig", "true"])?;
        fixture_git(&repo.root, &["config", scope, "core.fsmonitor", &monitor])?;
        fs::write(repo.root.join("tracked.txt"), "two\n")?;

        fixture_git(&repo.root, &["status", "--porcelain"])?;
        assert_ne!(repo.take_runs()?, "", "{scope}: the fixture program works");

        let output = repo.run(&["status", "--porcelain"])?;
        assert_eq!(output.stdout, b" M tracked.txt\n", "{scope}");
        assert_eq!(repo.take_runs()?, "", "{scope}");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn run_git_overrides_the_repository_signature_display() -> anyhow::Result<()> {
    let repo = ProgramRepo::new()?;
    let signer = repo.program(
        "signer",
        "cat > /dev/null\nprintf '\\n[GNUPG:] SIG_CREATED \\n' >&2\n\
         echo '-----BEGIN PGP SIGNATURE-----'",
    )?;
    fixture_git(&repo.root, &["config", "gpg.program", &signer])?;
    fixture_git(&repo.root, &["config", "log.showSignature", "true"])?;
    let commit = ["commit", "--quiet", "--allow-empty", "-S", "-m", "signed"];
    fixture_git(&repo.root, &commit)?;

    for args in [
        ["log", "-1", "--format=%s"],
        ["show", "--no-patch", "--format=%s"],
    ] {
        repo.take_runs()?;
        fixture_git(&repo.root, &args)?;
        assert_ne!(repo.take_runs()?, "", "{args:?}: the fixture program works");

        let output = repo.run(&args)?;
        assert_eq!(output.stdout, b"signed\n", "{args:?}");
        assert_eq!(repo.take_runs()?, "", "{args:?}");
    }
    Ok(())
}

/// The runners that set a variable of their own keep it.
#[cfg(unix)]
#[test]
fn every_git_runner_overrides_the_repository_file_monitor() -> anyhow::Result<()> {
    let repo = ProgramRepo::new()?;
    let monitor = repo.program("monitor", r"printf 'token\0/\0'")?;
    fixture_git(&repo.root, &["config", "core.fsmonitor", &monitor])?;
    fixture_git(
        &repo.root,
        &[
            "config",
            "alias.variables",
            "!echo \"$LC_ALL.$GIT_ALLOW_PROTOCOL\"",
        ],
    )?;
    let status = ["status", "--porcelain"].map(OsString::from);
    let variables = [OsString::from("variables")];
    fixture_git(&repo.root, &["status", "--porcelain"])?;
    assert_ne!(repo.take_runs()?, "", "the fixture program works");

    let locale = run_git_in_c_locale(&repo.root, &variables, GIT_TIMEOUT)?;
    assert!(locale.stdout.starts_with(b"C."), "{locale:?}");
    let protocols = run_git_with_protocols(&repo.root, &variables, GIT_TIMEOUT, "https")?;
    assert!(protocols.stdout.ends_with(b".https\n"), "{protocols:?}");

    repo.take_runs()?;
    run_git_in_c_locale(&repo.root, &status, GIT_TIMEOUT)?;
    let locale = repo.take_runs()?;
    run_git_with_protocols(&repo.root, &status, GIT_TIMEOUT, "https")?;
    assert_eq!([locale, repo.take_runs()?], ["", ""]);
    Ok(())
}

#[cfg(unix)]
#[test]
fn run_git_overrides_a_submodules_file_monitor() -> anyhow::Result<()> {
    let repo = ProgramRepo::new()?;
    let sub = repo.root.join("sub");
    fs::create_dir(&sub)?;
    fixture_git(&sub, &["init", "--quiet", "-b", "main"])?;
    for (name, value) in [
        ("user.name", "Fixture"),
        ("user.email", "fixture@example.invalid"),
        ("commit.gpgSign", "false"),
    ] {
        fixture_git(&sub, &["config", name, value])?;
    }
    fs::write(sub.join("inner.txt"), "one\n")?;
    fixture_git(&sub, &["add", "inner.txt"])?;
    fixture_git(&sub, &["commit", "--quiet", "-m", "inner"])?;
    fixture_git(&repo.root, &["add", "sub"])?;
    fixture_git(&repo.root, &["commit", "--quiet", "-m", "sub"])?;
    let monitor = repo.program("monitor", r"printf 'token\0/\0'")?;
    fixture_git(&sub, &["config", "core.fsmonitor", &monitor])?;
    fs::write(sub.join("inner.txt"), "two\n")?;

    fixture_git(&repo.root, &["status", "--porcelain"])?;
    assert_ne!(repo.take_runs()?, "", "the submodule program works");

    let output = repo.run(&["status", "--porcelain"])?;
    assert_eq!(output.stdout, b" M sub\n");
    assert_eq!(repo.take_runs()?, "");
    Ok(())
}

#[cfg(unix)]
#[test]
fn run_git_status_leaves_a_stale_index_alone() -> anyhow::Result<()> {
    let repo = ProgramRepo::new()?;
    repo.program("post-index-change", "")?;

    repo.age_tracked_file(1_600_000_000)?;
    fixture_git(&repo.root, &["status", "--porcelain"])?;
    assert_ne!(repo.take_runs()?, "", "the fixture hook works");

    repo.age_tracked_file(1_500_000_000)?;
    let output = repo.run(&["status", "--porcelain"])?;
    assert_eq!(output.stdout, b"");
    assert_eq!(repo.take_runs()?, "");
    Ok(())
}

#[cfg(unix)]
#[test]
fn run_git_merge_still_runs_the_owners_hook() -> anyhow::Result<()> {
    let repo = ProgramRepo::new()?;
    fixture_git(&repo.root, &["checkout", "--quiet", "-b", "topic"])?;
    repo.commit("topic.txt", "topic\n")?;
    fixture_git(&repo.root, &["checkout", "--quiet", "main"])?;
    repo.program("post-merge", "")?;
    repo.take_runs()?;

    repo.run(&["merge", "--quiet", "--no-ff", "--no-edit", "topic"])?;
    assert_eq!(repo.take_runs()?, "post-merge\n");
    assert!(repo.root.join("topic.txt").is_file());
    Ok(())
}

fn init_repo() -> anyhow::Result<tempfile::TempDir> {
    let repo = tempfile::tempdir()?;
    fixture_git(repo.path(), &["init", "--quiet"])?;
    Ok(repo)
}

fn fixture_git(root: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let mut git = Command::new("git");
    git.arg("-C").arg(root).args(args);
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            git.env_remove(name);
        }
    }
    let output = git.output()?;
    anyhow::ensure!(
        output.status.success(),
        "fixture git {args:?} exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(output.stdout)
}

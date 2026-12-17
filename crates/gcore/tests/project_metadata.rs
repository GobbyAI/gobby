//! The project metadata guard: its outcomes, its bounded sidecar lock against a second process
//! and against Python's real lock, its pending-recovery check, the stale marker temp sweep, and
//! the held-guard rule for nested helpers.
//!
//! Every guard call runs on a worker thread under a 15 s watchdog, and every child process is
//! killed and reaped on drop, so a regression to a blocking open or lock fails instead of hanging.

use std::ffi::{CString, OsStr};
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use gobby_core::durable_file::{durable_replace, exclusive_file_lock};
use gobby_core::project_metadata::{
    MAX_LOCK_WAIT, Metadata, MetadataGuard, MetadataRefusal, lock, read,
};
use gobby_test_support::full_daemon::checkout_python;
use serde_json::{Value, json};

const WATCHDOG: Duration = Duration::from_secs(15);
const CHILD_WAIT: Duration = Duration::from_secs(10);
/// The publisher must reach its pause before its own 30 s self-exit.
const PUBLISHER_START_WAIT: Duration = Duration::from_secs(25);
const HOLDER_ENV: &str = "GOBBY_TEST_METADATA_HOLDER";
const PROBE_ENV: &str = "GOBBY_TEST_METADATA_PROBE";
const HOLDER_TEST: &str = "project_metadata::lock_holder_child";

type Outcome = Result<Option<Metadata>, MetadataRefusal>;

// ---------------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------------

/// A project root `<temp>/repo` with a 0755 `.gobby` directory.
struct Project {
    temp: tempfile::TempDir,
    root: PathBuf,
}

impl Project {
    fn new() -> Self {
        let project = Self::bare();
        fs::create_dir(project.gobby()).expect("the .gobby dir");
        set_mode(&project.gobby(), 0o755);
        project
    }

    /// A project root with no `.gobby` entry.
    fn bare() -> Self {
        let temp = tempfile::tempdir().expect("a temp dir");
        let root = temp.path().join("repo");
        fs::create_dir(&root).expect("the project root");
        Self { temp, root }
    }

    fn gobby(&self) -> PathBuf {
        self.root.join(".gobby")
    }

    fn metadata(&self) -> PathBuf {
        self.gobby().join("project.json")
    }

    fn sidecar(&self) -> PathBuf {
        self.gobby().join(".project.json.lock")
    }

    fn recovery(&self) -> PathBuf {
        self.gobby().join(".project-update-recovery")
    }

    /// A directory beside the project root, outside its `.gobby`.
    fn outside(&self) -> PathBuf {
        let outside = self.temp.path().join("outside");
        fs::create_dir_all(&outside).expect("the outside dir");
        outside
    }

    fn write_metadata(&self, bytes: &[u8]) {
        fs::write(self.metadata(), bytes).expect("project.json");
    }

    /// Writes `{"id": "p1", "name": "fixture"}` and returns it as an object.
    fn committed(&self) -> Metadata {
        self.write_metadata(b"{\n  \"id\": \"p1\",\n  \"name\": \"fixture\"\n}\n");
        object(json!({"id": "p1", "name": "fixture"}))
    }

    fn make_recovery(&self, mode: u32) {
        fs::create_dir(self.recovery()).expect("the recovery dir");
        set_mode(&self.recovery(), mode);
    }
}

fn object(value: Value) -> Metadata {
    match value {
        Value::Object(map) => map,
        other => panic!("fixture {other} is not an object"),
    }
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
    let actual = fs::symlink_metadata(path)
        .expect("stat")
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(actual, mode, "fixture mode of {} is set", path.display());
}

fn mode_of(path: &Path) -> u32 {
    fs::symlink_metadata(path)
        .expect("stat")
        .permissions()
        .mode()
        & 0o7777
}

fn links_of(path: &Path) -> u64 {
    fs::symlink_metadata(path).expect("stat").nlink()
}

fn mkfifo(path: &Path) {
    let name = CString::new(path.as_os_str().as_bytes()).expect("a path without NUL");
    // SAFETY: `name` is a NUL-terminated path that outlives the call.
    let made = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
    assert_eq!(made, 0, "mkfifo {}", path.display());
}

/// Permission refusals do not apply to root, so mode-based cases are skipped there.
fn running_as_root() -> bool {
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Every `.project.json.*.tmp` name left in `.gobby`.
fn marker_temps(project: &Project) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(project.gobby())
        .expect("the .gobby dir lists")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with(".project.json.") && name.ends_with(".tmp"))
        .collect();
    names.sort();
    names
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn primary_checkout_python(repo: &Path) -> Option<PathBuf> {
    let worktrees = Command::new("git")
        .args(["worktree", "list", "--porcelain", "-z"])
        .current_dir(repo)
        .output()
        .ok()?;
    if !worktrees.status.success() {
        return None;
    }
    let path = worktrees
        .stdout
        .split(|byte| *byte == 0)
        .next()?
        .strip_prefix(b"worktree ")?;
    Some(checkout_python(Path::new(OsStr::from_bytes(path))))
}

fn publisher_python(repo: &Path) -> Command {
    let command = |python: &Path| {
        let mut command = Command::new(python);
        command
            .arg("-B")
            .current_dir(repo)
            .env("PYTHONPATH", repo.join("src"));
        command
    };
    let candidates = std::iter::once(checkout_python(repo))
        .chain(primary_checkout_python(repo))
        .chain([PathBuf::from("python3")]);
    for python in candidates {
        let probe = command(&python)
            .args(["-c", "from gobby.utils import project_init"])
            .output();
        if probe.is_ok_and(|output| output.status.success()) {
            return command(&python);
        }
    }
    panic!(
        "No existing Python interpreter can import gobby.utils.project_init. \
         Run `uv sync --frozen` in this checkout or the primary worktree, \
         or activate a Python environment with Gobby's dependencies."
    );
}

// ---------------------------------------------------------------------------------------------
// Bounded guard calls
// ---------------------------------------------------------------------------------------------

/// Runs `call` on a worker thread and fails the test if it does not return within the watchdog.
/// A panic on the worker is re-raised here with its own message.
fn bounded<T: Send + 'static>(what: &str, call: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, receiver) = mpsc::channel();
    let worker = thread::spawn(move || {
        let _ = sender.send(call());
    });
    match receiver.recv_timeout(WATCHDOG) {
        Ok(value) => {
            let _ = worker.join();
            value
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("{what} did not return within {WATCHDOG:?}")
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => match worker.join() {
            Err(payload) => std::panic::resume_unwind(payload),
            Ok(()) => panic!("{what} returned nothing"),
        },
    }
}

fn read_within(root: &Path, remaining: Duration) -> Outcome {
    let root = root.to_path_buf();
    bounded("read", move || read(&root, remaining))
}

fn read_now(root: &Path) -> Outcome {
    read_within(root, MAX_LOCK_WAIT)
}

fn lock_now(root: &Path) -> Result<MetadataGuard, MetadataRefusal> {
    let root = root.to_path_buf();
    bounded("lock", move || lock(&root, MAX_LOCK_WAIT))
}

/// `guard.read()` on a worker thread under the watchdog.
fn read_held(guard: MetadataGuard) -> Outcome {
    bounded("guard read", move || guard.read())
}

/// The outcome of `lock` with the guard itself dropped.
fn lock_outcome(root: &Path) -> Result<(), MetadataRefusal> {
    lock_now(root).map(drop)
}

/// The outcome of `read` timed from the call to its return.
fn timed_read(root: &Path, remaining: Duration) -> (Outcome, Duration) {
    let root = root.to_path_buf();
    bounded("timed read", move || {
        let start = Instant::now();
        let outcome = read(&root, remaining);
        (outcome, start.elapsed())
    })
}

// ---------------------------------------------------------------------------------------------
// Child processes
// ---------------------------------------------------------------------------------------------

/// A child process whose stdout lines arrive on a reader thread; killed and reaped on drop.
struct ChildProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
}

impl ChildProcess {
    fn spawn(mut command: Command) -> Self {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = command.spawn().expect("the child process starts");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("the child's stdout");
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            lines,
            seen: Vec::new(),
        }
    }

    /// Waits up to 10 s for a stdout line equal to `marker`; end of output fails at once.
    fn wait_for(&mut self, marker: &str) {
        self.wait_for_within(marker, CHILD_WAIT);
    }

    /// [`Self::wait_for`] with its own bound.
    fn wait_for_within(&mut self, marker: &str, wait: Duration) {
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    let found = child_output(&line).trim() == marker;
                    self.seen.push(line);
                    if found {
                        return;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!(
                        "child printed no {marker:?} within {wait:?}: {:?}",
                        self.seen
                    )
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("child closed stdout before {marker:?}: {:?}", self.seen)
                }
            }
        }
    }

    /// Closes stdin, waits up to 10 s for the exit, and returns the status with every line seen.
    fn finish(mut self) -> (ExitStatus, Vec<String>) {
        drop(self.stdin.take());
        let deadline = Instant::now() + CHILD_WAIT;
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "child did not exit within {CHILD_WAIT:?}"
            );
            thread::sleep(Duration::from_millis(10));
        };
        while let Ok(line) = self.lines.recv_timeout(Duration::from_secs(1)) {
            self.seen.push(line);
        }
        (status, std::mem::take(&mut self.seen))
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// This test binary re-run as one child of [`lock_holder_child`], with `env` naming the root.
fn rust_child(env: &str, root: &Path) -> ChildProcess {
    let mut command = Command::new(std::env::current_exe().expect("the test binary"));
    command
        .args(["--exact", HOLDER_TEST, "--nocapture"])
        .env(env, root);
    ChildProcess::spawn(command)
}

/// A Rust child holding the sidecar through `durable_file::exclusive_file_lock` until stdin closes.
fn rust_holder(project: &Project) -> ChildProcess {
    let mut holder = rust_child(HOLDER_ENV, &project.root);
    holder.wait_for("ready");
    holder
}

/// A Rust child that prints `probe <outcome>` for `read(root, 200 ms)`.
fn probe(root: &Path) -> Vec<String> {
    let (status, lines) = rust_child(PROBE_ENV, root).finish();
    assert!(status.success(), "the probe exits cleanly: {lines:?}");
    lines
        .iter()
        .map(|line| child_output(line))
        .filter(|line| line.starts_with("probe "))
        .map(str::to_owned)
        .collect()
}

/// A child's stdout line without the `test <name> ... ` header libtest prints before the
/// holder test's own output when the child runs its tests on one thread.
fn child_output(line: &str) -> &str {
    let header = format!("test {HOLDER_TEST} ... ");
    line.strip_prefix(header.as_str()).unwrap_or(line)
}

fn probe_line(outcome: &Outcome) -> String {
    match outcome {
        Ok(Some(map)) => format!("probe ok {}", Value::Object(map.clone())),
        Ok(None) => "probe absent".to_string(),
        Err(refusal) => format!("probe err {refusal:?}"),
    }
}

/// Ends this process with status 3 after 30 s, so a child the parent loses cannot linger.
fn exit_after_30s() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(30));
        std::process::exit(3);
    });
}

/// The holder child: takes the sidecar lock, prints `ready`, and releases when stdin closes.
fn hold_sidecar_until_stdin_closes(root: &Path) {
    exit_after_30s();
    let metadata = root.join(".gobby").join("project.json");
    let held = exclusive_file_lock(&metadata).expect("the holder takes the sidecar lock");
    println!("ready");
    std::io::stdout().flush().expect("flush");
    let mut rest = String::new();
    let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut rest);
    drop(held);
}

/// The child entry point: a sidecar holder or a guard probe, chosen by environment. In an
/// ordinary run, where neither variable is set, it checks the probe's report in process: a
/// committed object reads back as the `probe ok` line the publishing test compares against.
#[test]
fn lock_holder_child() {
    if let Some(root) = std::env::var_os(HOLDER_ENV) {
        hold_sidecar_until_stdin_closes(Path::new(&root));
    } else if let Some(root) = std::env::var_os(PROBE_ENV) {
        let outcome = read(Path::new(&root), Duration::from_millis(200));
        println!("{}", probe_line(&outcome));
    } else {
        let project = Project::new();
        let expected = project.committed();
        let outcome = read_within(&project.root, Duration::from_millis(200));
        assert_eq!(
            probe_line(&outcome),
            format!("probe ok {}", Value::Object(expected))
        );
    }
}

/// `python3 -I -c <script> <repo>/src <args>`: the stdlib-only `gobby.utils.durable_file`.
fn python_isolated(script: &str, args: &[&Path]) -> ChildProcess {
    let mut command = Command::new("python3");
    command
        .arg("-I")
        .arg("-c")
        .arg(script)
        .arg(repo_root().join("src"))
        .args(args);
    ChildProcess::spawn(command)
}

// Each Python child ends itself after 30 s through a daemon timer started before anything else.

/// Holds Python's real `exclusive_file_lock` on `argv[2]` until stdin closes.
const PYTHON_HOLDER: &str = r#"import os, sys, threading
timer = threading.Timer(30, os._exit, (3,))
timer.daemon = True
timer.start()
sys.path.insert(0, sys.argv[1])
from pathlib import Path
from gobby.utils.durable_file import exclusive_file_lock
with exclusive_file_lock(Path(sys.argv[2])):
    print("ready", flush=True)
    sys.stdin.read()
"#;

/// Tries Python's real `exclusive_file_lock` on `argv[2]` with a 0.2 s timeout.
const PYTHON_WAITER: &str = r#"import os, sys, threading
timer = threading.Timer(30, os._exit, (3,))
timer.daemon = True
timer.start()
sys.path.insert(0, sys.argv[1])
from pathlib import Path
from gobby.utils.durable_file import exclusive_file_lock
try:
    with exclusive_file_lock(Path(sys.argv[2]), timeout_seconds=0.2):
        print("acquired", flush=True)
except TimeoutError:
    print("timeout", flush=True)
"#;

/// Runs Python's real `_publish_marker_exclusive` for root `argv[1]`, pausing after `os.link`
/// until stdin closes.
const PYTHON_PUBLISHER: &str = r#"import os, sys, threading
timer = threading.Timer(30, os._exit, (3,))
timer.daemon = True
timer.start()
from pathlib import Path
from gobby.utils import project_init
def pause():
    print("linked", flush=True)
    sys.stdin.read()
project_init._INIT_FAILPOINTS["publish_after_install"] = pause
won = project_init._publish_marker_exclusive(Path(sys.argv[1]), {"id": "p-python"})
print("published", won, flush=True)
"#;

// ---------------------------------------------------------------------------------------------
// Outcomes
// ---------------------------------------------------------------------------------------------

#[test]
fn missing_metadata_is_absent() {
    let bare = Project::bare();
    assert_eq!(read_now(&bare.root), Ok(None), "no .gobby reads as absent");
    assert_eq!(
        lock_outcome(&bare.root),
        Err(MetadataRefusal::Unreadable(std::io::ErrorKind::NotFound)),
        "a guard is never taken on an absent .gobby"
    );
    assert!(!bare.gobby().exists(), "a reader never creates .gobby");

    let empty = Project::new();
    assert_eq!(
        read_now(&empty.root),
        Ok(None),
        "no project.json reads as absent"
    );
    let guard = lock_now(&empty.root).expect("the guard on an empty .gobby");
    assert_eq!(read_held(guard), Ok(None));
}

#[test]
fn marker_publish_uses_held_directory_and_preserves_existing_marker() {
    bounded("publish with a held directory", || {
        let project = Project::new();
        let guard = lock(&project.root, MAX_LOCK_WAIT).unwrap();
        let held = project.root.join("held");
        fs::rename(project.gobby(), &held).unwrap();
        fs::create_dir(project.gobby()).unwrap();
        project.write_metadata(br#"{"name":"replacement directory"}"#);

        let first = object(json!({"name": "initial marker"}));
        let second = object(json!({"name": "retry"}));
        assert!(guard.publish(&first).expect("publish in held directory"));
        assert!(!guard.publish(&second).unwrap());
        assert_eq!(guard.read(), Ok(Some(first)));
        assert_eq!(mode_of(&held.join("project.json")), 0o600);
        assert_eq!(
            fs::read(project.metadata()).unwrap().as_slice(),
            br#"{"name":"replacement directory"}"#
        );
    });
}

#[test]
fn marker_replace_uses_held_directory() {
    bounded("replace with a held directory", || {
        let project = Project::new();
        project.write_metadata(br#"{"name":"original"}"#);
        let guard = lock(&project.root, MAX_LOCK_WAIT).unwrap();
        fs::rename(project.gobby(), project.root.join("held")).unwrap();
        fs::create_dir(project.gobby()).unwrap();
        project.write_metadata(br#"{"name":"replacement directory"}"#);

        let updated = object(json!({"name": "renamed", "policy": {"preserved": true}}));
        guard.replace(&updated).expect("replace in held directory");
        assert_eq!(guard.read(), Ok(Some(updated)));
        assert_eq!(
            fs::read(project.metadata()).unwrap().as_slice(),
            br#"{"name":"replacement directory"}"#
        );
    });
}

#[test]
fn marker_remove_uses_held_directory() {
    bounded("remove with a held directory", || {
        let project = Project::new();
        project.write_metadata(br#"{"name":"original"}"#);
        let guard = lock(&project.root, MAX_LOCK_WAIT).unwrap();
        fs::rename(project.gobby(), project.root.join("held")).unwrap();
        fs::create_dir(project.gobby()).unwrap();
        project.write_metadata(br#"{"name":"replacement directory"}"#);

        guard.remove().expect("remove in held directory");
        assert_eq!(guard.read(), Ok(None));
        assert_eq!(
            fs::read(project.metadata()).unwrap().as_slice(),
            br#"{"name":"replacement directory"}"#
        );
    });
}

#[test]
fn shared_writable_directory_refuses_marker_mutation() {
    bounded("marker writes require a trusted directory", || {
        let empty = Project::new();
        let existing = Project::new();
        existing.write_metadata(br#"{"name":"original"}"#);
        set_mode(&empty.gobby(), 0o770);
        set_mode(&existing.gobby(), 0o770);
        let empty_guard = lock(&empty.root, MAX_LOCK_WAIT).unwrap();
        let existing_guard = lock(&existing.root, MAX_LOCK_WAIT).unwrap();
        let original = object(json!({"name": "original"}));
        let candidate = object(json!({"name": "candidate"}));
        assert_eq!(empty_guard.read(), Ok(None));
        assert_eq!(existing_guard.read(), Ok(Some(original.clone())));

        let outcomes = [
            empty_guard.publish(&candidate).map(|_| ()),
            existing_guard.replace(&candidate),
            existing_guard.remove(),
        ];
        assert_eq!(
            outcomes.map(|outcome| outcome.err().map(|error| error.kind())),
            [Some(std::io::ErrorKind::PermissionDenied); 3]
        );
        assert_eq!(empty_guard.read(), Ok(None));
        assert_eq!(existing_guard.read(), Ok(Some(original)));
        assert!(marker_temps(&empty).is_empty());
        assert!(marker_temps(&existing).is_empty());
    });
}

#[cfg(target_os = "macos")]
#[test]
fn extended_acl_refuses_marker_mutation_on_macos() {
    bounded("marker writes refuse extended ACLs", || {
        let project = Project::new();
        set_mode(&project.gobby(), 0o700);
        let mut chmod = Command::new("/bin/chmod");
        chmod
            .args(["+a", "everyone allow readattr"])
            .arg(project.gobby());
        let (status, _) = ChildProcess::spawn(chmod).finish();
        assert!(status.success(), "chmod should add the test ACL");
        assert_eq!(mode_of(&project.gobby()), 0o700);
        let guard = lock(&project.root, MAX_LOCK_WAIT).unwrap();
        assert_eq!(guard.read(), Ok(None));

        let candidate = object(json!({"name": "candidate"}));
        assert_eq!(
            guard.publish(&candidate).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(guard.read(), Ok(None));
        assert!(marker_temps(&project).is_empty());
    });
}

#[test]
fn committed_object_is_returned() {
    let project = Project::new();
    let expected = project.committed();
    assert_eq!(read_now(&project.root), Ok(Some(expected.clone())));

    let guard = lock_now(&project.root).expect("the guard");
    assert_eq!(guard.metadata_path(), project.metadata());
    assert_eq!(guard.gobby_dir(), project.gobby());
    assert_eq!(read_held(guard), Ok(Some(expected)));
}

#[test]
fn malformed_and_non_object_are_distinct() {
    let cases: [(&[u8], MetadataRefusal); 4] = [
        (b"{", MetadataRefusal::Malformed),
        (b"[]", MetadataRefusal::NotObject),
        (b"\"x\"", MetadataRefusal::NotObject),
        (b"3", MetadataRefusal::NotObject),
    ];
    for (bytes, expected) in cases {
        let project = Project::new();
        project.write_metadata(bytes);
        assert_eq!(
            read_now(&project.root),
            Err(expected),
            "project.json {:?}",
            String::from_utf8_lossy(bytes)
        );
    }
}

#[test]
fn unreadable_metadata_refuses() {
    if running_as_root() {
        return;
    }
    let project = Project::new();
    project.committed();
    set_mode(&project.metadata(), 0o000);
    assert_eq!(
        read_now(&project.root),
        Err(MetadataRefusal::Unreadable(
            std::io::ErrorKind::PermissionDenied
        ))
    );
}

// ---------------------------------------------------------------------------------------------
// Recovery directory
// ---------------------------------------------------------------------------------------------

#[test]
fn pending_recovery_refuses() {
    let visible = Project::new();
    visible.committed();
    visible.make_recovery(0o700);
    fs::write(visible.recovery().join("journal"), b"{}").expect("a recovery entry");
    assert_eq!(
        read_now(&visible.root),
        Err(MetadataRefusal::PendingRecovery)
    );
    assert_eq!(
        lock_outcome(&visible.root),
        Err(MetadataRefusal::PendingRecovery),
        "the guard itself refuses pending evidence"
    );

    let hidden = Project::new();
    hidden.committed();
    hidden.make_recovery(0o700);
    fs::write(hidden.recovery().join(".staged"), b"{}").expect("a hidden recovery entry");
    assert_eq!(
        read_now(&hidden.root),
        Err(MetadataRefusal::PendingRecovery)
    );
}

#[test]
fn empty_owner_only_recovery_dir_permits_access() {
    let project = Project::new();
    let expected = project.committed();
    project.make_recovery(0o700);
    assert_eq!(read_now(&project.root), Ok(Some(expected)));
}

#[test]
fn recovery_path_file_is_invalid() {
    let project = Project::new();
    project.committed();
    fs::write(project.recovery(), b"").expect("a recovery file");
    assert_eq!(
        read_now(&project.root),
        Err(MetadataRefusal::RecoveryInvalid)
    );
}

#[test]
fn recovery_path_symlink_is_invalid() {
    let project = Project::new();
    project.committed();
    let target = project.outside().join("recovery");
    fs::create_dir(&target).expect("the symlink target");
    set_mode(&target, 0o700);
    symlink(&target, project.recovery()).expect("the recovery symlink");
    assert_eq!(
        read_now(&project.root),
        Err(MetadataRefusal::RecoveryInvalid)
    );
}

/// The read outcome with an empty recovery directory at `mode`; the mode is reset to 0700
/// afterwards so the temp dir can be removed.
fn read_with_recovery_mode(mode: u32) -> Outcome {
    let project = Project::new();
    project.committed();
    project.make_recovery(mode);
    let outcome = read_now(&project.root);
    set_mode(&project.recovery(), 0o700);
    outcome
}

#[test]
fn recovery_dir_0755_is_invalid() {
    assert_eq!(
        read_with_recovery_mode(0o755),
        Err(MetadataRefusal::RecoveryInvalid)
    );
}

#[test]
fn recovery_dir_0750_is_invalid() {
    assert_eq!(
        read_with_recovery_mode(0o750),
        Err(MetadataRefusal::RecoveryInvalid)
    );
}

#[test]
fn recovery_dir_setgid_is_invalid() {
    assert_eq!(
        read_with_recovery_mode(0o2700),
        Err(MetadataRefusal::RecoveryInvalid)
    );
}

#[test]
fn recovery_dir_missing_owner_bits_is_invalid() {
    if running_as_root() {
        return;
    }
    for mode in [0o500, 0o300, 0o000] {
        assert_eq!(
            read_with_recovery_mode(mode),
            Err(MetadataRefusal::RecoveryInvalid),
            "an empty recovery dir at mode {mode:o}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Unsafe sidecar
// ---------------------------------------------------------------------------------------------

#[test]
fn sidecar_symlink_refuses() {
    let project = Project::new();
    project.committed();
    let target = project.outside().join("lock-target");
    fs::write(&target, b"").expect("the symlink target");
    set_mode(&target, 0o644);
    symlink(&target, project.sidecar()).expect("the sidecar symlink");
    assert_eq!(
        lock_outcome(&project.root),
        Err(MetadataRefusal::LockInvalid)
    );
    assert_eq!(read_now(&project.root), Err(MetadataRefusal::LockInvalid));
    assert_eq!(
        mode_of(&target),
        0o644,
        "the target is not chmodded through the link"
    );
}

#[test]
fn sidecar_directory_refuses() {
    let project = Project::new();
    project.committed();
    fs::create_dir(project.sidecar()).expect("the sidecar dir");
    assert_eq!(read_now(&project.root), Err(MetadataRefusal::LockInvalid));
}

#[test]
fn sidecar_fifo_refuses_promptly() {
    let project = Project::new();
    project.committed();
    mkfifo(&project.sidecar());
    let (outcome, elapsed) = timed_read(&project.root, MAX_LOCK_WAIT);
    assert_eq!(outcome, Err(MetadataRefusal::LockInvalid));
    assert!(elapsed < Duration::from_millis(1500), "took {elapsed:?}");
}

#[test]
fn sidecar_multiply_linked_refuses_untouched() {
    let project = Project::new();
    project.committed();
    let other = project.outside().join("other-file");
    fs::write(&other, b"").expect("the linked file");
    set_mode(&other, 0o644);
    fs::hard_link(&other, project.sidecar()).expect("the sidecar link");
    assert_eq!(read_now(&project.root), Err(MetadataRefusal::LockInvalid));
    assert_eq!(
        mode_of(&other),
        0o644,
        "a refused sidecar's mode is unchanged"
    );
    assert_eq!(links_of(&other), 2, "the sidecar is never unlinked");
}

#[test]
fn own_sidecar_mode_is_fixed_to_0600() {
    let project = Project::new();
    let expected = project.committed();
    fs::write(project.sidecar(), b"").expect("a Python-made sidecar");
    set_mode(&project.sidecar(), 0o644);
    assert_eq!(read_now(&project.root), Ok(Some(expected)));
    assert_eq!(mode_of(&project.sidecar()), 0o600);
}

// ---------------------------------------------------------------------------------------------
// Unsafe project.json
// ---------------------------------------------------------------------------------------------

#[test]
fn metadata_final_symlink_refuses() {
    let project = Project::new();
    let target = project.outside().join("project.json");
    fs::write(&target, b"{\"id\": \"p1\"}").expect("the symlink target");
    symlink(&target, project.metadata()).expect("the project.json symlink");
    assert_eq!(
        read_now(&project.root),
        Err(MetadataRefusal::MetadataInvalid)
    );
}

#[test]
fn metadata_fifo_refuses_promptly() {
    let project = Project::new();
    mkfifo(&project.metadata());
    let (outcome, elapsed) = timed_read(&project.root, MAX_LOCK_WAIT);
    assert_eq!(outcome, Err(MetadataRefusal::MetadataInvalid));
    assert!(elapsed < Duration::from_millis(1500), "took {elapsed:?}");
}

#[test]
fn metadata_directory_refuses() {
    let project = Project::new();
    fs::create_dir(project.metadata()).expect("a project.json dir");
    assert_eq!(
        read_now(&project.root),
        Err(MetadataRefusal::MetadataInvalid)
    );
}

#[test]
fn cross_namespace_link_refuses() {
    let first = Project::new();
    first.committed();
    let second = Project::new();
    fs::hard_link(first.metadata(), second.metadata()).expect("the cross-project link");
    assert_eq!(read_now(&first.root), Err(MetadataRefusal::MetadataInvalid));
    assert_eq!(
        read_now(&second.root),
        Err(MetadataRefusal::MetadataInvalid)
    );
    assert_eq!(links_of(&first.metadata()), 2, "neither link is removed");
}

// ---------------------------------------------------------------------------------------------
// Unsafe .gobby
// ---------------------------------------------------------------------------------------------

#[test]
fn gobby_regular_file_is_invalid() {
    let project = Project::bare();
    fs::write(project.gobby(), b"").expect("a .gobby file");
    assert_eq!(
        read_now(&project.root),
        Err(MetadataRefusal::DirectoryInvalid)
    );
    assert_eq!(
        lock_outcome(&project.root),
        Err(MetadataRefusal::DirectoryInvalid)
    );
}

#[test]
fn gobby_symlink_to_directory_is_invalid() {
    let project = Project::bare();
    let target = project.outside().join("gobby-target");
    fs::create_dir(&target).expect("the symlink target");
    fs::write(target.join("project.json"), b"{\"id\": \"p1\"}").expect("project.json");
    symlink(&target, project.gobby()).expect("the .gobby symlink");
    assert_eq!(
        read_now(&project.root),
        Err(MetadataRefusal::DirectoryInvalid)
    );
}

#[test]
fn gobby_dangling_symlink_is_invalid() {
    let project = Project::bare();
    symlink(project.outside().join("missing"), project.gobby()).expect("a dangling symlink");
    assert_eq!(
        read_now(&project.root),
        Err(MetadataRefusal::DirectoryInvalid),
        "a dangling .gobby is not absent"
    );
    assert_eq!(
        lock_outcome(&project.root),
        Err(MetadataRefusal::DirectoryInvalid)
    );
}

#[test]
fn group_writable_gobby_is_accepted() {
    let project = Project::new();
    set_mode(&project.gobby(), 0o775);
    let expected = project.committed();
    assert_eq!(read_now(&project.root), Ok(Some(expected)));
}

// ---------------------------------------------------------------------------------------------
// Stale marker temp sweep
// ---------------------------------------------------------------------------------------------

#[test]
fn stale_marker_temp_is_swept() {
    let project = Project::new();
    let expected = project.committed();
    fs::hard_link(
        project.metadata(),
        project.gobby().join(".project.json.abc123.tmp"),
    )
    .expect("the stale temp link");
    assert_eq!(read_now(&project.root), Ok(Some(expected)));
    assert_eq!(marker_temps(&project), Vec::<String>::new());
    assert_eq!(links_of(&project.metadata()), 1);
}

#[test]
fn foreign_link_still_refuses() {
    let inside = Project::new();
    inside.committed();
    let backup = inside.gobby().join("backup.json");
    fs::hard_link(inside.metadata(), &backup).expect("a backup link in .gobby");
    assert_eq!(
        read_now(&inside.root),
        Err(MetadataRefusal::MetadataInvalid)
    );
    assert!(backup.exists(), "a non-matching name is never touched");
    assert_eq!(links_of(&inside.metadata()), 2);

    let elsewhere = Project::new();
    elsewhere.committed();
    let copy = elsewhere.outside().join("copy.json");
    fs::hard_link(elsewhere.metadata(), &copy).expect("a link from another dir");
    assert_eq!(
        read_now(&elsewhere.root),
        Err(MetadataRefusal::MetadataInvalid)
    );
    assert!(copy.exists());
    assert_eq!(links_of(&elsewhere.metadata()), 2);
}

#[test]
fn sweep_removes_only_the_matching_temp() {
    let project = Project::new();
    let expected = project.committed();
    fs::hard_link(
        project.metadata(),
        project.gobby().join(".project.json.abc123.tmp"),
    )
    .expect("the matching temp link");
    let writer_temp = project.gobby().join(".project.json.def456.tmp");
    let writer_bytes: &[u8] = b"{\n  \"id\": \"p2\"";
    fs::write(&writer_temp, writer_bytes).expect("a writer's temp before os.link");

    assert_eq!(read_now(&project.root), Ok(Some(expected)));
    assert_eq!(
        marker_temps(&project),
        vec![".project.json.def456.tmp".to_string()]
    );
    assert_eq!(
        fs::read(&writer_temp).expect("the writer temp"),
        writer_bytes
    );
    assert_eq!(links_of(&project.metadata()), 1);
}

#[test]
fn repeat_reads_sweep_independently() {
    let project = Project::new();
    let expected = project.committed();
    let root = project.root.clone();
    let metadata = project.metadata();
    let gobby = project.gobby();
    let (first, second, links) = bounded("two reads on one guard", move || {
        let guard = lock(&root, MAX_LOCK_WAIT).expect("the guard");
        fs::hard_link(&metadata, gobby.join(".project.json.abc123.tmp")).expect("first link");
        let first = guard.read();
        fs::hard_link(&metadata, gobby.join(".project.json.ghi789.tmp")).expect("second link");
        let second = guard.read();
        (first, second, links_of(&metadata))
    });
    assert_eq!(first, Ok(Some(expected.clone())));
    assert_eq!(second, Ok(Some(expected)));
    assert_eq!(marker_temps(&project), Vec::<String>::new());
    assert_eq!(links, 1);
}

#[test]
fn python_publish_tolerates_the_sweep() {
    let project = Project::new();
    let mut command = publisher_python(&repo_root());
    command.args(["-c", PYTHON_PUBLISHER]).arg(&project.root);
    let mut publisher = ChildProcess::spawn(command);
    publisher.wait_for_within("linked", PUBLISHER_START_WAIT);
    assert_eq!(
        links_of(&project.metadata()),
        2,
        "the publisher paused after os.link"
    );

    let expected = object(json!({"id": "p-python"}));
    assert_eq!(read_now(&project.root), Ok(Some(expected.clone())));
    assert_eq!(
        marker_temps(&project),
        Vec::<String>::new(),
        "the sweep removed the temp"
    );
    assert_eq!(links_of(&project.metadata()), 1);

    let (status, lines) = publisher.finish();
    assert!(status.success(), "the publisher exits cleanly: {lines:?}");
    assert!(
        lines.iter().any(|line| line == "published True"),
        "the publisher still reports success: {lines:?}"
    );
    assert_eq!(
        read_now(&project.root),
        Ok(Some(expected)),
        "project.json is intact"
    );
}

// ---------------------------------------------------------------------------------------------
// Contention
// ---------------------------------------------------------------------------------------------

#[test]
fn cap_bounds_a_long_budget() {
    let project = Project::new();
    let expected = project.committed();
    let holder = rust_holder(&project);
    let (outcome, elapsed) = timed_read(&project.root, Duration::from_secs(30));
    assert_eq!(outcome, Err(MetadataRefusal::LockDeadline));
    assert!(
        elapsed >= Duration::from_millis(1900) && elapsed < Duration::from_secs(10),
        "a 30 s budget is capped near 2 s, took {elapsed:?}"
    );
    let (status, _) = holder.finish();
    assert!(status.success());
    assert_eq!(read_now(&project.root), Ok(Some(expected)));
}

#[test]
fn short_budget_is_honoured() {
    let project = Project::new();
    let expected = project.committed();
    let holder = rust_holder(&project);
    let (outcome, elapsed) = timed_read(&project.root, Duration::from_millis(300));
    assert_eq!(outcome, Err(MetadataRefusal::LockDeadline));
    assert!(
        elapsed >= Duration::from_millis(290) && elapsed < Duration::from_millis(1500),
        "a 300 ms budget is used, took {elapsed:?}"
    );
    let (status, _) = holder.finish();
    assert!(status.success());
    assert_eq!(read_now(&project.root), Ok(Some(expected)));
}

#[test]
fn zero_budget_tries_once() {
    let project = Project::new();
    let expected = project.committed();
    let holder = rust_holder(&project);
    let (outcome, elapsed) = timed_read(&project.root, Duration::ZERO);
    assert_eq!(outcome, Err(MetadataRefusal::LockDeadline));
    assert!(elapsed < Duration::from_millis(1500), "took {elapsed:?}");
    let (status, _) = holder.finish();
    assert!(status.success());
    assert_eq!(
        read_within(&project.root, Duration::ZERO),
        Ok(Some(expected))
    );
}

#[test]
fn python_holder_excludes_the_guard() {
    let project = Project::new();
    let expected = project.committed();
    let mut holder = python_isolated(PYTHON_HOLDER, &[&project.metadata()]);
    holder.wait_for("ready");
    assert_eq!(
        read_within(&project.root, Duration::from_millis(300)),
        Err(MetadataRefusal::LockDeadline),
        "Python's lock excludes the guard"
    );
    let (status, lines) = holder.finish();
    assert!(
        status.success(),
        "the Python holder exits cleanly: {lines:?}"
    );
    assert_eq!(read_now(&project.root), Ok(Some(expected)));

    let root = project.root.clone();
    let metadata = project.metadata();
    let (status, lines) = bounded("the guard held against Python", move || {
        // The guard is held until the closure returns, after the waiter has exited.
        let _guard = lock(&root, MAX_LOCK_WAIT).expect("the guard");
        python_isolated(PYTHON_WAITER, &[&metadata]).finish()
    });
    assert!(
        status.success(),
        "the Python waiter exits cleanly: {lines:?}"
    );
    assert_eq!(
        lines,
        vec!["timeout".to_string()],
        "the guard excludes Python's lock"
    );
}

#[test]
fn holder_that_publishes_excludes_a_second_process() {
    let project = Project::new();
    project.committed();
    let root = project.root.clone();
    let (merged, probe_while_held) = bounded("publish under the guard", move || {
        let guard = lock(&root, MAX_LOCK_WAIT).expect("the guard");
        let mut merged = guard
            .read()
            .expect("the committed object")
            .expect("project.json is present");
        merged.insert("merged".to_string(), json!("yes"));
        let mut bytes = serde_json::to_vec_pretty(&Value::Object(merged.clone())).unwrap();
        bytes.push(b'\n');
        durable_replace(guard.metadata_path(), &bytes, 0o644).expect("publish under the guard");
        // The probe runs while `guard` is still held; it is released when the closure returns.
        let seen = probe(&root);
        (merged, seen)
    });
    assert_eq!(
        probe_while_held,
        vec![probe_line(&Err(MetadataRefusal::LockDeadline))],
        "a second process cannot read while the holder publishes"
    );
    assert_eq!(
        probe(&project.root),
        vec![probe_line(&Ok(Some(merged)))],
        "after release a second process reads the merged key"
    );
}

/// A nested helper reads through the guard its caller holds.
fn nested_helper(guard: &MetadataGuard) -> Outcome {
    guard.read()
}

#[test]
fn nested_helper_uses_the_held_guard() {
    let project = Project::new();
    let expected = project.committed();
    let root = project.root.clone();
    let (nested, nested_took, relock, relock_took) = bounded("nested guard use", move || {
        let guard = lock(&root, MAX_LOCK_WAIT).expect("the guard");
        let start = Instant::now();
        let nested = nested_helper(&guard);
        let nested_took = start.elapsed();
        let start = Instant::now();
        let relock = lock(&root, Duration::from_millis(100)).map(drop);
        let relock_took = start.elapsed();
        (nested, nested_took, relock, relock_took)
    });
    assert_eq!(nested, Ok(Some(expected)));
    assert!(
        nested_took < Duration::from_millis(500),
        "took {nested_took:?}"
    );
    assert_eq!(
        relock,
        Err(MetadataRefusal::LockDeadline),
        "a second lock in the same process blocks on the held one"
    );
    assert!(
        relock_took < Duration::from_millis(1500),
        "took {relock_took:?}"
    );
}

//! The whole verb over stub builds. Everything a case runs or writes is in its temporary directory.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use gobby_core::installed_set::promotion::release::workspace::workspace_source_identity;
use gobby_core::installed_set::promotion::release::{write_release_identity, ReleaseIdentity};
use gobby_core::installed_set::{IDENTITY_STAMP_NAME, SET_MEMBERS};
use serde::Deserialize;
use serde_json::{json, Value};

use super::super::{execute, Host};
use super::VERSION;
use crate::command::operator::OperatorOutput;
use crate::command::operator_dispatch::OperatorContext;

const OLD_VERSION: &str = "1.2.2";
const PIN: &str = "src/gobby/storage/schema_expected_identity.json";
/// Binary name, crate directory and package.
const BINARIES: [(&str, &str, &str); 6] = [
    ("gcode", "gcode", "gobby-code"),
    ("gdaemon", "gdaemon", "gobby-daemon"),
    ("ghook", "ghook", "gobby-hooks"),
    ("gclient", "gclient", "gobby-client"),
    ("gmcp", "gmcp", "gobby-mcp"),
    ("gterm", "gterminal", "gobby-terminal"),
];
const SHARED_BUILD: &str =
    "cargo build --release --locked -p gobby-code -p gobby-daemon -p gobby-hooks -p gobby-client";
const SET_BUILD: &str =
    "cargo build --release --locked -p gobby-code -p gobby-daemon -p gobby-hooks";
const GMCP_BUILD: &str = "cargo build --release --locked -p gobby-mcp";
const GTERM_BUILD: &str = "cargo build --release --locked -p gobby-terminal --features vt-engine";
const CATALOG_TEST: &str = "cargo test --locked -p gobby-core --features postgres \
     --test catalog_manifest_freshness catalog_manifest_is_fresh_for_embedded_assets -- --exact";
/// Stands in for the isolated hub's address. Nothing connects to it.
const SCHEMA_TEST_DATABASE: &str = "bench-schema-test-database";

/// A workspace whose `cargo` installs ready-made stubs, and an older installed set.
struct Bench {
    root: tempfile::TempDir,
    context: OperatorContext,
}

impl Bench {
    fn open() -> Self {
        let root = tempfile::tempdir().expect("create the private cutover bench");
        // Children see canonical paths, so the bench uses them too.
        let base = root.path().canonicalize().expect("resolve the bench");
        for directory in [
            "home",
            "bin",
            "tools",
            "stubs",
            "control",
            "workspace",
            "empty",
        ] {
            fs::create_dir(base.join(directory)).expect("create a bench directory");
        }
        let context = OperatorContext {
            config_path: None,
            cwd: base.join("workspace"),
            gobby_home: base.join("home"),
            bin_dir: base.join("bin"),
            search_path: Some(format!("{}:/usr/bin:/bin", base.join("tools").display()).into()),
            session: None,
            daemon_url: Some("http://127.0.0.1:0".into()),
            cargo_target_dir: None,
        };
        let bench = Self { root, context };
        bench.bootstrap("bind_host: 127.0.0.1\n", 0o600);
        for (name, _, _) in BINARIES {
            bench.member(&bench.path("stubs").join(name), name, VERSION);
            // gterm is not installed yet.
            if name != "gterm" {
                bench.member(&bench.context.bin_dir.join(name), name, OLD_VERSION);
            }
        }
        bench.cargo();
        bench.workspace();
        bench
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root
            .path()
            .canonicalize()
            .expect("resolve the bench")
            .join(relative)
    }

    fn bootstrap(&self, body: &str, mode: u32) {
        let path = self.context.gobby_home.join("bootstrap.yaml");
        fs::write(&path, body).expect("write the bench bootstrap");
        set_mode(&path, mode);
    }

    /// A managed binary that answers every probe a cutover makes. The one-shots log themselves
    /// and refuse with the text of their control file.
    fn member(&self, path: &Path, name: &str, version: &str) {
        let script = format!(
            r#"#!/bin/sh
case "$1" in
--version) printf '%s\n' '{name} {version}' ;;
--runtime-stamp) printf '%s\n' '{{"ghook_version":"{version}","response_capability":"hook-response.v1","schema_version":1}}' ;;
schema|schema-identity) printf '%s\n' '{identity}' ;;
start-proof|handoff-guard)
    test "$GOBBY_HOME" = '{home}' || exit 90
    printf '%s\n' "$*" >> '{trace}'
    if test -f '{control}'/"$1"; then /bin/cat '{control}'/"$1" >&2; exit 1; fi
    ;;
*) exit 91 ;;
esac
"#,
            identity = identity(),
            home = self.context.gobby_home.display(),
            trace = self.path("trace").display(),
            control = self.path("control").display(),
        );
        executable(path, &script);
    }

    fn cargo(&self) {
        let configured = self.context.cargo_target_dir.as_deref();
        let target = self
            .context
            .cwd
            .join(configured.unwrap_or("target".as_ref()));
        let script = format!(
            r#"#!/bin/sh
printf 'cargo %s\n' "$*" >> '{trace}'
if test "$1" = test; then
    test -n "$GOBBY_EXPECTED_SCHEMA_IDENTITY" && test -z "${{UPDATE_GCORE_SCHEMA_MANIFEST+x}}" || exit 92
    test "$DATABASE_URL" = '{SCHEMA_TEST_DATABASE}' || {{ echo 'foreign catalog database' >&2; exit 95; }}
    if test -f '{control}/catalog-fails'; then echo 'stale catalog manifest' >&2; exit 1; fi
    if test -f '{control}/catalog-runs-nothing'; then
        echo 'test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured'
        exit 0
    fi
    if test -f '{control}/source-changes'; then echo '// changed' >> '{root}/crates/gmcp/src/main.rs'; fi
    echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured'
    exit 0
fi
test "$1" = build || exit 93
# Never write into the target directory of the test run itself.
test "$CARGO_TARGET_DIR" = '{target}' || {{ echo 'foreign target directory' >&2; exit 94; }}
/bin/mkdir -p '{target}/release'
for argument in "$@"; do
    if test -f '{control}'/"fail-$argument"; then echo "synthetic $argument failure" >&2; exit 101; fi
    case "$argument" in
    gobby-code) name=gcode ;;
    gobby-daemon) name=gdaemon ;;
    gobby-hooks) name=ghook ;;
    gobby-client) name=gclient ;;
    gobby-mcp) name=gmcp ;;
    gobby-terminal) name=gterm ;;
    *) continue ;;
    esac
    test -f '{target}/release'/"$name" || /bin/cp -p '{stubs}'/"$name" '{target}/release'/"$name"
done
"#,
            target = target.display(),
            trace = self.path("trace").display(),
            control = self.path("control").display(),
            root = self.context.cwd.display(),
            stubs = self.path("stubs").display(),
        );
        executable(&self.path("tools/cargo"), &script);
    }

    fn workspace(&self) {
        let root = &self.context.cwd;
        write(
            &root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        );
        for (_, directory, package) in BINARIES {
            let member = root.join("crates").join(directory);
            write(
                &member.join("Cargo.toml"),
                &format!("[package]\nname = \"{package}\"\nversion = \"{VERSION}\"\n"),
            );
            write(&member.join("src/main.rs"), "fn main() {}\n");
        }
        write(&root.join(PIN), &identity().to_string());
        write(
            &root.join("crates/gcore/src/schema/assets.rs"),
            "// schema\n",
        );
        self.git(&["init", "-q"]);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "fixture"]);
    }

    fn git(&self, arguments: &[&str]) {
        let mut command = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.as_encoded_bytes().starts_with(b"GIT_") {
                command.env_remove(key);
            }
        }
        let output = command
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath="])
            .args(arguments)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(&self.context.cwd)
            .output()
            .expect("run git in the bench workspace");
        assert!(output.status.success(), "git {arguments:?}: {output:?}");
    }

    fn cutover(&self, arguments: &[&str], host: &BenchHost<'_>) -> OperatorOutput {
        let arguments: Vec<String> = arguments.iter().map(|&text| text.into()).collect();
        execute(&arguments, &self.context, host)
    }

    fn control(&self, name: &str, text: &str) {
        fs::write(self.path("control").join(name), text).expect("arm a bench control");
    }

    fn release(&self, name: &str) {
        fs::remove_file(self.path("control").join(name)).expect("disarm a bench control");
    }

    fn record(&self, line: &str) {
        let mut trace = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path("trace"))
            .expect("open the bench trace");
        writeln!(trace, "{line}").expect("write the bench trace");
    }

    /// The steps since the last call, in the order in which they ran.
    fn take_trace(&self) -> Vec<String> {
        let text = fs::read_to_string(self.path("trace")).unwrap_or_default();
        let _ = fs::remove_file(self.path("trace"));
        text.lines().map(str::to_owned).collect()
    }

    fn installed(&self, name: &str) -> Vec<u8> {
        fs::read(self.context.bin_dir.join(name)).expect("read an installed member")
    }

    fn built(&self, name: &str) -> Vec<u8> {
        fs::read(self.path("stubs").join(name)).expect("read a stub build")
    }

    fn inode(&self, name: &str) -> u64 {
        fs::metadata(self.context.bin_dir.join(name))
            .expect("inspect an installed member")
            .ino()
    }

    /// Every entry of the bin directory except the generation store, whose writability the
    /// retention check itself proves.
    fn bin_state(&self) -> BTreeMap<OsString, (u64, u32, Vec<u8>)> {
        fs::read_dir(&self.context.bin_dir)
            .expect("list the bin directory")
            .map(|entry| entry.expect("read a bin entry"))
            .filter(|entry| entry.file_name() != "generations")
            .map(|entry| {
                let metadata = entry.metadata().expect("inspect a bin entry");
                let bytes = if metadata.is_file() {
                    fs::read(entry.path()).expect("read a bin entry")
                } else {
                    Vec::new()
                };
                (entry.file_name(), (metadata.ino(), metadata.mode(), bytes))
            })
            .collect()
    }

    /// The retained generations that hold an old copy of the whole set.
    fn retained_sets(&self) -> usize {
        fs::read_dir(self.context.bin_dir.join("generations"))
            .expect("list the generation store")
            .map(|entry| entry.expect("read a generation").path())
            .filter(|generation| {
                SET_MEMBERS.iter().all(|name| {
                    fs::read_to_string(generation.join(name))
                        .is_ok_and(|text| text.contains(&format!("{name} {OLD_VERSION}")))
                })
            })
            .count()
    }

    /// A receipt that says the installed `name` came from another source at this version.
    fn foreign_receipt(&self, name: &str) {
        self.member(&self.context.bin_dir.join(name), name, VERSION);
        write_release_identity(
            &self.context.bin_dir,
            name,
            &ReleaseIdentity {
                artifact_sha256: "a".repeat(64),
                source_identity: "workspace:different-source".into(),
                version: VERSION.into(),
            },
        )
        .expect("write a foreign release receipt");
    }
}

/// The daemon side of a cutover, written into the bench's own trace.
struct BenchHost<'a> {
    bench: &'a Bench,
    /// Admission checks that pass before one refuses.
    admitted: Cell<usize>,
    protected: Option<&'static str>,
    stop: Option<&'static str>,
    started: &'a dyn Fn() -> Result<(), String>,
}

impl<'a> BenchHost<'a> {
    fn new(bench: &'a Bench) -> Self {
        Self {
            bench,
            admitted: Cell::new(usize::MAX),
            protected: None,
            stop: None,
            started: &|| Ok(()),
        }
    }
}

impl Host for BenchHost<'_> {
    /// `DATABASE_URL` is not set, so the catalog test must get the schema-test one.
    fn variable(&self, name: &str) -> Option<OsString> {
        (name == "GOBBY_SCHEMA_TEST_DATABASE_URL").then(|| SCHEMA_TEST_DATABASE.into())
    }

    fn admission(&self) -> Option<&'static str> {
        let Some(left) = self.admitted.get().checked_sub(1) else {
            return Some("spawned_agent_refused: bench seat");
        };
        self.admitted.set(left);
        None
    }

    fn protected_runs(&self, wait: bool) -> Result<(), String> {
        self.bench.record(&format!("protected-runs wait={wait}"));
        self.protected.map_or(Ok(()), |reason| Err(reason.into()))
    }

    fn stop(&self) -> Result<(), String> {
        self.bench.record("stop");
        self.stop.map_or(Ok(()), |reason| Err(reason.into()))
    }

    fn start(&self) -> Result<(), String> {
        self.bench.record("start");
        (self.started)()
    }
}

fn identity() -> Value {
    json!({
        "assets_root_hash": "root", "baseline_checksum": "base", "baseline_version": 1,
        "latest_checksum": "latest", "latest_version": 2, "runner_protocol": 3,
    })
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().expect("a bench file has a parent"))
        .expect("create a bench directory");
    fs::write(path, text).expect("write a bench file");
}

fn executable(path: &Path, script: &str) {
    fs::write(path, script).expect("write a bench executable");
    set_mode(path, 0o700);
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set a bench mode");
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read a stamp")).expect("parse a stamp")
}

#[derive(Deserialize)]
struct Golden {
    invocation: Invocation,
    response: Response,
}

#[derive(Deserialize)]
struct Invocation {
    argv: Vec<String>,
}

#[derive(Deserialize)]
struct Response {
    exit: i32,
    stdout: String,
    stderr: String,
}

#[test]
fn goldens_replay() {
    let mut bench = Bench::open();
    bench.context.cwd = bench.path("empty");
    let before = bench.bin_state();
    for text in [
        include_str!("../../../../../../tests/contracts/v3/cli_v1a_cutover_not_a_workspace.json"),
        include_str!(
            "../../../../../../tests/contracts/v3/cli_v1a_cutover_unknown_hold_token.json"
        ),
        include_str!("../../../../../../tests/contracts/v3/cli_v1a_cutover_unknown_option.json"),
    ] {
        let golden: Golden = serde_json::from_str(text).expect("parse a cutover golden");
        // Python 0.9.0 at the recorded head let CutoverError escape as a traceback. The native
        // verb prints the exception's message, as Python's own later `Error:` line does.
        let expected = match golden
            .response
            .stderr
            .rsplit_once("gobby.cli.cutover.CutoverError: ")
        {
            Some((_, message)) => format!(
                "Error: {}",
                message.replace("@root:cwd@", &bench.context.cwd.display().to_string())
            ),
            None => golden.response.stderr.clone(),
        };
        let actual = execute(
            &golden.invocation.argv[1..],
            &bench.context,
            &BenchHost::new(&bench),
        );
        assert_eq!(actual.stderr, expected, "{:?}", golden.invocation.argv);
        assert_eq!(actual.exit, golden.response.exit);
        assert_eq!(actual.stdout, golden.response.stdout);
        assert_eq!(
            bench.take_trace(),
            [""; 0],
            "a refused invocation runs nothing"
        );
    }
    assert_eq!(bench.bin_state(), before);
}

/// Runs one refusal and proves that the daemon was not stopped and no installed file changed.
fn refuses(bench: &Bench, arguments: &[&str], host: &BenchHost<'_>, expected: &str) -> Vec<String> {
    let before = bench.bin_state();
    let actual = bench.cutover(arguments, host);
    assert_eq!(actual.exit, 1, "{expected}: {}", actual.stderr);
    assert!(
        actual.stderr.contains(expected),
        "expected {expected:?}, got {:?}",
        actual.stderr
    );
    let trace = bench.take_trace();
    assert!(
        trace.iter().all(|step| step != "stop" && step != "start"),
        "{expected}: {trace:?}"
    );
    assert_eq!(bench.bin_state(), before, "{expected}");
    trace
}

#[test]
fn every_early_refusal_changes_nothing() {
    let bench = Bench::open();
    let host = || BenchHost::new(&bench);
    let refused =
        |arguments: &[&str], expected: &str| refuses(&bench, arguments, &host(), expected);
    let nothing = [""; 0];

    // Before the build.
    let seat = BenchHost {
        admitted: Cell::new(0),
        ..host()
    };
    let trace = refuses(
        &bench,
        &[],
        &seat,
        "Refusing to cut over: spawned_agent_refused",
    );
    assert_eq!(trace, nothing);

    bench.bootstrap(
        "datastore_mode: remote\nhub_daemon_url: http://127.0.0.1:39391\n",
        0o600,
    );
    assert_eq!(refused(&[], "datastore_mode: remote is a node"), nothing);
    bench.bootstrap("bind_host: 127.0.0.1\n", 0o600);

    // Only macOS signs, so only there is the signing key's file judged.
    if cfg!(target_os = "macos") {
        bench.bootstrap("bind_host: 127.0.0.1\n", 0o644);
        assert_eq!(refused(&[], "refusing to promote: "), nothing);
        bench.bootstrap("bind_host: 127.0.0.1\n", 0o600);
    }

    let pin = bench.context.cwd.join(PIN);
    let committed = fs::read(&pin).expect("read the bench pin");
    fs::remove_file(&pin).expect("remove the bench pin");
    assert_eq!(refused(&[], "schema identity pin is missing"), nothing);
    fs::write(&pin, "{}").expect("damage the bench pin");
    assert_eq!(
        refused(
            &["--allow-dirty"],
            "workspace schema identity pin is unreadable"
        ),
        nothing
    );
    assert_eq!(
        refused(&[], &format!("uncommitted schema inputs: {PIN}")),
        nothing
    );
    fs::write(&pin, committed).expect("restore the bench pin");

    set_mode(&bench.context.bin_dir, 0o777);
    assert_eq!(refused(&[], "writable only by its owner"), nothing);
    set_mode(&bench.context.bin_dir, 0o755);

    let mut absent = bench.context.clone();
    absent.bin_dir = bench.path("absent");
    let actual = execute(&[], &absent, &host());
    assert_eq!(actual.exit, 1);
    assert!(
        actual.stderr.contains("bin directory does not exist"),
        "{}",
        actual.stderr
    );
    assert_eq!(bench.take_trace(), nothing);
    assert!(!absent.bin_dir.exists());

    let store = bench.context.bin_dir.join("generations");
    let _ = fs::remove_dir_all(&store);
    fs::write(&store, "not a directory").expect("block the bench store");
    assert_eq!(refused(&[], "generation retention unavailable"), nothing);
    fs::remove_file(&store).expect("free the bench store");

    // The build. A failed shared build is tried again without gclient.
    bench.control("fail-gobby-code", "");
    assert_eq!(
        refused(&[], "release build failed: synthetic gobby-code failure"),
        [SHARED_BUILD, SET_BUILD]
    );
    bench.release("fail-gobby-code");
    bench.control("fail-gobby-mcp", "");
    assert_eq!(
        refused(
            &[],
            "gmcp release build failed: synthetic gobby-mcp failure"
        ),
        [SHARED_BUILD, GMCP_BUILD]
    );
    bench.release("fail-gobby-mcp");
    let built = [SHARED_BUILD, GMCP_BUILD, GTERM_BUILD];

    // Release admission of the set and of a companion.
    fs::create_dir_all(&store).expect("create the bench store");
    fs::write(
        store.join("state.json"),
        include_bytes!("../python_hold_state.json"),
    )
    .expect("write Python's hold");
    assert_eq!(refused(&[], "hold"), built);
    assert_eq!(refused(&["--hold-token", "another-token"], "hold"), built);
    fs::remove_dir_all(&store).expect("clear the bench store");
    let outgoing = bench.installed("gmcp");
    bench.foreign_receipt("gmcp");
    assert_eq!(
        refused(
            &[],
            "gmcp: changed or unverified source under installed version"
        ),
        built
    );
    fs::remove_file(bench.context.bin_dir.join(".gmcp-release-identity.json"))
        .expect("remove the foreign receipt");
    fs::write(bench.context.bin_dir.join("gmcp"), outgoing).expect("restore the old gmcp");

    // The candidate's start proof, then what holds a stop.
    bench.control("start-proof", "synthetic schema plan refusal");
    let trace = refused(&[], "refusing to promote: synthetic schema plan refusal");
    assert_eq!(trace[..3], built);
    assert_eq!(trace.len(), 4, "{trace:?}");
    bench.release("start-proof");

    let busy = BenchHost {
        protected: Some("a restart-protected cron run is active; re-run with --wait"),
        ..host()
    };
    let trace = refuses(&bench, &[], &busy, "a restart-protected cron run is active");
    assert_eq!(
        trace.last().map(String::as_str),
        Some("protected-runs wait=false")
    );
    let trace = refuses(
        &bench,
        &["--wait"],
        &busy,
        "a restart-protected cron run is active",
    );
    assert_eq!(
        trace.last().map(String::as_str),
        Some("protected-runs wait=true")
    );

    bench.control("handoff-guard", "synthetic pending handoff");
    let trace = refused(&[], "synthetic pending handoff; re-run with --wait");
    assert_eq!(trace.last().map(String::as_str), Some("handoff-guard"));
    let trace = refused(&["--wait"], "synthetic pending handoff");
    assert_eq!(
        trace.last().map(String::as_str),
        Some("handoff-guard --wait")
    );
    bench.release("handoff-guard");

    // The catalog proof, then the sources it was built from.
    for (control, expected) in [
        (
            "catalog-fails",
            "stale catalog manifest. Start the isolated test hub or set \
             GOBBY_SCHEMA_TEST_DATABASE_URL; regenerate stale catalog/identity carriers",
        ),
        (
            "catalog-runs-nothing",
            "mandatory catalog manifest freshness test did not run. Start the isolated test hub or \
             set GOBBY_SCHEMA_TEST_DATABASE_URL",
        ),
        (
            "source-changes",
            "gmcp: source changed during cutover; rebuild before promotion",
        ),
    ] {
        bench.control(control, "");
        let trace = refused(&[], expected);
        assert_eq!(trace.last().map(String::as_str), Some(CATALOG_TEST));
        bench.release(control);
    }
}

#[test]
fn a_refused_stop_or_admission_leaves_the_old_set() {
    let bench = Bench::open();
    let before = bench.bin_state();
    let host = BenchHost {
        stop: Some("the daemon identity changed before shutdown"),
        ..BenchHost::new(&bench)
    };
    let actual = bench.cutover(&[], &host);
    assert_eq!(actual.exit, 1);
    assert!(
        actual
            .stderr
            .contains("the daemon identity changed before shutdown"),
        "{}",
        actual.stderr
    );
    assert!(
        actual.stderr.contains("installed binaries unchanged"),
        "{}",
        actual.stderr
    );
    assert_eq!(bench.take_trace().last().map(String::as_str), Some("stop"));
    assert_eq!(bench.bin_state(), before);

    // Admission is asked again right before the stop.
    let host = BenchHost {
        admitted: Cell::new(1),
        ..BenchHost::new(&bench)
    };
    let expected = "refusing to promote: spawned_agent_refused: bench seat";
    let trace = refuses(&bench, &[], &host, expected);
    assert_eq!(trace.last().map(String::as_str), Some(CATALOG_TEST));

    // And after it. Nothing is promoted yet, so the old daemon returns.
    let host = BenchHost {
        admitted: Cell::new(2),
        ..BenchHost::new(&bench)
    };
    let actual = bench.cutover(&[], &host);
    assert_eq!(actual.exit, 1);
    assert!(
        actual.stderr.contains(
            "refusing to promote: spawned_agent_refused: bench seat; restarted the unchanged daemon"
        ),
        "{}",
        actual.stderr
    );
    let trace = bench.take_trace();
    assert!(
        trace.ends_with(&["stop".into(), "start".into()]),
        "{trace:?}"
    );
    assert_eq!(bench.bin_state(), before);
}

#[test]
fn a_cutover_promotes_the_whole_set() {
    let bench = Bench::open();
    let bin = &bench.context.bin_dir;
    let before: BTreeMap<_, _> = ["gcode", "gdaemon", "ghook", "gclient", "gmcp"]
        .map(|name| (name, bench.inode(name)))
        .into();
    let old_gmcp = bench.installed("gmcp");
    let check_start = || {
        for name in SET_MEMBERS {
            assert_eq!(bench.installed(name), bench.built(name), "{name}");
        }
        assert_eq!(read_json(&bin.join(IDENTITY_STAMP_NAME)), identity());
        assert_eq!(
            bench.installed("gmcp"),
            old_gmcp,
            "companions follow the start"
        );
        Ok(())
    };
    let host = BenchHost {
        started: &check_start,
        ..BenchHost::new(&bench)
    };

    let actual = bench.cutover(&[], &host);

    assert_eq!(actual.exit, 0, "{}", actual.stderr);
    assert!(
        actual.stdout.ends_with(
            "Cutover complete: gcode, gdaemon, ghook, schema pin, and daemon agree.\n\
             Promoted: gmcp, gterm.\ngclient matches this build.\n"
        ),
        "{}",
        actual.stdout
    );
    let trace = bench.take_trace();
    assert_eq!(trace[..3], [SHARED_BUILD, GMCP_BUILD, GTERM_BUILD]);
    let proof = &trace[3];
    for expected in [
        "start-proof ".to_owned(),
        format!("--checkout {}", bench.context.cwd.display()),
        format!(
            "--candidate {}",
            bench.context.cwd.join("target/release/gdaemon").display()
        ),
        format!("--expected-identity {}", identity()),
    ] {
        assert!(proof.contains(&expected), "{proof:?} lacks {expected:?}");
    }
    assert_eq!(
        trace[4..],
        [
            "protected-runs wait=false",
            "handoff-guard",
            CATALOG_TEST,
            "stop",
            "start"
        ]
    );

    for (name, _, _) in BINARIES {
        assert_eq!(bench.installed(name), bench.built(name), "{name}");
        if let Some(outgoing) = before.get(name) {
            assert_ne!(bench.inode(name), *outgoing, "{name} keeps its old inode");
        }
        let receipt = read_json(&bin.join(format!(".{name}-release-identity.json")));
        assert_eq!(receipt["version"], VERSION, "{name}");
        assert_eq!(
            receipt["source_identity"].as_str(),
            workspace_source_identity(&bench.context.cwd, name)
                .ok()
                .as_deref(),
            "{name}"
        );
        assert_eq!(
            fs::read_to_string(bin.join(format!(".{name}-version"))).ok(),
            Some(format!("{VERSION}\n")),
            "{name}"
        );
    }
    for name in SET_MEMBERS {
        let sidecar = read_json(&bin.join(format!(".{name}-install.json")));
        assert_eq!(sidecar["install_method"], "workspace-cutover", "{name}");
        assert_eq!(sidecar["installed_version"], VERSION, "{name}");
    }
    assert_eq!(read_json(&bin.join(IDENTITY_STAMP_NAME)), identity());
    assert_eq!(bench.retained_sets(), 1);
}

#[test]
fn a_failed_companion_keeps_the_daemon() {
    // gterm changes under the cutover's feet once the new daemon runs. This set is built into, and
    // promoted from, a configured directory.
    let mut bench = Bench::open();
    bench.context.cargo_target_dir = Some("configured".into());
    bench.cargo();
    let change_gterm = || {
        bench.foreign_receipt("gterm");
        Ok(())
    };
    let host = BenchHost {
        started: &change_gterm,
        ..BenchHost::new(&bench)
    };
    let actual = bench.cutover(&[], &host);
    let trace = bench.take_trace();
    assert_eq!(actual.exit, 0, "the daemon set is live: {}", actual.stderr);
    assert!(
        actual.stdout.ends_with(
            "Cutover set is live: gcode, gdaemon, ghook, schema pin, and daemon agree.\n\
             Promoted: gmcp.\ngclient matches this build.\n"
        ),
        "{}",
        actual.stdout
    );
    assert!(
        actual.stderr.contains("gterm was not promoted: "),
        "{}",
        actual.stderr
    );
    assert!(
        actual
            .stderr
            .contains("The daemon set is live; after resolving this, run `gobby install gterm`."),
        "{}",
        actual.stderr
    );
    assert!(
        trace.ends_with(&["stop".into(), "start".into()]),
        "{trace:?}"
    );
    for name in ["gcode", "gdaemon", "ghook", "gmcp", "gclient"] {
        assert_eq!(bench.installed(name), bench.built(name), "{name}");
    }
    let candidate = bench.context.cwd.join("configured/release/gdaemon");
    assert!(
        trace[3].contains(&format!("--candidate {}", candidate.display())),
        "{trace:?}"
    );
    assert!(!bench.context.cwd.join("target").exists());

    // An unbuilt gclient costs only gclient.
    let bench = Bench::open();
    let outgoing = bench.installed("gclient");
    bench.control("fail-gobby-client", "");
    let actual = bench.cutover(&[], &BenchHost::new(&bench));
    let trace = bench.take_trace();
    assert_eq!(actual.exit, 0, "the daemon set is live: {}", actual.stderr);
    assert_eq!(
        trace[..4],
        [SHARED_BUILD, SET_BUILD, GMCP_BUILD, GTERM_BUILD]
    );
    assert!(
        trace.ends_with(&["stop".into(), "start".into()]),
        "{trace:?}"
    );
    assert!(
        actual.stdout.ends_with("Promoted: gmcp, gterm.\n"),
        "{}",
        actual.stdout
    );
    assert!(
        actual
            .stderr
            .contains("gclient was not promoted: release build failed: synthetic gobby-client"),
        "{}",
        actual.stderr
    );
    assert!(
        actual.stderr.contains("run `gobby install gclient`."),
        "{}",
        actual.stderr
    );
    assert_eq!(bench.installed("gclient"), outgoing);
}

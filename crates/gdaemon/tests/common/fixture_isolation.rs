//! Isolation of the no-worker fixture child: the one builder every child goes through, the
//! temporary root it runs in, and the static check each test runs on the built command before it
//! spawns the child.
//!
//! `Command::get_envs` lists only the entries the builder set, never what a child inherits, so the
//! static check refuses an extra explicit entry and cannot prove isolation. The builder's
//! `env_clear()` does, which a child that prints its environment shows.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use gobby_core::bootstrap::{TlsMode, read_files_home_view_at, read_hub_database_bootstrap_file};
use gobby_core::project::find_project_root;
use gobby_test_support::hub_guard::TEST_HUB_PORTS;
use gobby_test_support::ports::{DaemonPorts, daemon_ports};
use serde_json::json;
use tempfile::TempDir;

/// The isolated test hubs' host.
pub const TEST_HUB_HOST: &str = "127.0.0.1";

/// The child's `PATH`: enough for the backend stand-in's `/bin/sh` and `/bin/sleep`.
pub const CHILD_PATH: &str = "/usr/bin:/bin";

/// A backend stand-in that leaves `backend-started` inside the root when it is spawned.
pub const BACKEND_COMMAND: &str =
    r#"["/bin/sh","-c","touch \"$GOBBY_HOME/backend-started\"; exec /bin/sleep 600"]"#;

/// Every environment entry a fixture child gets, and nothing else.
pub const ALLOWLIST: [&str; 6] = [
    "GOBBY_BACKEND_COMMAND",
    "GOBBY_HOME",
    "GOBBY_TEST_PROTECT",
    "HOME",
    "PATH",
    "TMPDIR",
];

/// The machine id the root's `machine_id` file holds.
pub const MACHINE_ID: &str = "21000000-0000-4000-8000-0000000000a7";

/// `dir` resolved to its physical path when no Gobby project lies above that path, otherwise
/// the project root found above it.
///
/// The project search walks parents lexically, so it runs on the physical path: a symlink in
/// `dir`'s lexical parents could otherwise hide a project above the directory a child runs in.
///
/// # Panics
///
/// When `dir` does not resolve to a physical path.
pub fn outside_any_project(dir: &Path) -> Result<PathBuf, PathBuf> {
    let physical = dir
        .canonicalize()
        .unwrap_or_else(|error| panic!("resolve {} to its physical path: {error}", dir.display()));
    match find_project_root(&physical) {
        Some(project) => Err(project),
        None => Ok(physical),
    }
}

/// The command for `program` with the environment cleared, then only `GOBBY_HOME` and `HOME` set
/// to `root`'s physical path, `TMPDIR` inside it, [`CHILD_PATH`] and `GOBBY_TEST_PROTECT=1`, and
/// that physical path as its working directory. Each caller adds the entries its child needs on
/// top.
///
/// # Panics
///
/// When a Gobby project lies above `root`'s physical path, or the child's `TMPDIR` cannot be
/// created.
pub fn isolated_command(program: &Path, root: &Path) -> Command {
    let root = outside_any_project(root).unwrap_or_else(|project| {
        panic!(
            "the child's directory {} lies under the Gobby project {}",
            root.display(),
            project.display()
        )
    });
    let tmp = root.join("tmp");
    std::fs::create_dir_all(&tmp).expect("create the child's TMPDIR inside the root");
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("GOBBY_HOME", &root)
        .env("HOME", &root)
        .env("TMPDIR", &tmp)
        .env("PATH", CHILD_PATH)
        .env("GOBBY_TEST_PROTECT", "1")
        .current_dir(&root);
    command
}

/// The command for `program` with the environment cleared, the allowlist set inside `root`, and
/// `root` as its working directory.
pub fn fixture_command(program: &Path, root: &Path) -> Command {
    let mut command = isolated_command(program, root);
    command.env("GOBBY_BACKEND_COMMAND", BACKEND_COMMAND);
    command
}

/// A temporary Gobby home for one fixture child: its bootstrap, `machine_id` and free ports.
pub struct FixtureRoot {
    pub dir: TempDir,
    /// `dir`'s physical path, the one the child runs at.
    physical: PathBuf,
    pub ports: DaemonPorts,
    /// The run URL's test hub port, which a relay dials.
    pub hub_port: u16,
    /// The port the bootstrap's database URL must name.
    pub database_port: u16,
    /// The run database's name.
    pub database_name: String,
}

impl FixtureRoot {
    /// A root whose bootstrap names `run_url`, a run database on the isolated test hub.
    pub fn new(run_url: &str) -> Self {
        Self::through(run_url, run_hub_port(run_url))
    }

    /// A root whose bootstrap names `run_url`'s database at `port` on loopback: the test hub's
    /// own port, or a test-owned listener (a relay to the test hub, or a refused port).
    pub fn through(run_url: &str, port: u16) -> Self {
        let hub_port = run_hub_port(run_url);
        let parsed: postgres::Config = run_url.parse().expect("the run URL parses");
        assert!(
            matches!(parsed.get_hosts(), [postgres::config::Host::Tcp(host)] if host == TEST_HUB_HOST),
            "the run database is on loopback"
        );
        let database_name = parsed.get_dbname().expect("the run URL names a database");
        let dir = TempDir::new().expect("a temporary root");
        let physical = dir
            .path()
            .canonicalize()
            .expect("the temporary root's physical path");
        let ports = daemon_ports(20)
            .expect("pick free ports")
            .expect("a free port layout");
        let root = Self {
            dir,
            physical,
            ports,
            hub_port,
            database_port: port,
            database_name: database_name.to_owned(),
        };
        std::fs::write(root.path().join("machine_id"), MACHINE_ID).expect("write machine_id");
        // An installed local owner's files_home exists; the `_personal` step refuses a missing one.
        std::fs::create_dir(root.files_home()).expect("create files_home inside the root");
        let url = run_url.replacen(&format!(":{hub_port}/"), &format!(":{port}/"), 1);
        root.write_bootstrap(&url, &root.files_home());
        root
    }

    /// The root's physical path, which the builder gives the child.
    pub fn path(&self) -> &Path {
        &self.physical
    }

    pub fn files_home(&self) -> PathBuf {
        self.path().join("files")
    }

    pub fn bootstrap_path(&self) -> PathBuf {
        self.path().join("bootstrap.yaml")
    }

    /// Writes the bootstrap as JSON, which is YAML.
    pub fn write_bootstrap(&self, database_url: &str, files_home: &Path) {
        let bootstrap = json!({
            "hub_backend": "postgres",
            "database_url": database_url,
            "daemon_port": self.ports.http,
            "websocket_port": self.ports.websocket,
            "bind_host": "127.0.0.1",
            "files_home": files_home.display().to_string(),
            "front_door": {"enabled": true, "routes": {"startup_progress": "native"}},
            "datastore_mode": "local",
        });
        gobby_core::durable_file::durable_replace(
            &self.bootstrap_path(),
            bootstrap.to_string().as_bytes(),
            0o600,
        )
        .expect("write the bootstrap");
    }
}

/// The run URL's port, which must belong to an isolated test hub.
fn run_hub_port(run_url: &str) -> u16 {
    let parsed: postgres::Config = run_url.parse().expect("the run URL parses");
    match parsed.get_ports() {
        [port] if TEST_HUB_PORTS.contains(port) => *port,
        ports => {
            panic!("the run database must be on an isolated test hub; its ports are {ports:?}")
        }
    }
}

fn explicit(command: &Command, key: &str) -> Option<PathBuf> {
    command
        .get_envs()
        .find(|(name, _)| *name == OsStr::new(key))
        .and_then(|(_, value)| value.map(PathBuf::from))
}

/// Panics unless `command` and the bootstrap it will read stay inside `root`: the explicit
/// environment is exactly [`ALLOWLIST`] with every path under the root, the working directory is
/// the root, the bootstrap's files_home is under the root, its database is the run database on
/// loopback at the root's port, and its bind host and ports are the root's.
pub fn assert_fixture_isolation(root: &FixtureRoot, command: &Command) {
    let base = root.path();
    let keys: BTreeSet<String> = command
        .get_envs()
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .collect();
    let allowed: BTreeSet<String> = ALLOWLIST.iter().map(|key| (*key).to_owned()).collect();
    assert_eq!(
        keys, allowed,
        "the child's explicit environment is the allowlist"
    );
    for key in ["GOBBY_HOME", "HOME"] {
        assert_eq!(
            explicit(command, key).as_deref(),
            Some(base),
            "{key} is the root"
        );
    }
    let tmp = explicit(command, "TMPDIR").expect("TMPDIR is set");
    assert!(tmp.starts_with(base), "TMPDIR is inside the root");
    assert_eq!(
        explicit(command, "PATH").as_deref(),
        Some(Path::new(CHILD_PATH))
    );
    assert_eq!(
        explicit(command, "GOBBY_TEST_PROTECT").as_deref(),
        Some(Path::new("1"))
    );
    assert_eq!(
        explicit(command, "GOBBY_BACKEND_COMMAND").as_deref(),
        Some(Path::new(BACKEND_COMMAND)),
        "the backend is the marker stand-in"
    );
    assert_eq!(
        command.get_current_dir(),
        Some(base),
        "the child runs in the root"
    );

    let bootstrap_path = base.join("bootstrap.yaml");
    assert!(
        bootstrap_path.starts_with(base),
        "the bootstrap is inside the root"
    );
    // Read as the daemon reads it: a boot that adopted a local API key rewrote it as YAML.
    let view = read_files_home_view_at(&bootstrap_path).expect("the bootstrap's files_home view");
    let files_home = view.files_home.expect("files_home is set");
    assert!(
        files_home.starts_with(base),
        "files_home is inside the root"
    );
    let bootstrap = read_hub_database_bootstrap_file(&bootstrap_path)
        .expect("the bootstrap parses")
        .expect("the bootstrap exists");
    let url = bootstrap
        .database_url
        .as_deref()
        .expect("database_url is set");
    let parsed: postgres::Config = url.parse().expect("the database URL parses");
    assert!(
        matches!(parsed.get_hosts(), [postgres::config::Host::Tcp(host)] if host == TEST_HUB_HOST),
        "the database is on loopback"
    );
    assert_eq!(
        parsed.get_ports(),
        [root.database_port],
        "the database is at the root's port"
    );
    assert_eq!(parsed.get_dbname(), Some(root.database_name.as_str()));
    assert_eq!(bootstrap.bind_host, "127.0.0.1");
    assert_eq!(bootstrap.daemon_port, root.ports.http);
    assert_eq!(bootstrap.websocket_port, root.ports.websocket);
    assert_eq!(
        bootstrap.front_door.tls.mode,
        TlsMode::Off,
        "no TLS path is read"
    );
}

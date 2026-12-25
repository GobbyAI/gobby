//! The sealed CLI observer.
//!
//! A CLI case runs its entry point only against the daemon its replay names in
//! [`Transports::cli_daemon_url`]. The run gets a temporary home of its own holding a
//! `bootstrap.yaml` bound to that daemon, `HOME` and `GOBBY_HOME` set to that home, and
//! `GOBBY_DAEMON_URL` set to the daemon, so neither the variable nor the bootstrap file can lead
//! the CLI to the operator daemon's ports. With no daemon named (the self-replay), the case
//! is answered from its recording, as the HTTP stub target answers an HTTP case, and nothing runs.
//!
//! The bootstrap is written owner-only (0600), since it holds the run database URL with its
//! credentials, and names the keys the shared `tests/contracts/cli_sealed_bootstrap.json` pins for
//! both sandboxes: `bind_host` (`127.0.0.1`, whatever loopback host the daemon URL names),
//! `daemon_port`, `files_home` (the home's `files` directory, created
//! with the home) and `database_url`, the replay target's run database
//! ([`Transports::cli_database_url`]), whose name and hub user are aliased in the run's output as
//! the Python recorder aliases them.
//!
//! Before the child starts, the case passes the CLI send policy (`cli_send_policy`), the same
//! policy file and rules the Python recorder applies, and the child runs the policy's expanded
//! argv: `@root:home@`, `@root:cwd@` and `@run:database_url@` become the sealed home, the sealed
//! cwd and the run database. With no run database, a case naming `@run:database_url@` or any
//! database URL or DSN argument is refused by the policy, as the Python `send_cli` refuses it,
//! and every other case is refused after it, since every sealed bootstrap names a run database. A
//! refused case starts no child and is a shape error that names the case and the reason.
//!
//! The child runs in the CLI sandbox as the Python recorder runs it (`cli_sandbox`): a stub-first
//! `PATH` whose external tools resolve to argv-capturing stubs, and the case's `timeout_s`, whose
//! expiry kills the child's process group and comes back as a timed-out run. The home holds the
//! checkout's own gdaemon at `.gobby/bin/gdaemon` and, as the same file, at `bin/gdaemon` (where
//! the CLI's install check looks), its isolated daemon's `machine_id`, and, through
//! [`run_sealed_with_envelope`], that daemon's envelope key as its own `.secret_kek`; and the
//! checkout, its venv and the interpreter prefix are aliased in the run's output as
//! `@root:checkout@`, `@root:venv@` and `@root:interpreter@`.
//!
//! A run against a named daemon is compared on what it did (`live`): its `db_delta` is read from
//! the run database before the child starts and after it exits, and its `external_argv` is the
//! aliased stub capture of the tools the side effect names. A run database that cannot be read, a
//! `cli_files_write` capture root that is not canonical before or after the child, or a side
//! effect on a channel with no live capture fails the case loudly. Each `cli_files_write` entry
//! is the run's own capture (`files`): the files and empty directories its glob selects under its
//! checked root, snapshotted before the child starts and after it exits.
//!
//! The sealed run mirrors the Python recorder's sandbox layout: a temporary root holding `home`
//! and `cwd`, with the CLI started in the case's cwd fixture (`cwd`): that empty `cwd`, or a fresh
//! git repository or synthetic pack archive directory under the home. A `project` fixture is
//! refused, because a replay target has no family project. Its stdout and stderr come back with
//! that root, its home and cwd, an archive fixture's archive (`@root:archive@`), the daemon's
//! port, and the ids, timestamps and SHAs they print aliased (`text_alias`), as the recorder
//! aliases them, so the recording and the run compare equal. The child runs under
//! `GOBBY_TEST_PROTECT=1` with the isolated-home marker `GOBBY_E2E_ISOLATED_HOME` naming the
//! sealed home, the env the shared `tests/contracts/cli_child_env.json` pins for both sandboxes,
//! so the CLI's daemon stop reads pid files only under that home, never sweeps for daemons or asks
//! the service manager, and signals a pid only while it holds the sealed home's daemon lock.
//!
//! The child's provider calls go through a provider edge (`cli_sandbox`'s `edge`), as the Python
//! sandbox's go through the run's: its proxy and trust-root variables name the edge, and loopback
//! stays direct. A replay scripts no provider reply, so its edge is a closed one the run owns, and
//! a child that reached a provider host through it fails its case closed, naming both.

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;

#[cfg(unix)]
use gobby_test_support::hub_guard::{
    HARNESS_DATABASE_PREFIX, check_derived_url_with_env, run_database_pid,
};
use serde_json::Value;
#[cfg(unix)]
use serde_json::json;

#[path = "cli_observe/archive.rs"]
mod archive;
#[cfg(all(test, unix))]
#[path = "cli_observe/bootstrap_tests.rs"]
mod bootstrap_tests;
#[path = "cli_observe/cwd.rs"]
mod cwd;
#[cfg(test)]
#[path = "cli_observe/cwd_tests.rs"]
mod cwd_tests;
#[cfg(all(test, unix))]
#[path = "cli_observe/env_tests.rs"]
mod env_tests;
#[cfg(unix)]
#[path = "cli_observe/files.rs"]
mod files;
#[path = "cli_observe/live.rs"]
mod live;
#[cfg(test)]
#[path = "cli_observe/live_tests.rs"]
mod live_tests;
#[cfg(all(test, unix))]
#[path = "cli_observe/sealed_home_tests.rs"]
mod sealed_home_tests;

#[cfg(unix)]
use super::cli_sandbox::{
    ChildRelay, CliEdge, ClosedEdge, captured_argv, edge_env, host_roots, install_gdaemon,
    invocation_timeout, run_with_timeout, sealed_envelope_key, stub_path, uninstall_case_home,
    write_machine_id, write_private,
};
#[cfg(unix)]
use super::cli_send_policy::{
    POLICY_PATH, RESET_SERVICE_START_KEY, SendRoots, case_document, check_cli_send, load_cli_policy,
};
use super::corpus::Case;
use super::db_delta::Row;
use super::differential::Observation;
use super::normalize::Window;
#[cfg(unix)]
use super::text_alias::{alias_external_argv, alias_response, run_text, with_run_database};
use super::{
    DriverError, Transports, expanded, recorded_response, self_db_delta, self_side_effects, shape,
};

/// A CLI child's output, captured side effects and launch witness.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct CliRun {
    pub response: Value,
    #[cfg(unix)]
    pub timed_out: bool,
    pub external_argv: Vec<Value>,
    pub file_effects: Vec<(usize, Value)>,
    pub db_snapshots: Vec<(Vec<Row>, Vec<Row>)>,
    pub witness: Option<RunWitness>,
}

/// The operator daemon's ports (HTTP, WebSocket, UI), which no replay may name: the Python
/// recorder's `OPERATOR_PORTS`.
const OPERATOR_DAEMON_PORTS: [u16; 3] = [60_887, 60_888, 60_889];

/// The hosts a replay's daemon URL may name: loopback only. A bracketed IPv6 host is not a plain
/// name, so `::1` never reaches this check.
const LOOPBACK_HOSTS: [&str; 2] = ["127.0.0.1", "localhost"];

/// The run database a replay target names: none.
#[cfg(unix)]
pub(super) const NO_RUN_DATABASE: &str = "";

/// Observe a CLI case: the run against the named daemon, or the recording when none is named.
pub(super) fn observe_cli(
    case: &Case,
    window: &Window,
    transports: &Transports,
) -> Result<Observation, DriverError> {
    match transports.cli_daemon_url.as_deref() {
        None => Ok(Observation {
            response: expanded(recorded_response(case)?, window),
            db_delta: self_db_delta(case, window)?,
            side_effects: self_side_effects(case, window)?,
        }),
        Some(url) => {
            let run = run_sealed_with_database(
                case,
                &transports.gobby,
                url,
                transports.cli_database_url.as_deref(),
            )?;
            live_observation(case, run, window)
        }
    }
}

/// What one sealed child did: its response, the row changes between its table snapshots, and
/// each declared side effect from that child's own capture.
pub(super) fn live_observation(
    case: &Case,
    run: CliRun,
    window: &Window,
) -> Result<Observation, DriverError> {
    Ok(Observation {
        db_delta: live::db_delta(case, &run.db_snapshots, window)?,
        side_effects: live::side_effects(case, &run.external_argv, &run.file_effects)?,
        response: run.response,
    })
}

/// Proof that a sealed run started a real child of `binary` and that `run_with_timeout` returned
/// its result. Only [`sealed`] makes one, so no capture, recording or child output can supply it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct RunWitness {
    binary: PathBuf,
    sealed_home: PathBuf,
}

impl RunWitness {
    /// The canonical entry point the run launched.
    pub(super) fn binary(&self) -> &Path {
        &self.binary
    }

    /// The run's sealed home, removed with its sandbox before the run returned.
    pub(super) fn sealed_home(&self) -> &Path {
        &self.sealed_home
    }
}

/// The loopback host and port of a daemon URL `http(s)://<host>:<port>[/]`. The host must be a
/// plain name or address, and the port must be explicit and not the operator daemon's default.
/// The sealed bootstrap names the port; its `bind_host` is always [`SEALED_BIND_HOST`].
fn daemon_endpoint(url: &str) -> Result<(&str, u16), DriverError> {
    let authority = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .map(|rest| rest.trim_end_matches('/'))
        .ok_or_else(|| {
            shape(format!(
                "the CLI daemon URL {url:?} is not an http(s) origin"
            ))
        })?;
    let (host, port) = authority
        .rsplit_once(':')
        .ok_or_else(|| shape(format!("the CLI daemon URL {url:?} names no port")))?;
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == '-';
    if host.is_empty() || !host.chars().all(plain) {
        return Err(shape(format!(
            "the CLI daemon URL {url:?} has a host that is not a plain name or address"
        )));
    }
    if !LOOPBACK_HOSTS.contains(&host) {
        return Err(shape(format!(
            "the CLI daemon URL {url:?} is not on a loopback host"
        )));
    }
    let port: u16 = port
        .parse()
        .map_err(|_| shape(format!("the CLI daemon URL {url:?} has no numeric port")))?;
    if OPERATOR_DAEMON_PORTS.contains(&port) {
        return Err(shape(format!(
            "the CLI daemon URL {url:?} names an operator daemon port (its default port \
             60887, or 60888 or 60889)"
        )));
    }
    Ok((host, port))
}

/// Admit only a per-run harness database on the isolated test hub, as Python's
/// `_check_run_database` does, before the sealed bootstrap names it or a snapshot dials it. The
/// guard reads an empty env, because the CLI child's env is built from nothing. A refusal never
/// shows the URL, which holds the hub credentials.
#[cfg(unix)]
fn check_run_database(database_url: &str) -> Result<(), String> {
    let config: postgres::Config = database_url
        .parse()
        .map_err(|_| "is not a postgres URL".to_owned())?;
    let dbname = config.get_dbname().unwrap_or_default();
    if run_database_pid(dbname, HARNESS_DATABASE_PREFIX).is_none() {
        return Err(format!("{dbname:?} is not a per-run harness database"));
    }
    check_derived_url_with_env(database_url, dbname, None, &|_| None)
        .map_err(|error| format!("is not on the isolated test hub: {error}"))
}

/// The CLI entry point, resolved once before the run: a missing file is a typed error that names
/// the case, the path and the command that creates it.
#[cfg(unix)]
fn resolved_binary(case: &Case, binary: &Path) -> Result<PathBuf, DriverError> {
    binary
        .canonicalize()
        .ok()
        .filter(|path| path.is_file())
        .ok_or_else(|| DriverError::MissingCli {
            case: case.name.clone(),
            path: binary.to_path_buf(),
        })
}

/// The absent path that keeps `binary` from running in `cwd`: `binary` itself, or the interpreter
/// its `#!` line names (a venv entry point whose interpreter is gone). A bare-name interpreter is
/// checked against `cwd`, the child's working directory, where the kernel resolves it, and is
/// named as the `#!` line spells it. `None` when neither is found absent; a not-found spawn then
/// names `binary`.
#[cfg(unix)]
fn missing_entry_point(binary: &Path, cwd: &Path) -> Option<PathBuf> {
    if !binary.exists() {
        return Some(binary.to_path_buf());
    }
    let text = std::fs::read(binary).ok()?;
    let line = text
        .split(|byte| *byte == b'\n')
        .next()?
        .strip_prefix(b"#!")?;
    let interpreter = String::from_utf8_lossy(line);
    let interpreter = Path::new(interpreter.split_whitespace().next()?);
    (!cwd.join(interpreter).exists()).then(|| interpreter.to_path_buf())
}

/// Run the case as [`run_sealed_with_database`] does, with its child's provider calls routed
/// through `edge`. Any provider hit of the child's without a scripted reply fails the case; one the
/// daemon sends through the same edge while the child runs does not.
#[cfg(unix)]
pub(super) fn run_sealed_through(
    case: &Case,
    binary: &Path,
    url: &str,
    database_url: Option<&str>,
    edge: &CliEdge,
) -> Result<CliRun, DriverError> {
    sealed(case, binary, url, database_url, Some(edge), None, None)
}

/// Run the case's argv in a sealed home bound to the daemon at `url` and the replay target's run
/// database `database_url`: its exit, stdout and stderr, whether its timeout expired, and the
/// calls its stubbed tools captured, each aliased for the run and its account uid. With no run
/// database the case is refused before the CLI runs, since every sealed bootstrap names one.
///
/// The child's provider calls go through a [`ClosedEdge`] the run owns, since a replay scripts no
/// provider reply: a child that reached any provider host, whatever its exit, fails the case
/// closed with a shape error naming the case and the hosts.
#[cfg(unix)]
pub(super) fn run_sealed_with_database(
    case: &Case,
    binary: &Path,
    url: &str,
    database_url: Option<&str>,
) -> Result<CliRun, DriverError> {
    sealed(case, binary, url, database_url, None, None, None)
}

#[cfg(not(unix))]
pub(super) fn run_sealed_with_database(
    _: &Case,
    _: &Path,
    _: &str,
    _: Option<&str>,
) -> Result<CliRun, DriverError> {
    Err(DriverError::UnsupportedSealedCli)
}

/// Run `case` as [`run_sealed_with_database`] does, with the target daemon's operator key staged
/// as the sealed bootstrap's `api_key`, as the Python recorder stages its run's credential.
#[cfg(unix)]
pub(super) fn run_sealed_native(
    case: &Case,
    binary: &Path,
    url: &str,
    database_url: &str,
    api_key: &str,
) -> Result<CliRun, DriverError> {
    sealed(
        case,
        binary,
        url,
        Some(database_url),
        None,
        None,
        Some(api_key),
    )
}

#[cfg(not(unix))]
pub(super) fn run_sealed_native(
    _: &Case,
    _: &Path,
    _: &str,
    _: &str,
    _: &str,
) -> Result<CliRun, DriverError> {
    Err(DriverError::UnsupportedSealedCli)
}

/// Run the case as [`run_sealed_with_database`] does, with the replay target daemon's envelope key
/// file `envelope_key`, which the sealed home holds as its own owner-only `.secret_kek` copy, so
/// the CLI unwraps the secret store's data key its daemon wrapped. A key path that is a link, is
/// no regular file or lies under the account's home is refused before anything is written.
#[cfg(unix)]
pub(super) fn run_sealed_with_envelope(
    case: &Case,
    binary: &Path,
    url: &str,
    database_url: Option<&str>,
    envelope_key: &Path,
) -> Result<CliRun, DriverError> {
    sealed(
        case,
        binary,
        url,
        database_url,
        None,
        Some(envelope_key),
        None,
    )
}

/// The `bind_host` every sealed bootstrap names, the value the shared sealed bootstrap file pins,
/// whatever loopback host the daemon URL names.
#[cfg(unix)]
const SEALED_BIND_HOST: &str = "127.0.0.1";

/// The envelope key file a home's secret store loads.
#[cfg(unix)]
const ENVELOPE_KEY_NAME: &str = ".secret_kek";

/// The `bootstrap.yaml` text of a sealed home: each key the shared sealed bootstrap file pins,
/// its values written as YAML double-quoted scalars so no path or URL can change their shape.
#[cfg(unix)]
fn sealed_bootstrap(
    port: u16,
    files_home: &Path,
    database_url: &str,
    api_key: Option<&str>,
) -> String {
    let quoted = |text: &str| Value::String(text.to_owned()).to_string();
    let mut bootstrap = format!(
        "bind_host: {SEALED_BIND_HOST}\ndaemon_port: {port}\nfiles_home: {}\ndatabase_url: {}\n",
        quoted(&files_home.to_string_lossy()),
        quoted(database_url),
    );
    if let Some(api_key) = api_key {
        bootstrap.push_str(&format!("api_key: {}\n", quoted(api_key)));
    }
    bootstrap
}

/// The sealed run, through `edge` when given, else through a closed edge of its own, with the
/// home holding `envelope_key` as its own `.secret_kek` when one is given.
#[cfg(unix)]
fn sealed(
    case: &Case,
    binary: &Path,
    url: &str,
    database_url: Option<&str>,
    edge: Option<&CliEdge>,
    envelope_key: Option<&Path>,
    api_key: Option<&str>,
) -> Result<CliRun, DriverError> {
    let invocation = case
        .invocation
        .as_ref()
        .ok_or_else(|| shape(format!("{} has no invocation", case.name)))?;
    let stdin = invocation["stdin"].as_str();
    let timeout_s =
        invocation_timeout(invocation).map_err(|error| shape(format!("{}: {error}", case.name)))?;
    let policy = load_cli_policy(Path::new(POLICY_PATH))
        .map_err(|error| shape(format!("{}: {error}", case.name)))?;
    let (_, port) = daemon_endpoint(url)?;
    let binary = resolved_binary(case, binary)?;
    let envelope = envelope_key
        .map(sealed_envelope_key)
        .transpose()
        .map_err(|error| shape(format!("{}: {error}", case.name)))?;
    let sandbox = tempfile::Builder::new()
        .prefix("gobby-cli-sandbox-")
        .tempdir()
        .map_err(DriverError::Io)?;
    let root = sandbox.path().canonicalize().map_err(DriverError::Io)?;
    let home = root.join("home");
    let cwd = root.join("cwd");
    let files_home = home.join("files");
    for directory in [&home, &files_home, &cwd] {
        std::fs::create_dir(directory).map_err(DriverError::Io)?;
    }
    // The case's cwd fixture: the empty cwd, or a fresh git repository under the home.
    let cwd = cwd::case_cwd(case, &home, &cwd).map_err(shape)?;
    let roots = SendRoots {
        home: &home,
        cwd: &cwd,
        database_url: database_url.unwrap_or(NO_RUN_DATABASE),
    };
    let sent = check_cli_send(&case_document(case), &roots, &policy)
        .map_err(|refused| shape(refused.to_string()))?;
    let database_url = database_url.filter(|url| !url.is_empty()).ok_or_else(|| {
        shape(format!(
            "{}: the replay target names no run database, which every sealed CLI bootstrap names",
            case.name
        ))
    })?;
    check_run_database(database_url)
        .map_err(|detail| shape(format!("{}: the run database {detail}", case.name)))?;
    // The bootstrap holds the run database URL with its credentials, and a native run's staged
    // operator key, so it is owner-only.
    write_private(
        &home.join("bootstrap.yaml"),
        sealed_bootstrap(port, &files_home, database_url, api_key).as_bytes(),
    )
    .map_err(DriverError::Io)?;
    install_gdaemon(&home).map_err(|error| shape(format!("{}: {error}", case.name)))?;
    if let Some(envelope) = &envelope {
        write_private(&home.join(ENVELOPE_KEY_NAME), envelope).map_err(DriverError::Io)?;
    }
    write_machine_id(&home).map_err(|error| shape(format!("{}: {error}", case.name)))?;
    uninstall_case_home(&home, invocation)
        .map_err(|error| shape(format!("{}: {error}", case.name)))?;
    if invocation[RESET_SERVICE_START_KEY].as_bool() == Some(true) {
        for name in ["gobby.pid.lock", "gobby.pid.service-nonce"] {
            match std::fs::remove_file(home.join(name)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(DriverError::Io(error)),
            }
        }
    }
    cwd::stage_transcript_archive(&home, invocation)
        .map_err(|error| shape(format!("{}: {error}", case.name)))?;
    cwd::stage_aged_build_cache(&home, invocation)
        .map_err(|error| shape(format!("{}: {error}", case.name)))?;
    let path = stub_path(&root).map_err(|error| shape(format!("{}: {error}", case.name)))?;
    // The timeout notice names the case's raw argv, as the Python recorder's does.
    let raw_argv: Vec<String> = invocation["argv"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let mut roots = json!({
        "sandbox": root.to_string_lossy(),
        "home": home.to_string_lossy(),
        "cwd": cwd.to_string_lossy(),
    });
    for (name, path) in host_roots().map_err(|error| error.into_driver_error(&case.name))? {
        roots[name] = Value::String(path);
    }
    if let Some(archive) = cwd::archive_path(case, &cwd).map_err(shape)? {
        roots["archive"] = Value::String(archive.to_string_lossy().into_owned());
    }
    let run = run_text(&roots, &json!({"daemon": port}))
        .and_then(|run| with_run_database(run, database_url))
        .map_err(|error| shape(format!("{}: {error}", case.name)))?;
    let mut command = Command::new(&binary);
    command
        .args(&sent.argv)
        .env_clear()
        .current_dir(&cwd)
        .env("HOME", &home)
        .env("GOBBY_HOME", &home)
        .env("GOBBY_DAEMON_URL", url)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("GOBBY_E2E_ISOLATED_HOME", &home)
        .env("PATH", path);
    let closed;
    let routed = match edge {
        Some(edge) => edge,
        None => {
            closed = ClosedEdge::start(&root)
                .map_err(|error| shape(format!("{}: {error}", case.name)))?;
            closed.edge()
        }
    };
    let edge_error = |error| shape(format!("{}: {error}", case.name));
    let (edge_case, earlier) = routed.start_case().map_err(edge_error)?;
    // The child's own relay tells its edge hosts from the ones its daemon asks for meanwhile.
    let relay =
        ChildRelay::start(routed).map_err(|error| shape(format!("{}: {error}", case.name)))?;
    command.envs(edge_env(relay.edge()));
    let capture_roots = live::capture_roots(case, &home, &cwd)?;
    live::check_capture_roots(case, &capture_roots, "before the child started")?;
    let file_captures = files::arm(case, &home, &cwd)?;
    let tables_before = live::snapshot_tables(case, database_url)?;
    // A not-found spawn of a present entry point is an absent `#!` interpreter.
    let ran = run_with_timeout(command, stdin, timeout_s, &raw_argv).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            DriverError::MissingCli {
                case: case.name.clone(),
                path: missing_entry_point(&binary, &cwd).unwrap_or_else(|| binary.clone()),
            }
        } else {
            DriverError::Io(error)
        }
    })?;
    let child_hosts = relay.hosts().map_err(edge_error)?;
    drop(relay);
    let mut reached = routed.unscripted_since(earlier).map_err(edge_error)?;
    reached.retain(|host| child_hosts.contains(host));
    drop(edge_case);
    if !reached.is_empty() {
        return Err(shape(format!(
            "{}: the CLI child reached the provider host(s) {reached:?} through the run's \
             provider edge, and no edge script answers them",
            case.name
        )));
    }
    live::check_capture_roots(case, &capture_roots, "after the child exited")?;
    let tables_after = live::snapshot_tables(case, database_url)?;
    let calls = captured_argv(&root).map_err(|error| shape(format!("{}: {error}", case.name)))?;
    // The sandbox root was created by this run, so it is owned by the account the child ran as.
    let account_uid = std::fs::metadata(&root).map_err(DriverError::Io)?.uid();
    Ok(CliRun {
        response: alias_response(&ran.response, &run),
        timed_out: ran.timed_out,
        external_argv: alias_external_argv(&calls, &run, account_uid),
        file_effects: file_captures
            .into_iter()
            .map(files::Capture::drain)
            .collect::<Result<_, _>>()?,
        db_snapshots: tables_before.into_iter().zip(tables_after).collect(),
        // `run_with_timeout` returned this binary's child result; the home goes with `sandbox`.
        witness: Some(RunWitness {
            binary,
            sealed_home: home,
        }),
    })
}

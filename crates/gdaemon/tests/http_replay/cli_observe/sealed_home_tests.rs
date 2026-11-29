//! The sealed CLI home beside its bootstrap keys, as the Python sandbox seals it
//! (`tests/contracts/test_cli_sealed_home.py`, and `test_recorder_v3_cli.py` for the bootstrap's
//! mode and host).
//!
//! - The bootstrap holds the run database URL with its credentials, so it is owner-only (0600).
//! - Its `bind_host` is `127.0.0.1`, the value the shared `cli_sealed_bootstrap.json` pins,
//!   whatever loopback host the daemon URL names.
//! - The home holds its daemon's envelope key as its own owner-only `.secret_kek`, the file the
//!   CLI's secret store loads, so `gobby secrets` unwraps the data key its daemon wrapped. A key
//!   path that is a link is refused before the CLI runs.
//! - The CLI's install check looks for `GOBBY_HOME/bin/gdaemon`, while its native binary resolver
//!   looks under `GOBBY_NATIVE_BIN_DIR`, else `HOME/.gobby/bin` (`gobby.utils.native_bin`). Both
//!   name the one gdaemon the home holds, inside the run root, and the home's gdaemon is never
//!   installed through a bin directory that leads out of it.
//!
//! The probes are POSIX `sh` scripts that use shell builtins and `/bin/ls`. They never print the
//! run database URL or an envelope key, only whether the home holds what they expect.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::super::PROBE_RUN_DATABASE_URL;
use super::super::corpus::{Case, parse_case};
use super::super::v3_case;

/// A loopback daemon URL away from the operator's ports. The probes never dial it.
const TARGET_URL: &str = "http://127.0.0.1:39120";

/// A loopback daemon URL whose host is not `127.0.0.1`. The probes never dial it.
const LOCALHOST_URL: &str = "http://localhost:39120";

/// The envelope key file a home's secret store loads.
const ENVELOPE_KEY_NAME: &str = ".secret_kek";

fn schema_help() -> Case {
    let (value, _) = v3_case("cli_schema_help.json");
    parse_case(&value).expect("the cli case loads")
}

/// Writes an executable `gobby` stand-in under `dir` with `body` as its script.
fn probe(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("gobby-sealed-home-probe");
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write probe");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod probe");
    path
}

/// A probe line printing `name=<mode>` for the file `path`, as `ls -ln` spells the mode.
fn mode_line(name: &str, path: &str) -> String {
    format!("set -- $(/bin/ls -ln \"{path}\")\nprintf '{name}=%s\\n' \"$1\"\n")
}

/// The value of the first `key=value` line of `stdout` naming `key`.
fn field(stdout: &str, key: &str) -> Option<String> {
    stdout
        .lines()
        .filter_map(|line| line.split_once('='))
        .find(|(name, _)| *name == key)
        .map(|(_, value)| value.to_owned())
}

/// Whether `ls -ln` printed an owner-only regular file, whatever attribute marker follows.
fn owner_only(mode: Option<&str>) -> bool {
    mode.and_then(|mode| mode.get(..10)) == Some("-rw-------")
}

/// A synthetic envelope key file under `dir` at mode 0600, unique to this run.
fn synthetic_key(dir: &Path) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let path = dir.join(ENVELOPE_KEY_NAME);
    std::fs::write(
        &path,
        format!("synthetic-envelope-{}-{nanos}", std::process::id()),
    )
    .expect("write the synthetic key");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod key");
    path
}

#[test]
fn the_sealed_cli_bootstrap_is_written_owner_only() {
    let dir = tempfile::tempdir().expect("probe directory");
    let body = format!(
        "{}exit 0\n",
        mode_line("mode", "$GOBBY_HOME/bootstrap.yaml")
    );
    let run = super::run_sealed_with_database(
        &schema_help(),
        &probe(dir.path(), &body),
        TARGET_URL,
        Some(PROBE_RUN_DATABASE_URL),
    )
    .expect("the bootstrap mode probe runs");
    let stdout = run.response["stdout"].as_str().unwrap_or_default();
    assert!(
        owner_only(field(stdout, "mode").as_deref()),
        "the sealed bootstrap, which holds the run database URL, is not owner-only: {stdout:?}"
    );
}

#[test]
fn the_sealed_cli_bootstrap_binds_127_0_0_1_whatever_loopback_host_the_daemon_url_names() {
    let dir = tempfile::tempdir().expect("probe directory");
    let body = "while IFS= read -r line; do\n\
                case \"$line\" in bind_host:*) printf '%s\\n' \"$line\" ;; esac\n\
                done < \"$GOBBY_HOME/bootstrap.yaml\"\n\
                exit 0\n";
    let run = super::run_sealed_with_database(
        &schema_help(),
        &probe(dir.path(), body),
        LOCALHOST_URL,
        Some(PROBE_RUN_DATABASE_URL),
    )
    .expect("the bind host probe runs");
    let stdout = run.response["stdout"].as_str().unwrap_or_default();
    let bind_host = stdout
        .lines()
        .find_map(|line| line.strip_prefix("bind_host:"))
        .map(|value| value.trim().trim_matches('"').to_owned());
    assert_eq!(
        bind_host.as_deref(),
        Some("127.0.0.1"),
        "the sealed bootstrap's bind_host is not the pinned 127.0.0.1 for {LOCALHOST_URL}"
    );
}

#[test]
fn the_sealed_home_holds_its_daemons_envelope_key_as_its_own_owner_only_file() {
    let daemon_home = tempfile::tempdir().expect("daemon home");
    let key = synthetic_key(daemon_home.path());
    let dir = tempfile::tempdir().expect("probe directory");
    let body = format!(
        "k=\"$GOBBY_HOME/{ENVELOPE_KEY_NAME}\"\n\
         if [ ! -f \"$k\" ] || [ -L \"$k\" ]; then printf 'envelope=missing\\n'; exit 0; fi\n\
         IFS= read -r held < \"$k\" || :\n\
         IFS= read -r daemon < '{}' || :\n\
         if [ \"$held\" = \"$daemon\" ]; then printf 'envelope=same\\n'; \
         else printf 'envelope=differs\\n'; fi\n\
         {}exit 0\n",
        key.display(),
        mode_line("mode", "$k"),
    );
    let run = super::run_sealed_with_envelope(
        &schema_help(),
        &probe(dir.path(), &body),
        TARGET_URL,
        Some(PROBE_RUN_DATABASE_URL),
        &key,
    )
    .expect("the envelope probe runs");
    let stdout = run.response["stdout"].as_str().unwrap_or_default();
    assert_eq!(
        field(stdout, "envelope").as_deref(),
        Some("same"),
        "the sealed home does not hold its daemon's envelope key as its own file: {stdout:?}"
    );
    assert!(
        owner_only(field(stdout, "mode").as_deref()),
        "the sealed home's envelope key is not owner-only: {stdout:?}"
    );
}

#[test]
fn an_envelope_key_path_that_is_a_link_is_refused_before_the_cli_runs() {
    let daemon_home = tempfile::tempdir().expect("daemon home");
    let target = synthetic_key(daemon_home.path());
    let links = tempfile::tempdir().expect("link directory");
    let link = links.path().join(ENVELOPE_KEY_NAME);
    std::os::unix::fs::symlink(&target, &link).expect("link the key");
    let dir = tempfile::tempdir().expect("probe directory");
    let marker = dir.path().join("ran");
    let binary = probe(
        dir.path(),
        &format!(": > \"{}\"\nexit 0\n", marker.display()),
    );
    let result = super::run_sealed_with_envelope(
        &schema_help(),
        &binary,
        TARGET_URL,
        Some(PROBE_RUN_DATABASE_URL),
        &link,
    );
    let ran = marker.exists();
    let detail = result
        .as_ref()
        .err()
        .map(ToString::to_string)
        .unwrap_or_default();
    assert!(
        result.is_err(),
        "an envelope key path that is a link was not refused (the CLI ran: {ran})"
    );
    assert!(detail.contains("envelope"), "{detail}");
    assert!(!ran, "the CLI ran before the refusal");
}

#[test]
fn the_install_check_and_the_native_resolver_name_one_gdaemon_inside_the_run_root() {
    let dir = tempfile::tempdir().expect("probe directory");
    let body = "i=\"$GOBBY_HOME/bin/gdaemon\"\n\
                n=\"${GOBBY_NATIVE_BIN_DIR:-$HOME/.gobby/bin}/gdaemon\"\n\
                root=\"${GOBBY_HOME%/*}\"\n\
                if [ ! -x \"$i\" ]; then printf 'install=absent\\n'\n\
                elif [ \"$i\" -ef \"$n\" ]; then printf 'install=native\\n'\n\
                else printf 'install=differs\\n'; fi\n\
                real=$(cd \"${i%/*}\" 2>/dev/null && pwd -P)\n\
                case \"$real\" in \"$root\"/*) printf 'inside=yes\\n' ;; \
                *) printf 'inside=no\\n' ;; esac\n\
                exit 0\n";
    let run = super::run_sealed_with_database(
        &schema_help(),
        &probe(dir.path(), body),
        TARGET_URL,
        Some(PROBE_RUN_DATABASE_URL),
    )
    .expect("the bin layout probe runs");
    let stdout = run.response["stdout"].as_str().unwrap_or_default();
    assert_eq!(
        field(stdout, "install").as_deref(),
        Some("native"),
        "the install check's GOBBY_HOME/bin/gdaemon is not the gdaemon the native resolver finds: \
         {stdout:?}"
    );
    assert_eq!(
        field(stdout, "inside").as_deref(),
        Some("yes"),
        "the install check's gdaemon leaves the run root: {stdout:?}"
    );
}

#[test]
fn the_sealed_gdaemon_is_never_installed_through_a_bin_directory_that_leaves_the_run_root() {
    let mut failures = Vec::new();
    for layout in ["bin", ".gobby/bin"] {
        let root = tempfile::tempdir().expect("run root");
        let home = root.path().join("home");
        let planted = home.join(layout);
        let parent = planted.parent().expect("a bin directory has a parent");
        std::fs::create_dir_all(parent).expect("create the bin directory's parent");
        let outside = tempfile::tempdir().expect("outside directory");
        std::os::unix::fs::symlink(outside.path(), &planted).expect("plant the bin link");
        let result = super::install_gdaemon(&home);
        let leaked = std::fs::read_dir(outside.path())
            .map(Iterator::count)
            .unwrap_or_default();
        if result.is_ok() || leaked > 0 {
            failures.push(format!(
                "{layout}: installed {:?} with {leaked} file(s) written out of the run root",
                result.is_ok()
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "the sealed gdaemon was installed through a bin link out of the run root: {failures:?}"
    );
}

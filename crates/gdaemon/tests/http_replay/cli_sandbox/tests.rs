//! The sealed CLI observer runs a case in the CLI sandbox, as the Python recorder runs it.
//!
//! Each probe is a POSIX `sh` script standing in for the gobby entry point. The stub probe uses
//! only shell builtins and the stubs themselves; the hung probe runs `sleep` from the system
//! directories, as a grandchild of the observer, so its kill proves the whole group is killed.
//! The gdaemon probe compares the sealed home's managed gdaemon with the checkout's own build, and
//! the host-path probe prints paths under the checkout, its venv and the interpreter prefix.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::super::cli_observe::run_sealed;
use super::super::corpus::{Case, parse_case};
use super::super::v3_case;
use super::{CLI_TIMEOUT_SECONDS, invocation_timeout, stub_tools};

/// A loopback daemon URL away from the operator's ports. The probes never dial it.
const TARGET_URL: &str = "http://127.0.0.1:39118";

fn probe(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("gobby-sandbox-probe");
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write probe");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod probe");
    path
}

/// The recorded `schema --help` cli case with `invocation` merged over its own.
fn case_with(invocation: Value) -> Case {
    let (mut value, _) = v3_case("cli_schema_help.json");
    for (key, field) in invocation.as_object().expect("an invocation object") {
        value["invocation"][key] = field.clone();
    }
    parse_case(&value).expect("the cli case with a replaced invocation loads")
}

#[test]
fn every_stubbed_tool_resolves_to_its_argv_capturing_stub_first_on_the_path() {
    let tools = stub_tools().expect("the stub tool list");
    assert!(
        ["launchctl", "docker", "security", "psql"]
            .iter()
            .all(|tool| tools.iter().any(|listed| listed == tool)),
        "the shared stub tool list lost a sandbox tool: {tools:?}"
    );
    let checks: String = tools
        .iter()
        .map(|tool| {
            format!(
                "case \"$(command -v {tool})\" in \"$stubs/{tool}\") ;; \
                 *) printf 'unstubbed {tool}\\n'; exit 9 ;; esac\n"
            )
        })
        .collect();
    let body = format!(
        "root=\"${{PWD%/cwd}}\"\nstubs=\"$root/stub-bin\"\n{checks}\
         docker ps 'two words'\n\
         IFS= read -r line < \"$root/external-argv.jsonl\"\nprintf '%s\\n' \"$line\"\n"
    );
    let dir = tempfile::tempdir().expect("probe dir");
    let case = case_with(json!({"argv": ["schema", "--help"]}));
    let run = run_sealed(&case, &probe(dir.path(), &body), TARGET_URL).expect("the probe runs");

    assert_eq!(
        run.response["stdout"],
        json!("{\"tool\": \"docker\", \"argv\": [\"ps\", \"two words\"]}\n"),
        "a stubbed tool does not resolve to its argv-capturing stub first: {}",
        run.response
    );
    assert_eq!(run.response["exit"], json!(0), "{}", run.response);
    assert!(!run.timed_out);
}

#[test]
fn a_hung_child_is_killed_at_its_case_timeout_and_reported_as_timed_out() {
    let dir = tempfile::tempdir().expect("probe dir");
    // `sleep` runs as the probe's own child, so killing only the probe would leave it holding
    // the output pipes for its full 30 seconds.
    let hung = probe(dir.path(), "sleep 30\n");
    let case = case_with(json!({"argv": ["schema", "--help"], "timeout_s": 0.5}));
    let started = Instant::now();
    let run = run_sealed(&case, &hung, TARGET_URL).expect("a timed-out run is a result");

    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the hung child's process group was not killed at its timeout"
    );
    assert!(run.timed_out, "the expired timeout is not reported");
    assert_eq!(run.response["exit"], json!(-libc::SIGKILL));
    assert_eq!(
        run.response["stderr"],
        json!("gobby schema --help timed out after 0.5s\n"),
        "the timeout notice does not name the case's raw argv as the Python recorder does"
    );
}

/// The checkout's own gdaemon build, the binary the Python sandbox installs from
/// `build_checkout_gdaemon`.
const CHECKOUT_GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");

/// The checkout root, as the Python recorder resolves it.
fn checkout_root() -> PathBuf {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .canonicalize()
        .expect("the checkout root resolves")
}

#[test]
fn the_sealed_home_holds_the_checkout_gdaemon_where_the_cli_resolves_it() {
    let body = format!(
        "g=\"$HOME/.gobby/bin/gdaemon\"\n\
         if [ -L \"$g\" ]; then printf 'gdaemon=symlink\\n'\n\
         elif [ -x \"$g\" ] && /usr/bin/cmp -s \"$g\" '{CHECKOUT_GDAEMON}'; then \
         printf 'gdaemon=checkout\\n'\n\
         elif [ -e \"$g\" ]; then printf 'gdaemon=other\\n'\n\
         else printf 'gdaemon=absent\\n'; fi\n"
    );
    let dir = tempfile::tempdir().expect("probe dir");
    let case = case_with(json!({"argv": ["schema", "--help"]}));
    let run = run_sealed(&case, &probe(dir.path(), &body), TARGET_URL).expect("the probe runs");

    assert_eq!(
        run.response["stdout"],
        json!("gdaemon=checkout\n"),
        "the sealed home's managed bin directory does not hold the checkout gdaemon: {}",
        run.response
    );
}

#[test]
fn checkout_venv_and_interpreter_paths_are_aliased_in_cli_output() {
    let checkout = checkout_root();
    let interpreter = checkout.join(".venv/bin/python");
    let prefix = std::process::Command::new(&interpreter)
        .args(["-I", "-c", "import sys; print(sys.base_prefix)"])
        .output()
        .expect("the venv interpreter reports its base prefix");
    assert!(prefix.status.success(), "{prefix:?}");
    let prefix = String::from_utf8(prefix.stdout).expect("a utf-8 prefix");
    let checkout = checkout.to_string_lossy();
    let body = format!(
        "printf 'checkout=%s\\n' '{checkout}/src/gobby/cli/app.py'\n\
         printf 'venv=%s\\n' '{checkout}/.venv/bin/gobby'\n\
         printf 'interpreter=%s\\n' '{}/lib/subprocess.py' >&2\n",
        prefix.trim_end()
    );
    let dir = tempfile::tempdir().expect("probe dir");
    let case = case_with(json!({"argv": ["schema", "--help"]}));
    let run = run_sealed(&case, &probe(dir.path(), &body), TARGET_URL).expect("the probe runs");

    assert_eq!(
        run.response,
        json!({
            "exit": 0,
            "stdout": "checkout=@root:checkout@/src/gobby/cli/app.py\nvenv=@root:venv@/bin/gobby\n",
            "stderr": "interpreter=@root:interpreter@/lib/subprocess.py\n",
        }),
        "the checkout, its venv and the interpreter prefix are not aliased as Python aliases them"
    );
}

#[test]
fn a_case_timeout_comes_from_its_invocation() {
    assert_eq!(invocation_timeout(&json!({"timeout_s": 5})), Ok(5.0));
    assert_eq!(invocation_timeout(&json!({"timeout_s": 2.5})), Ok(2.5));
    assert_eq!(invocation_timeout(&json!({})), Ok(CLI_TIMEOUT_SECONDS));
    assert_eq!(
        CLI_TIMEOUT_SECONDS, 120.0,
        "the default differs from Python's"
    );
    for value in [json!(0), json!(-1), json!("5"), json!(true), json!(null)] {
        let refused = invocation_timeout(&json!({ "timeout_s": value }));
        assert!(
            refused
                .as_ref()
                .is_err_and(|error| error.contains("timeout_s")),
            "{value} is admitted as a timeout: {refused:?}"
        );
    }
}

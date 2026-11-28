//! The sealed CLI observer runs a case in the CLI sandbox, as the Python recorder runs it.
//!
//! Each probe is a POSIX `sh` script standing in for the gobby entry point. The stub probe uses
//! only shell builtins and the stubs themselves; the hung probe runs `sleep` from the system
//! directories, as a grandchild of the observer, so its kill proves the whole group is killed.
//! The gdaemon probe compares the sealed home's managed gdaemon with the checkout's own build, the
//! shared gdaemon probe lists that file's inode and link count in two case homes, and the
//! host-path probe prints paths under the checkout, its venv and the interpreter prefix. The
//! machine id probe asks the venv interpreter which machine the CLI runs as. The argv probe calls
//! the stubs with the sealed home, the archive cwd, its archive and a checkout path, and with the
//! account uid in launchctl's per-user domain. The missing interpreter tests ask for the base
//! prefix of an interpreter path that no file holds.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::super::DriverError;
use super::super::cli_observe::run_sealed;
use super::super::corpus::{Case, parse_case};
use super::super::{contracts_dir, read_value, v3_case};
use super::{
    CLI_TIMEOUT_SECONDS, HostRootError, interpreter_prefix, invocation_timeout, stub_tools,
};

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

/// The inode and link count of the sealed home's gdaemon, as one run's probe wrote them to `out`
/// with `ls -li`: `None` when the file is missing or its line does not parse.
fn gdaemon_link(out: &Path) -> Option<(u64, u64)> {
    let line = std::fs::read_to_string(out).ok()?;
    let mut fields = line.split_whitespace();
    let inode = fields.next()?.parse().ok()?;
    let links = fields.nth(1)?.parse().ok()?;
    Some((inode, links))
}

#[test]
fn every_sealed_case_home_shares_one_gdaemon_file_instead_of_its_own_copy() {
    // The probe writes outside the sandbox, because the run's text aliases may rewrite digits
    // it prints, and the sandbox is removed when its run returns.
    let dir = tempfile::tempdir().expect("probe dir");
    let case = case_with(json!({"argv": ["schema", "--help"]}));
    let links: Vec<Option<(u64, u64)>> = ["first", "second"]
        .iter()
        .map(|name| {
            let out = dir.path().join(format!("{name}.ls"));
            let body = format!(
                "/bin/ls -li \"$HOME/.gobby/bin/gdaemon\" > '{}'\n",
                out.to_string_lossy()
            );
            run_sealed(&case, &probe(dir.path(), &body), TARGET_URL).expect("the probe runs");
            gdaemon_link(&out)
        })
        .collect();

    assert!(
        links.iter().all(Option::is_some),
        "a sealed home's gdaemon could not be listed: {links:?}"
    );
    let links: Vec<(u64, u64)> = links.into_iter().flatten().collect();
    assert!(
        links.iter().all(|&(_, count)| count >= 2) && links[0].0 == links[1].0,
        "each sealed case home holds its own gdaemon copy instead of one shared file \
         (inode, link count per case): {links:?}"
    );
}

/// The fixed synthetic machine id every sealed CLI home holds, as the Python sandbox's.
const SANDBOX_MACHINE_ID: &str = "5a4db0c5-0000-4000-8000-00000000c11a";

#[test]
fn the_sealed_home_holds_the_fixed_synthetic_machine_id_the_cli_resolves() {
    // The id is compared inside the probe, because the run's text aliases rewrite any id the
    // probe prints.
    let python = checkout_root().join(".venv/bin/python");
    let body = format!(
        "id=$('{}' -c 'from gobby.utils.machine_id import get_machine_id; \
         print(get_machine_id())')\n\
         if [ \"$id\" = '{SANDBOX_MACHINE_ID}' ]; then printf 'machine_id=fixed\\n'\n\
         else printf 'machine_id=other\\n'; fi\n",
        python.to_string_lossy()
    );
    let dir = tempfile::tempdir().expect("probe dir");
    let case = case_with(json!({"argv": ["schema", "--help"]}));
    let run = run_sealed(&case, &probe(dir.path(), &body), TARGET_URL).expect("the probe runs");

    assert_eq!(
        run.response["stdout"],
        json!("machine_id=fixed\n"),
        "the sealed home does not hold the fixed synthetic machine id the CLI resolves: {}",
        run.response
    );
}

/// The machine the isolated daemon of a run runs as, pinned by the shared
/// `tests/contracts/cli_machine_identity.json`, which the Python sandbox reads too
/// (`tests/contracts/test_cli_machine_identity.py`).
fn isolated_daemon_machine() -> String {
    let file = read_value(&contracts_dir().join("cli_machine_identity.json"));
    let machine = file["machine_id"].as_str().unwrap_or_default().to_owned();
    assert!(
        !machine.is_empty(),
        "the shared machine identity file pins no machine id"
    );
    machine
}

#[test]
fn the_sealed_cli_resolves_the_machine_its_isolated_daemon_runs_as() {
    // The id is compared inside the probe, because the run's text aliases rewrite any id the
    // probe prints.
    let machine = isolated_daemon_machine();
    let python = checkout_root().join(".venv/bin/python");
    let body = format!(
        "id=$('{}' -c 'from gobby.utils.machine_id import get_machine_id; \
         print(get_machine_id())')\n\
         if [ \"$id\" = '{machine}' ]; then printf 'machine_id=daemon\\n'\n\
         else printf 'machine_id=other\\n'; fi\n",
        python.to_string_lossy()
    );
    let dir = tempfile::tempdir().expect("probe dir");
    let case = case_with(json!({"argv": ["schema", "--help"]}));
    let run = run_sealed(&case, &probe(dir.path(), &body), TARGET_URL).expect("the probe runs");

    assert_eq!(
        run.response["stdout"],
        json!("machine_id=daemon\n"),
        "the sealed CLI does not run as its isolated daemon's machine {machine}: {}",
        run.response
    );
}

#[test]
fn a_missing_venv_interpreter_is_a_typed_error_naming_its_path_and_uv_sync() {
    let dir = tempfile::tempdir().expect("probe dir");
    let absent = dir.path().join(".venv/bin/python");
    let error = interpreter_prefix(&absent).expect_err("a missing interpreter is refused");

    assert!(
        matches!(&error, HostRootError::MissingInterpreter { path } if *path == absent),
        "a missing venv interpreter is not the typed MissingInterpreter error: {error:?}"
    );
    let message = error.to_string();
    assert!(
        message.contains(&absent.display().to_string()) && message.contains("uv sync --frozen"),
        "the error names neither the missing interpreter nor `uv sync --frozen`: {message}"
    );
}

#[test]
fn a_missing_venv_interpreter_reaches_the_replay_as_its_typed_missing_cli_error() {
    let dir = tempfile::tempdir().expect("probe dir");
    let absent = dir.path().join(".venv/bin/python");
    let error = HostRootError::MissingInterpreter {
        path: absent.clone(),
    }
    .into_driver_error("cli_schema_help");

    assert!(
        matches!(
            &error,
            DriverError::MissingCli { case, path } if case == "cli_schema_help" && *path == absent
        ),
        "a missing venv interpreter does not reach the replay as MissingCli: {error:?}"
    );
    let message = error.to_string();
    assert!(
        message.contains("cli_schema_help")
            && message.contains(&absent.display().to_string())
            && message.contains("uv sync --frozen"),
        "the replay error names neither the missing interpreter nor `uv sync --frozen`: {message}"
    );
}

/// A checkout with no venv fails here with the interpreter error's own message, which names the
/// missing path and `uv sync --frozen`.
#[test]
fn checkout_venv_and_interpreter_paths_are_aliased_in_cli_output() -> Result<(), String> {
    let checkout = checkout_root();
    let interpreter = checkout.join(".venv/bin/python");
    let prefix = interpreter_prefix(&interpreter).map_err(|error| error.to_string())?;
    let checkout = checkout.to_string_lossy();
    let body = format!(
        "printf 'checkout=%s\\n' '{checkout}/src/gobby/cli/app.py'\n\
         printf 'venv=%s\\n' '{checkout}/.venv/bin/gobby'\n\
         printf 'interpreter=%s\\n' '{prefix}/lib/subprocess.py' >&2\n"
    );
    let dir = tempfile::tempdir().expect("probe dir");
    let case = case_with(json!({"argv": ["schema", "--help"]}));
    let run = run_sealed(&case, &probe(dir.path(), &body), TARGET_URL)
        .map_err(|error| error.to_string())?;

    assert_eq!(
        run.response,
        json!({
            "exit": 0,
            "stdout": "checkout=@root:checkout@/src/gobby/cli/app.py\nvenv=@root:venv@/bin/gobby\n",
            "stderr": "interpreter=@root:interpreter@/lib/subprocess.py\n",
        }),
        "the checkout, its venv and the interpreter prefix are not aliased as Python aliases them"
    );
    Ok(())
}

#[test]
fn the_stub_argv_a_run_captures_names_its_roots_and_account_uid_as_its_response_does() {
    let dir = tempfile::tempdir().expect("probe dir");
    // A directory this run created is owned by the account the run and its child run as.
    let uid = std::fs::metadata(dir.path())
        .expect("probe dir metadata")
        .uid();
    let other = format!("gui/{}", uid + 1);
    let fixtures = read_value(&contracts_dir().join("cli_cwd_fixtures.json"));
    let archive = fixtures["archive"]["file"]
        .as_str()
        .expect("the archive file name");
    let checkout = checkout_root();
    let checkout = checkout.to_string_lossy();
    let body = format!(
        "uid=\"$(/usr/bin/id -u)\"\n\
         launchctl bootout \"gui/$uid/com.gobby.daemon\"\n\
         launchctl bootstrap \"gui/$uid\" \"$HOME/Library/LaunchAgents/com.gobby.daemon.plist\"\n\
         docker run -v \"$PWD/{archive}:/a\" -v \"$PWD:/w\" -v '{checkout}/src:/src' probe\n\
         launchctl print '{other}'\n\
         printf 'cwd=%s\\n' \"$PWD\"\n"
    );
    let case = case_with(json!({"argv": ["schema", "--help"], "cwd": "archive"}));
    let run = run_sealed(&case, &probe(dir.path(), &body), TARGET_URL).expect("the probe runs");

    assert_eq!(
        run.response["stdout"],
        json!("cwd=@root:cwd@\n"),
        "{}",
        run.response
    );
    let tools: Vec<&Value> = run.external_argv.iter().map(|call| &call["tool"]).collect();
    assert_eq!(
        tools,
        [
            &json!("launchctl"),
            &json!("launchctl"),
            &json!("docker"),
            &json!("launchctl")
        ],
        "the sealed run does not read back each stub call in call order: {:?}",
        run.external_argv
    );
    assert_eq!(
        run.external_argv,
        vec![
            json!({"tool": "launchctl", "argv": ["bootout", "gui/@account:uid@/com.gobby.daemon"]}),
            json!({"tool": "launchctl", "argv": [
                "bootstrap",
                "gui/@account:uid@",
                "@root:home@/Library/LaunchAgents/com.gobby.daemon.plist",
            ]}),
            json!({"tool": "docker", "argv": [
                "run", "-v", "@root:archive@:/a", "-v", "@root:cwd@:/w",
                "-v", "@root:checkout@/src:/src", "probe",
            ]}),
            json!({"tool": "launchctl", "argv": ["print", other]}),
        ],
        "the captured stub argv is not aliased as the Python recorder aliases it"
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

//! `gobby hooks run` against Python's `extensions.py` command and `VerificationRunner`.
//!
//! Every project is a tempdir and every command a synthetic `/bin/sh` line; nothing reaches a
//! daemon, a database or a real project. Usage errors were captured from Python's click command
//! in-process. Durations vary, so `(Nms)` and `"duration_ms": N` are compared normalised.
//! A row that parses normalised `--json` output first puts a number back for that `N`.
//!
//! Recorded differences, which these tests pin:
//! - `undecodable_output_keeps_the_exit_status`: Python decodes output strictly, so an
//!   undecodable byte gives `success` false, `exit_code` null and the codec's message even when
//!   the command exits 0. Here output decodes lossily and the command's own status stands.
//! - `the_largest_timeout_runs_without_panicking`: for a timeout of i64::MAX, Python's
//!   subprocess raises `OverflowError: timestamp too large to convert to C PyTime_t`, which
//!   fails the command with that error. Here the deadline saturates to none and the command runs.
//! - Child output: every line goes through gclient's terminal escaper, so a TAB prints as `\t`
//!   where Python prints it raw.
//! - Invalid stage values follow Python's repr format; characters whose printability differs
//!   between Rust's `escape_debug` and `str.isprintable` (combining marks) are escaped here.
//! - Unknown long options carry no "Did you mean" suggestion yet; #27082 adds it to every verb.
//! - A spawn failure reports Rust's io error text where Python reports `[Errno N] ...`.

use std::ffi::OsString;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Stdio;
#[cfg(unix)]
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

use super::{run, Host};
use crate::command::operator::{escape_terminal_text, OperatorOutput};

const HELP: &str = "Usage: gobby hooks run [OPTIONS] {pre-commit|pre-push|pre-merge}

  Run verification commands for a git hook stage.

  STAGE is the hook stage to run (pre-commit, pre-push, or pre-merge).

  This command reads verification commands from .gobby/project.json and
  executes them according to the hooks configuration.

  Example configuration in project.json:

    \"verification\": {
      \"lint\": \"ruff check src/\",
      \"format\": \"ruff format --check src/\"
    },
    \"hooks\": {
      \"pre-commit\": {
        \"run\": [\"lint\", \"format\"],
        \"fail_fast\": true
      }
    }

Options:
  -v, --verbose  Show command output
  --dry-run      Show what would run without executing
  --json         Output as JSON
  --help         Show this message and exit.
";

const USAGE: &str = "Usage: gobby hooks run [OPTIONS] {pre-commit|pre-push|pre-merge}
Try 'gobby hooks run --help' for help.

Error: ";

/// A project root `<root>/proj` (canonical) holding `.gobby/`, with `sub/` below it.
struct Tree {
    _dir: TempDir,
    root: PathBuf,
    project: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical root");
        let project = root.join("proj");
        fs::create_dir_all(project.join(".gobby")).expect("project dir");
        fs::create_dir(project.join("sub")).expect("sub dir");
        Self {
            _dir: dir,
            root,
            project,
        }
    }

    fn with(project: Value) -> Self {
        let tree = Self::new();
        fs::write(
            tree.project.join(".gobby").join("project.json"),
            serde_json::to_vec(&project).expect("project json"),
        )
        .expect("write project.json");
        tree
    }
}

/// A process environment holding only PATH and `extra`, a null stdin and no colour.
fn host(extra: &[(&str, &str)]) -> Host {
    let mut environment: Vec<(OsString, OsString)> = vec![("PATH".into(), "/usr/bin:/bin".into())];
    environment.extend(
        extra
            .iter()
            .map(|(name, value)| ((*name).into(), (*value).into())),
    );
    Host {
        environment,
        stdin: Box::new(Stdio::null),
        color: false,
    }
}

async fn invoke(arguments: &[&str], cwd: &Path, host: &Host) -> (i32, String, String) {
    let OperatorOutput {
        exit,
        stdout,
        stderr,
    } = run(arguments, cwd, host).await;
    (exit, normalise(&stdout), stderr)
}

/// Replaces the digits of every `(<n>ms)` and `"duration_ms": <n>` with `N`.
fn normalise(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(character) = rest.chars().next() {
        if let Some((open, after)) = duration(rest) {
            output.push_str(open);
            output.push('N');
            rest = after;
        } else {
            output.push(character);
            rest = &rest[character.len_utf8()..];
        }
    }
    output
}

/// The opening of a duration at the start of `text`, and the text after its digits.
fn duration(text: &str) -> Option<(&'static str, &str)> {
    [("(", "ms)"), ("\"duration_ms\": ", "")]
        .into_iter()
        .find_map(|(open, close)| {
            let tail = text.strip_prefix(open)?;
            let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
            (digits > 0 && tail[digits..].starts_with(close)).then(|| (open, &tail[digits..]))
        })
}

fn stage(run: &[&str], fail_fast: bool) -> Value {
    json!({"run": run, "fail_fast": fail_fast})
}

fn passing_and_failing(fail_fast: bool) -> Tree {
    Tree::with(json!({
        "verification": {"custom": {
            "ok": "true",
            "bad": "echo one; echo two; echo err1 >&2; echo err2 >&2; exit 3",
        }},
        "hooks": {"pre-commit": stage(&["ok", "bad"], fail_fast)},
    }))
}

/// Kills each background process whose pid a command appended, so no orphan outlives its test.
#[cfg(unix)]
struct Reaper(PathBuf);

#[cfg(unix)]
impl Drop for Reaper {
    fn drop(&mut self) {
        let pids = fs::read_to_string(&self.0).unwrap_or_default();
        for pid in pids
            .lines()
            .filter_map(|pid| pid.trim().parse::<libc::pid_t>().ok())
        {
            if pid > 1 {
                // SAFETY: kill(2) takes plain integers; the pid is the test's own background child.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
}

// Row 1.
#[tokio::test]
async fn help_prints_pythons_help() {
    let tree = Tree::new();
    assert_eq!(
        invoke(&["--help"], &tree.project, &host(&[])).await,
        (0, HELP.to_owned(), String::new())
    );
}

// Row 2.
#[tokio::test]
async fn usage_errors_match_click() {
    let tree = Tree::new();
    let cases: [(&[&str], String); 5] = [
        (
            &["bogus"],
            format!(
                "{USAGE}Invalid value for '{{pre-commit|pre-push|pre-merge}}': 'bogus' is not one \
                 of 'pre-commit', 'pre-push', 'pre-merge'.\n"
            ),
        ),
        (
            &[],
            format!(
                "{USAGE}Missing argument '{{pre-commit|pre-push|pre-merge}}'. Choose from:\n\
                 \tpre-commit,\n\tpre-push,\n\tpre-merge\n"
            ),
        ),
        (
            &["pre-commit", "extra"],
            format!("{USAGE}Got unexpected extra argument (extra)\n"),
        ),
        (
            &["-x", "pre-commit"],
            format!("{USAGE}No such option '-x'.\n"),
        ),
        (
            &["--json=1", "pre-commit"],
            "Error: Option '--json' does not take a value.\n".to_owned(),
        ),
    ];
    for (arguments, expected) in cases {
        let (exit, stdout, stderr) = invoke(arguments, &tree.project, &host(&[])).await;
        assert_eq!(stderr, expected, "{arguments:?}");
        assert_eq!((exit, stdout.as_str()), (2, ""), "{arguments:?}");
    }
}

// Row 3.
#[tokio::test]
async fn no_project_skips_quietly_and_names_the_reason_when_verbose() {
    let tree = Tree::new();
    assert_eq!(
        invoke(&["pre-merge", "-v"], &tree.project, &host(&[])).await,
        (
            0,
            "Skipped: No hooks configured in project.json\n".to_owned(),
            String::new()
        )
    );
    assert_eq!(
        invoke(&["pre-merge"], &tree.project, &host(&[])).await,
        (0, String::new(), String::new())
    );
}

// Row 4.
#[tokio::test]
async fn disabled_and_empty_stages_skip() {
    let tree = Tree::with(json!({
        "verification": {"lint": "false"},
        "hooks": {
            "pre-commit": {"run": ["lint"], "enabled": false},
            "pre-push": {"run": []},
        },
    }));
    assert_eq!(
        invoke(&["--verbose", "pre-commit"], &tree.project, &host(&[])).await,
        (
            0,
            "Skipped: Hook stage 'pre-commit' is disabled\n".to_owned(),
            String::new()
        )
    );
    assert_eq!(
        invoke(&["-v", "pre-push"], &tree.project, &host(&[])).await,
        (
            0,
            "Skipped: No commands configured for 'pre-push'\n".to_owned(),
            String::new()
        )
    );
}

// Row 5.
#[cfg(unix)]
#[tokio::test]
async fn project_is_found_above_the_cwd_and_commands_run_in_the_physical_cwd() {
    let tree = Tree::with(json!({
        "verification": {"custom": {"where": "pwd; echo \"$PWD\""}},
        "hooks": {"pre-commit": stage(&["where"], true)},
    }));
    let physical = tree.project.join("sub");
    let expected = format!(
        "✓ where (Nms)\n    stdout:\n      {0}\n      {0}\n\nPassed: 1, Failed: 0, Skipped: 0\n",
        physical.display()
    );
    // A cwd spelled through the tempdir's own, possibly symlinked, path.
    let spelled = tempfile::tempdir().expect("tempdir");
    let link = spelled.path().join("link");
    symlink(&tree.project, &link).expect("symlink");
    assert_eq!(
        invoke(&["pre-commit", "-v"], &link.join("sub"), &host(&[])).await,
        (0, expected.clone(), String::new())
    );
    // A logical PWD naming the same directory is replaced by the physical one, as `cd -P` does.
    let logical = link.join("sub");
    let logical = logical.to_str().expect("utf-8 path");
    assert_eq!(
        invoke(&["pre-commit", "-v"], &physical, &host(&[("PWD", logical)])).await,
        (0, expected, String::new())
    );
}

// Row 6.
#[tokio::test]
async fn results_show_marks_first_stderr_line_stdout_tail_and_summary() {
    let tree = passing_and_failing(false);
    assert_eq!(
        invoke(&["pre-commit"], &tree.project, &host(&[])).await,
        (
            1,
            "✓ ok (Nms)\n✗ bad (Nms)\n    err1\n    stdout tail:\n      one\n      two\n\n\
             Passed: 1, Failed: 1, Skipped: 0\n"
                .to_owned(),
            String::new()
        )
    );
}

// Row 6, the tail's bound.
#[tokio::test]
async fn stdout_tail_keeps_the_last_forty_lines() {
    let tree = Tree::with(json!({
        "verification": {"custom": {"many": "i=1; while [ $i -le 45 ]; do echo l$i; i=$((i+1)); done; exit 1"}},
        "hooks": {"pre-commit": stage(&["many"], true)},
    }));
    let tail: String = (6..=45).map(|line| format!("      l{line}\n")).collect();
    assert_eq!(
        invoke(&["pre-commit"], &tree.project, &host(&[])).await,
        (
            1,
            format!("✗ many (Nms)\n    stdout tail:\n{tail}\nPassed: 0, Failed: 1, Skipped: 0\n"),
            String::new()
        )
    );
}

// Row 7.
#[tokio::test]
async fn fail_fast_stops_at_the_first_failure() {
    let tree = Tree::with(json!({
        "verification": {"custom": {"bad": "exit 1", "ok": "true"}},
        "hooks": {"pre-commit": stage(&["bad", "ok"], true), "pre-push": stage(&["bad", "ok"], false)},
    }));
    assert_eq!(
        invoke(&["pre-commit"], &tree.project, &host(&[])).await,
        (
            1,
            "✗ bad (Nms)\n\nPassed: 0, Failed: 1, Skipped: 0\n".to_owned(),
            String::new()
        )
    );
    assert_eq!(
        invoke(&["pre-push"], &tree.project, &host(&[])).await,
        (
            1,
            "✗ bad (Nms)\n✓ ok (Nms)\n\nPassed: 1, Failed: 1, Skipped: 0\n".to_owned(),
            String::new()
        )
    );
}

// Row 8.
#[tokio::test]
async fn undefined_commands_fail_with_and_without_a_verification_section() {
    let undefined = |name: &str| {
        format!("✗ {name} (Nms)\n    Error: Command '{name}' not defined in verification config\n")
    };
    let defined = Tree::with(json!({
        "verification": {"custom": {"ok": "true"}},
        "hooks": {"pre-commit": stage(&["ghost", "ok"], true), "pre-push": stage(&["ghost", "ok"], false)},
    }));
    assert_eq!(
        invoke(&["pre-commit"], &defined.project, &host(&[])).await,
        (
            1,
            format!("{}\nPassed: 0, Failed: 1, Skipped: 0\n", undefined("ghost")),
            String::new()
        )
    );
    assert_eq!(
        invoke(&["pre-push"], &defined.project, &host(&[])).await,
        (
            1,
            format!(
                "{}✓ ok (Nms)\n\nPassed: 1, Failed: 1, Skipped: 0\n",
                undefined("ghost")
            ),
            String::new()
        )
    );
    let missing = Tree::with(json!({
        "hooks": {"pre-commit": stage(&["a", "b"], true), "pre-push": stage(&["a", "b"], false)},
    }));
    assert_eq!(
        invoke(&["pre-commit"], &missing.project, &host(&[])).await,
        (
            1,
            format!("{}\nPassed: 0, Failed: 1, Skipped: 0\n", undefined("a")),
            String::new()
        )
    );
    assert_eq!(
        invoke(&["pre-push"], &missing.project, &host(&[])).await,
        (
            1,
            format!(
                "{}{}\nPassed: 0, Failed: 2, Skipped: 0\n",
                undefined("a"),
                undefined("b")
            ),
            String::new()
        )
    );
}

// Row 9.
#[tokio::test]
async fn a_standard_name_reads_its_standard_field_before_custom() {
    let tree = Tree::with(json!({
        "verification": {"lint": "echo standard", "custom": {"lint": "echo custom"}},
        "hooks": {"pre-commit": stage(&["lint"], true)},
    }));
    assert_eq!(
        invoke(&["-v", "pre-commit"], &tree.project, &host(&[])).await,
        (
            0,
            "✓ lint (Nms)\n    stdout:\n      standard\n\nPassed: 1, Failed: 0, Skipped: 0\n"
                .to_owned(),
            String::new()
        )
    );
}

// Row 10.
#[tokio::test]
async fn verbose_failure_shows_whole_stderr_and_stdout_without_a_tail() {
    let tree = passing_and_failing(false);
    assert_eq!(
        invoke(&["pre-commit", "--verbose"], &tree.project, &host(&[])).await,
        (
            1,
            "✓ ok (Nms)\n✗ bad (Nms)\n    stderr:\n      err1\n      err2\n    stdout:\n      one\n      two\n\n\
             Passed: 1, Failed: 1, Skipped: 0\n"
                .to_owned(),
            String::new()
        )
    );
}

fn json_result(
    name: &str,
    command: &str,
    success: bool,
    exit_code: Value,
    output: [Value; 2],
) -> String {
    let [stdout, stderr] = output;
    let result = json!({
        "name": name,
        "command": command,
        "success": success,
        "exit_code": exit_code,
        "duration_ms": 0,
        "skipped": false,
        "skip_reason": null,
        "error": null,
        "stdout": stdout,
        "stderr": stderr,
    });
    serde_json::to_string_pretty(&result).expect("result json")
}

// Row 11.
#[tokio::test]
async fn json_reports_the_stage_and_hides_output_unless_verbose() {
    let tree = passing_and_failing(false);
    let bad = "echo one; echo two; echo err1 >&2; echo err2 >&2; exit 3";
    let document = |results: [String; 2]| {
        let results: Vec<Value> = results
            .iter()
            .map(|result| serde_json::from_str(result).expect("result"))
            .collect();
        let document = json!({
            "stage": "pre-commit",
            "success": false,
            "skipped": false,
            "skip_reason": null,
            "results": results,
        });
        let text = serde_json::to_string_pretty(&document).expect("document") + "\n";
        normalise(&text.replace("\"duration_ms\": 0", "\"duration_ms\": 1"))
    };
    assert_eq!(
        invoke(&["pre-commit", "--json"], &tree.project, &host(&[])).await,
        (
            1,
            document([
                json_result("ok", "true", true, json!(0), [Value::Null, Value::Null]),
                json_result("bad", bad, false, json!(3), [Value::Null, Value::Null]),
            ]),
            String::new()
        )
    );
    assert_eq!(
        invoke(&["pre-commit", "--json", "-v"], &tree.project, &host(&[])).await,
        (
            1,
            document([
                json_result("ok", "true", true, json!(0), [json!(""), json!("")]),
                json_result(
                    "bad",
                    bad,
                    false,
                    json!(3),
                    [json!("one\ntwo\n"), json!("err1\nerr2\n")]
                ),
            ]),
            String::new()
        )
    );
}

// Row 11, ensure_ascii and a skipped stage.
#[tokio::test]
async fn json_escapes_non_ascii_and_reports_a_skipped_stage() {
    let tree = Tree::with(json!({
        "verification": {"custom": {"cafe": "printf 'caf\\303\\251'"}},
        "hooks": {"pre-commit": stage(&["cafe"], true)},
    }));
    let (exit, stdout, stderr) =
        invoke(&["--json", "-v", "pre-commit"], &tree.project, &host(&[])).await;
    assert!(stdout.contains("\"stdout\": \"caf\\u00e9\""), "{stdout}");
    assert_eq!((exit, stderr.as_str()), (0, ""));
    let empty = Tree::new();
    assert_eq!(
        invoke(&["--json", "pre-commit"], &empty.project, &host(&[])).await,
        (
            0,
            "{\n  \"stage\": \"pre-commit\",\n  \"success\": true,\n  \"skipped\": true,\n  \
             \"skip_reason\": \"No hooks configured in project.json\",\n  \"results\": []\n}\n"
                .to_owned(),
            String::new()
        )
    );
}

// Row 12.
#[cfg(unix)]
#[tokio::test]
async fn timeout_returns_promptly_while_a_grandchild_holds_the_pipes() {
    let tree = Tree::new();
    let pidfile = tree.root.join("grandchild.pid");
    let _reaper = Reaper(pidfile.clone());
    let command = format!(
        "sleep 30 & echo $! >> '{}'; exec sleep 30",
        pidfile.display()
    );
    fs::write(
        tree.project.join(".gobby").join("project.json"),
        serde_json::to_vec(&json!({
            "verification": {"custom": {"slow": command}},
            "hooks": {"pre-commit": {"run": ["slow"], "timeout": 1}},
        }))
        .expect("project json"),
    )
    .expect("write project.json");
    let started = Instant::now();
    assert_eq!(
        invoke(&["pre-commit"], &tree.project, &host(&[])).await,
        (
            1,
            "✗ slow (Nms)\n    Error: Command timed out after 1 seconds\n\n\
             Passed: 0, Failed: 1, Skipped: 0\n"
                .to_owned(),
            String::new()
        )
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    let (_, json, _) = invoke(&["pre-commit", "--json"], &tree.project, &host(&[])).await;
    let json: Value =
        serde_json::from_str(&json.replace("\"duration_ms\": N", "\"duration_ms\": 0"))
            .expect("json");
    assert_eq!(json["results"][0]["exit_code"], Value::Null);
    assert_eq!(
        json["results"][0]["error"],
        json!("Command timed out after 1 seconds")
    );
}

// Row 12b. Recorded difference.
#[tokio::test]
async fn the_largest_timeout_runs_without_panicking() {
    let tree = Tree::with(json!({
        "verification": {"custom": {"ok": "true"}},
        "hooks": {"pre-commit": {"run": ["ok"], "timeout": i64::MAX}},
    }));
    assert_eq!(
        invoke(&["pre-commit"], &tree.project, &host(&[])).await,
        (
            0,
            "✓ ok (Nms)\n\nPassed: 1, Failed: 0, Skipped: 0\n".to_owned(),
            String::new()
        )
    );
}

// Row 13.
#[tokio::test]
async fn commands_inherit_the_environment_without_the_virtualenv_pair() {
    let tree = Tree::with(json!({
        "verification": {"custom": {"env": "echo \"${VIRTUAL_ENV-unset} ${VIRTUAL_ENV_PROMPT-unset} ${KEEP-unset}\""}},
        "hooks": {"pre-commit": stage(&["env"], true)},
    }));
    let host = host(&[
        ("VIRTUAL_ENV", "/venv"),
        ("VIRTUAL_ENV_PROMPT", "venv"),
        ("KEEP", "yes"),
    ]);
    assert_eq!(
        invoke(&["-v", "pre-commit"], &tree.project, &host).await,
        (
            0,
            "✓ env (Nms)\n    stdout:\n      unset unset yes\n\nPassed: 1, Failed: 0, Skipped: 0\n"
                .to_owned(),
            String::new()
        )
    );
}

// Row 14.
#[tokio::test]
async fn dry_run_lists_without_running() {
    let empty = Tree::new();
    assert_eq!(
        invoke(&["--dry-run", "pre-commit"], &empty.project, &host(&[])).await,
        (
            0,
            "No commands configured for 'pre-commit'\n".to_owned(),
            String::new()
        )
    );
    let unverified = Tree::with(json!({"hooks": {"pre-commit": stage(&["lint"], true)}}));
    assert_eq!(
        invoke(
            &["--dry-run", "pre-commit"],
            &unverified.project,
            &host(&[])
        )
        .await,
        (
            0,
            "No verification commands defined in project.json\n".to_owned(),
            String::new()
        )
    );
    // A disabled stage is still listed: Python's dry run reads the stage without its switch.
    let listed = Tree::with(json!({
        "verification": {"lint": "touch ran"},
        "hooks": {"pre-commit": {"run": ["lint", "ghost"], "enabled": false}},
    }));
    assert_eq!(
        invoke(&["--dry-run", "pre-commit"], &listed.project, &host(&[])).await,
        (
            0,
            "Would run for 'pre-commit':\n  lint: touch ran\n  ghost: (not defined)\n".to_owned(),
            String::new()
        )
    );
    assert!(!listed.project.join("ran").exists());
}

// Row 15.
#[tokio::test]
async fn child_and_project_text_is_escaped() {
    let raw_name = "esc\u{1b}]0;title\u{7}";
    let raw_ghost = "ghost\u{1b}]0;title\u{7}";
    let command = "printf '\\033[31mout\\n'; printf '\\033[31mred\\n' >&2; exit 1";
    let tree = Tree::with(json!({
        "verification": {"custom": {(raw_name): command}},
        "hooks": {"pre-commit": stage(&[raw_name, raw_ghost], false)},
    }));
    let name = escape_terminal_text(raw_name);
    let ghost = format!(
        "✗ {} (Nms)\n    Error: {}\n\nPassed: 0, Failed: 2, Skipped: 0\n",
        escape_terminal_text(raw_ghost),
        escape_terminal_text(&format!(
            "Command '{raw_ghost}' not defined in verification config"
        ))
    );
    let out = escape_terminal_text("\u{1b}[31mout");
    let red = escape_terminal_text("\u{1b}[31mred");
    assert_eq!(
        invoke(&["pre-commit"], &tree.project, &host(&[])).await,
        (
            1,
            format!("✗ {name} (Nms)\n    {red}\n    stdout tail:\n      {out}\n{ghost}"),
            String::new()
        )
    );
    assert_eq!(
        invoke(&["pre-commit", "-v"], &tree.project, &host(&[])).await,
        (
            1,
            format!("✗ {name} (Nms)\n    stderr:\n      {red}\n    stdout:\n      {out}\n{ghost}"),
            String::new()
        )
    );
    assert_eq!(
        invoke(&["--dry-run", "pre-commit"], &tree.project, &host(&[])).await,
        (
            0,
            format!(
                "Would run for 'pre-commit':\n  {name}: {}\n  {}: (not defined)\n",
                escape_terminal_text(command),
                escape_terminal_text(raw_ghost)
            ),
            String::new()
        )
    );
}

// Row 16.
#[tokio::test]
async fn commands_read_the_inherited_stdin() {
    let tree = Tree::with(json!({
        "verification": {"custom": {"refs": "cat"}},
        "hooks": {"pre-push": stage(&["refs"], true)},
    }));
    let refs = tree.root.join("refs.txt");
    fs::write(&refs, "refs/heads/x 0000\n").expect("refs");
    let mut host = host(&[]);
    host.stdin = Box::new(move || Stdio::from(fs::File::open(&refs).expect("open refs")));
    assert_eq!(
        invoke(&["pre-push", "-v"], &tree.project, &host).await,
        (
            0,
            "✓ refs (Nms)\n    stdout:\n      refs/heads/x 0000\n\nPassed: 1, Failed: 0, Skipped: 0\n"
                .to_owned(),
            String::new()
        )
    );
}

// Row 17.
#[tokio::test]
async fn a_terminal_gets_clicks_colours() {
    let tree = passing_and_failing(false);
    let mut host = host(&[]);
    host.color = true;
    assert_eq!(
        invoke(&["pre-commit"], &tree.project, &host).await,
        (
            1,
            "\u{1b}[32m✓ ok\u{1b}[0m (Nms)\n\u{1b}[31m✗ bad\u{1b}[0m (Nms)\n    err1\n    stdout tail:\n      one\n      two\n\n\
             Passed: 1, Failed: 1, Skipped: 0\n"
                .to_owned(),
            String::new()
        )
    );
}

// Recorded difference.
#[tokio::test]
async fn undecodable_output_keeps_the_exit_status() {
    let tree = Tree::with(json!({
        "verification": {"custom": {"bytes": "printf 'a\\377b\\r\\nc'"}},
        "hooks": {"pre-commit": stage(&["bytes"], true)},
    }));
    assert_eq!(
        invoke(&["-v", "pre-commit"], &tree.project, &host(&[])).await,
        (
            0,
            "✓ bytes (Nms)\n    stdout:\n      a\u{fffd}b\n      c\n\nPassed: 1, Failed: 0, Skipped: 0\n"
                .to_owned(),
            String::new()
        )
    );
}

// Row 18. Captured from Python's click command in-process.
#[tokio::test]
async fn an_invalid_stage_is_named_by_its_python_repr() {
    let tree = Tree::new();
    let cases = [
        ("a\u{1}b\tc", "'a\\x01b\\tc'"),
        ("it's", "\"it's\""),
        (
            "\u{e9}\u{200b}\u{1f600}\u{7f}",
            "'\u{e9}\\u200b\u{1f600}\\x7f'",
        ),
    ];
    for (stage, repr) in cases {
        let (exit, stdout, stderr) = invoke(&[stage], &tree.project, &host(&[])).await;
        assert_eq!(
            stderr,
            format!(
                "{USAGE}Invalid value for '{{pre-commit|pre-push|pre-merge}}': {repr} is not one \
                 of 'pre-commit', 'pre-push', 'pre-merge'.\n"
            ),
            "{stage:?}"
        );
        assert_eq!((exit, stdout.as_str()), (2, ""), "{stage:?}");
    }
}

// Row 19. Recorded difference: TAB in child output prints escaped (lead 7f136543), beside an
// ESC control in the same lines.
#[tokio::test]
async fn a_tab_in_child_output_prints_escaped() {
    let tree = Tree::with(json!({
        "verification": {"custom": {
            "tabs": "printf 'o\\tp\\033[0m\\n'; printf 'e\\tf\\033[0m\\n' >&2; exit 1",
        }},
        "hooks": {"pre-commit": stage(&["tabs"], true)},
    }));
    assert_eq!(
        invoke(&["pre-commit"], &tree.project, &host(&[])).await,
        (
            1,
            "✗ tabs (Nms)\n    e\\tf\\u{1b}[0m\n    stdout tail:\n      o\\tp\\u{1b}[0m\n\n\
             Passed: 0, Failed: 1, Skipped: 0\n"
                .to_owned(),
            String::new()
        )
    );
}

// Row 20. Python's strip set includes U+001C..=U+001F (23401 N1, lead 03089a87).
#[tokio::test]
async fn trimming_uses_pythons_whitespace() {
    let tree = Tree::with(json!({
        "verification": {"custom": {"seps": "printf 'a\\034\\034'; printf '\\034 e\\n' >&2; exit 1"}},
        "hooks": {"pre-commit": stage(&["seps"], true)},
    }));
    assert_eq!(
        invoke(&["pre-commit"], &tree.project, &host(&[])).await,
        (
            1,
            "✗ seps (Nms)\n    e\n    stdout tail:\n      a\n\nPassed: 0, Failed: 1, Skipped: 0\n"
                .to_owned(),
            String::new()
        )
    );
}

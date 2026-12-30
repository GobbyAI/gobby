//! `gobby rollback` against a real generation store in a temporary bin dir, with Python's
//! text as the forecast (`tests/cli/test_rollback.py`, `src/gobby/cli/rollback.py`).

use std::fs;
use std::path::Path;
use std::time::SystemTime;

use chrono::{DateTime, Duration, Local, NaiveDate, TimeZone, Utc};
use gobby_core::installed_set::promotion::generations::{
    pin_generation, retain_outgoing, set_hold,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::run;
use crate::command::operator::OperatorOutput;

const GROUP_HELP: &str = "Usage: gobby rollback [OPTIONS] COMMAND [ARGS]...

  List, pin and hold retained binary generations, and restore one as the
  installed set.

Options:
  --help  Show this message and exit.

Commands:
  burn     Forbid promoting the version GENERATION records for a binary...
  hold     Keep the retained generations of a window from pruning, so a...
  list     List the retained generations, oldest first.
  pin      Pin a generation until a time; `pin extend` moves the expiry...
  restore  Put a retained generation back as the installed binaries and...
  unpin    Remove GENERATION's pin, if it has one.
";
const LIST_HELP: &str = "Usage: gobby rollback list [OPTIONS]

  List the retained generations, oldest first.

Options:
  --json  Print a JSON array, oldest first.
  --help  Show this message and exit.
";
const PIN_GROUP_HELP: &str = "Usage: gobby rollback pin [OPTIONS] COMMAND [ARGS]...

  Pin a generation until a time; `pin extend` moves the expiry of an existing
  pin.

Options:
  --help  Show this message and exit.

Commands:
  extend  Move the expiry of GENERATION's pin to a time.
";
const PIN_HELP: &str = "Usage: gobby rollback pin pin [OPTIONS] GENERATION

  Pin GENERATION (id or sequence number) until a time, so pruning keeps it.

Options:
  --until TIME  ISO-8601 time (naive is local), or +<N>m / +<N>h from now.
                [required]
  --task TEXT   Task that holds the pin, by reference.
  --help        Show this message and exit.
";
const PIN_EXTEND_HELP: &str = "Usage: gobby rollback pin extend [OPTIONS] GENERATION

  Move the expiry of GENERATION's pin to a time.

Options:
  --until TIME  ISO-8601 time (naive is local), or +<N>m / +<N>h from now.
                [required]
  --help        Show this message and exit.
";
const UNPIN_HELP: &str = "Usage: gobby rollback unpin [OPTIONS] GENERATION

  Remove GENERATION's pin, if it has one.

Options:
  --help  Show this message and exit.
";
const HOLD_GROUP_HELP: &str = "Usage: gobby rollback hold [OPTIONS] COMMAND [ARGS]...

  Keep the retained generations of a window from pruning, so a rollback can
  reach them.

Options:
  --help  Show this message and exit.

Commands:
  clear   Clear the stored hold and any task-bound landing freeze of the...
  extend  Move the expiry of the stored hold for the holder of its token.
  set     Hold the generations until a time; prints the token that...
  status  Show the stored hold.
";
const HOLD_SET_HELP: &str = "Usage: gobby rollback hold set [OPTIONS]

  Hold the generations until a time; prints the token that extends or ends it.

Options:
  --task TEXT     Task that owns the hold, by reference.  [required]
  --session TEXT  Session that owns the hold (default: $GOBBY_SESSION_ID, else
                  operator).
  --until TIME    ISO-8601 time (naive is local), or +<N>m / +<N>h from now.
                  [required]
  --help          Show this message and exit.
";
const HOLD_EXTEND_HELP: &str = "Usage: gobby rollback hold extend [OPTIONS]

  Move the expiry of the stored hold for the holder of its token.

Options:
  --hold-token TEXT  Token printed by hold set.  [required]
  --until TIME       ISO-8601 time (naive is local), or +<N>m / +<N>h from
                     now.  [required]
  --help             Show this message and exit.
";
const HOLD_STATUS_HELP: &str = "Usage: gobby rollback hold status [OPTIONS]

  Show the stored hold. The token is never printed.

Options:
  --json  Print the hold as a JSON object.
  --help  Show this message and exit.
";
const BURN_HELP: &str = "Usage: gobby rollback burn [OPTIONS] GENERATION

  Forbid promoting the version GENERATION records for a binary again.

Options:
  --bin [gcode|gdaemon|ghook|gclient|gmcp|gterm]
                                  Managed binary whose recorded version is
                                  burned.  [default: gdaemon]
  --help                          Show this message and exit.
";

const FUTURE_TEXT: &str = "2099-06-15T12:00:00+00:00";
const LATER_TEXT: &str = "2100-06-15T12:00:00+00:00";
const NOW_TEXT: &str = "2026-11-17T12:00:00.123456+00:00";
const FIRST: &str = "000001-20261117T120000Z";
const SECOND: &str = "000002-20261117T120000Z";

/// 2026-11-17T12:00:00.123456789Z: sub-microsecond digits that every printed time drops.
fn now() -> SystemTime {
    instant_at(
        Utc.with_ymd_and_hms(2026, 11, 17, 12, 0, 0).unwrap() + Duration::nanoseconds(123_456_789),
    )
}

fn instant_at(moment: DateTime<Utc>) -> SystemTime {
    SystemTime::from(moment)
}

fn instant(text: &str) -> SystemTime {
    instant_at(
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc),
    )
}

fn bin() -> TempDir {
    tempfile::tempdir().unwrap()
}

fn rollback(bin: &Path, words: &[&str]) -> OperatorOutput {
    rollback_as(bin, words, None, now())
}

fn rollback_as(
    bin: &Path,
    words: &[&str],
    session: Option<&str>,
    at: SystemTime,
) -> OperatorOutput {
    let arguments: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
    run(&arguments, bin, session, at)
}

fn printed(stdout: &str) -> OperatorOutput {
    OperatorOutput {
        stdout: stdout.into(),
        ..OperatorOutput::default()
    }
}

fn failed(exit: i32, stderr: &str) -> OperatorOutput {
    OperatorOutput {
        exit,
        stderr: stderr.into(),
        ..OperatorOutput::default()
    }
}

/// Click's usage error for `gobby rollback COMMAND`, whose usage line ends in `shape`.
fn misused(command: &str, shape: &str, message: &str) -> OperatorOutput {
    let program = format!("gobby rollback {command}").trim_end().to_owned();
    failed(
        2,
        &format!("Usage: {program} [OPTIONS]{shape}\nTry '{program} --help' for help.\n\nError: {message}\n"),
    )
}

/// Installs a managed binary with the release receipt a real promotion leaves beside it.
fn seed(bin: &Path, name: &str, payload: &[u8], version: Option<&str>) {
    fs::write(bin.join(name), payload).unwrap();
    let receipt = json!({
        "artifact_sha256": format!("{:x}", Sha256::digest(payload)),
        "source_identity": format!("src-{name}"),
        "version": version,
    });
    fs::write(
        bin.join(format!(".{name}-release-identity.json")),
        receipt.to_string(),
    )
    .unwrap();
}

/// Installs each member, then retains the installed set as a generation; returns its id.
fn publish(bin: &Path, members: &[(&str, &[u8], Option<&str>)]) -> String {
    for (name, payload, version) in members {
        seed(bin, name, payload, *version);
    }
    let names: Vec<&str> = members.iter().map(|(name, _, _)| *name).collect();
    retain_outgoing(bin, &names, now()).unwrap().unwrap()
}

fn pin(bin: &Path, id: &str) {
    pin_generation(bin, id, instant(FUTURE_TEXT), None, None, now()).unwrap();
}

fn hold(bin: &Path, task: &str) -> String {
    set_hold(bin, task, "s-1", instant(FUTURE_TEXT), now()).unwrap()
}

fn state(bin: &Path) -> Value {
    fs::read_to_string(bin.join("generations").join("state.json"))
        .map(|text| serde_json::from_str(&text).unwrap())
        .unwrap_or_else(|_| json!({}))
}

/// Two generations: gdaemon 1.0.0 with an unversioned ghook, then gdaemon 1.1.0 installed.
fn two_generations(bin: &Path) {
    publish(
        bin,
        &[
            ("gdaemon", b"build-one", Some("1.0.0")),
            ("ghook", b"hook-one", None),
        ],
    );
    publish(bin, &[("gdaemon", b"build-two", Some("1.1.0"))]);
}

/// Python's `datetime.isoformat()` of an aware UTC time with no fraction.
fn utc_text(moment: DateTime<Utc>) -> String {
    moment.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
}

#[test]
fn group_help_lists_every_subcommand() {
    let bin = bin();

    assert_eq!(rollback(bin.path(), &["--help"]), printed(GROUP_HELP));
}

#[test]
fn group_without_a_command_prints_its_help_as_a_usage_error() {
    let bin = bin();

    assert_eq!(rollback(bin.path(), &[]), failed(2, GROUP_HELP));
}

#[test]
fn group_names_an_unknown_command() {
    let bin = bin();

    assert_eq!(
        rollback(bin.path(), &["nope"]),
        misused("", " COMMAND [ARGS]...", "No such command 'nope'."),
    );
}

#[test]
fn every_command_prints_pythons_help() {
    let bin = bin();
    let cases: &[(&[&str], &str)] = &[
        (&["list", "--help"], LIST_HELP),
        (&["pin", "--help"], PIN_GROUP_HELP),
        (&["pin", "1", "--help"], PIN_HELP),
        (&["pin", "extend", "--help"], PIN_EXTEND_HELP),
        (&["unpin", "--help"], UNPIN_HELP),
        (&["hold", "--help"], HOLD_GROUP_HELP),
        (&["hold", "set", "--help"], HOLD_SET_HELP),
        (&["hold", "extend", "--help"], HOLD_EXTEND_HELP),
        (&["hold", "status", "--help"], HOLD_STATUS_HELP),
        (&["burn", "--help"], BURN_HELP),
    ];

    for (words, help) in cases {
        assert_eq!(rollback(bin.path(), words), printed(help), "{words:?}");
    }
}

#[test]
fn unported_commands_refuse_until_their_pair_lands() {
    let bin = bin();

    assert_eq!(
        rollback(bin.path(), &["restore", "1"]),
        failed(1, "Error: gobby rollback restore is not ported yet.\n"),
    );
}

#[test]
fn list_reports_that_there_are_no_generations() {
    let bin = bin();

    assert_eq!(
        rollback(bin.path(), &["list"]),
        printed("No generations are retained.\n")
    );
}

#[test]
fn list_json_is_an_empty_array_without_generations() {
    let bin = bin();

    assert_eq!(rollback(bin.path(), &["list", "--json"]), printed("[]\n"));
}

#[test]
fn list_prints_one_line_per_generation_with_its_markers() {
    let bin = bin();
    two_generations(bin.path());
    pin(bin.path(), FIRST);
    hold(bin.path(), "t-1");

    assert_eq!(
        rollback(bin.path(), &["list"]),
        printed(&format!(
            "#1 {FIRST}  gdaemon 1.0.0, ghook unversioned  [pinned, held]\n\
             #2 {SECOND}  gdaemon 1.1.0  [held, installed]\n"
        )),
    );
}

#[test]
fn list_marks_only_the_generation_matching_the_installed_gdaemon() {
    let bin = bin();
    two_generations(bin.path());

    assert_eq!(
        rollback(bin.path(), &["list"]),
        printed(&format!(
            "#1 {FIRST}  gdaemon 1.0.0, ghook unversioned\n\
             #2 {SECOND}  gdaemon 1.1.0  [installed]\n"
        )),
    );
}

#[test]
fn list_json_describes_each_generation_with_pythons_keys_and_indent() {
    let bin = bin();
    two_generations(bin.path());
    pin(bin.path(), FIRST);
    hold(bin.path(), "t-1");

    let expected = format!(
        r#"[
  {{
    "id": "{FIRST}",
    "seq": 1,
    "created_at": "{NOW_TEXT}",
    "members": {{
      "gdaemon": "1.0.0",
      "ghook": null
    }},
    "pinned": true,
    "held": true,
    "installed": false
  }},
  {{
    "id": "{SECOND}",
    "seq": 2,
    "created_at": "{NOW_TEXT}",
    "members": {{
      "gdaemon": "1.1.0"
    }},
    "pinned": false,
    "held": true,
    "installed": true
  }}
]
"#
    );
    assert_eq!(
        rollback(bin.path(), &["list", "--json"]),
        printed(&expected)
    );
}

#[test]
fn list_drops_an_expired_pin_and_hold_from_the_markers() {
    let bin = bin();
    two_generations(bin.path());
    pin(bin.path(), FIRST);
    hold(bin.path(), "t-1");
    let after = instant("2100-01-01T00:00:00+00:00");

    assert_eq!(
        rollback_as(bin.path(), &["list"], None, after),
        printed(&format!(
            "#1 {FIRST}  gdaemon 1.0.0, ghook unversioned\n\
             #2 {SECOND}  gdaemon 1.1.0  [installed]\n"
        )),
    );
}

#[test]
fn list_escapes_control_characters_in_a_recorded_version() {
    let bin = bin();
    publish(
        bin.path(),
        &[("gdaemon", b"build-one", Some("1.0\u{1b}[2J"))],
    );

    assert_eq!(
        rollback(bin.path(), &["list"]),
        printed(&format!(
            "#1 {FIRST}  gdaemon 1.0\\u{{1b}}[2J  [installed]\n"
        )),
    );
}

#[test]
fn list_usage_errors_match_click() {
    let bin = bin();

    assert_eq!(
        rollback(bin.path(), &["list", "a", "b"]),
        misused("list", "", "Got unexpected extra arguments (a b)"),
    );
    assert_eq!(
        rollback(bin.path(), &["list", "extra"]),
        misused("list", "", "Got unexpected extra argument (extra)"),
    );
    assert_eq!(
        rollback(bin.path(), &["list", "--nope"]),
        misused("list", "", "No such option '--nope'."),
    );
    assert_eq!(
        rollback(bin.path(), &["list", "--json=1"]),
        failed(2, "Error: Option '--json' does not take a value.\n"),
    );
}

#[test]
fn pin_by_sequence_number_stores_the_pin_and_names_it() {
    let bin = bin();
    let id = publish(bin.path(), &[("gdaemon", b"build-one", Some("1.0.0"))]);

    let output = rollback(bin.path(), &["pin", "1", "--until", FUTURE_TEXT]);

    assert_eq!(
        output,
        printed(&format!("Pinned generation {id} until {FUTURE_TEXT}.\n"))
    );
    assert_eq!(
        state(bin.path())["pins"][&id],
        json!({"task_id": null, "session_id": "operator", "set_at": NOW_TEXT, "until": FUTURE_TEXT}),
    );
}

#[test]
fn pin_by_id_records_the_task_and_the_session_from_the_environment() {
    let bin = bin();
    let id = publish(bin.path(), &[("gdaemon", b"build-one", Some("1.0.0"))]);

    let output = rollback_as(
        bin.path(),
        &["pin", &id, "--until", FUTURE_TEXT, "--task", "t-9"],
        Some("sess-env"),
        now(),
    );

    assert_eq!(
        output,
        printed(&format!("Pinned generation {id} until {FUTURE_TEXT}.\n"))
    );
    let stored = &state(bin.path())["pins"][&id];
    assert_eq!(
        (&stored["task_id"], &stored["session_id"]),
        (&json!("t-9"), &json!("sess-env"))
    );
}

#[test]
fn pin_relative_until_counts_from_now_to_the_microsecond() {
    let bin = bin();
    let first = publish(bin.path(), &[("gdaemon", b"build-one", Some("1.0.0"))]);
    let second = publish(bin.path(), &[("gdaemon", b"build-two", Some("1.1.0"))]);

    let hours = rollback(bin.path(), &["pin", "1", "--until", "+2h"]);
    let minutes = rollback(bin.path(), &["pin", "2", "--until", "+30m"]);

    let two_hours = "2026-11-17T14:00:00.123456+00:00";
    let thirty_minutes = "2026-11-17T12:30:00.123456+00:00";
    assert_eq!(
        hours,
        printed(&format!("Pinned generation {first} until {two_hours}.\n"))
    );
    assert_eq!(
        minutes,
        printed(&format!(
            "Pinned generation {second} until {thirty_minutes}.\n"
        ))
    );
    let pins = &state(bin.path())["pins"];
    assert_eq!(
        (&pins[&first]["until"], &pins[&second]["until"]),
        (&json!(two_hours), &json!(thirty_minutes))
    );
}

#[test]
fn pin_relative_until_accepts_unicode_decimal_digits() {
    let bin = bin();
    let id = publish(bin.path(), &[("gdaemon", b"build-one", Some("1.0.0"))]);

    let result = rollback(bin.path(), &["pin", "1", "--until", "+٣０m"]);

    let until = "2026-11-17T12:30:00.123456+00:00";
    assert_eq!(
        result,
        printed(&format!("Pinned generation {id} until {until}.\n"))
    );
    assert_eq!(state(bin.path())["pins"][&id]["until"], until);
}

#[test]
fn until_refuses_utc_dates_outside_pythons_datetime_range() {
    let bin = bin();
    publish(bin.path(), &[("gdaemon", b"build-one", Some("1.0.0"))]);
    let original = state(bin.path());

    for until in [
        "+100000000h",
        "9999-12-31T23:59:59-01:00",
        "0001-01-01T00:00:00+01:00",
    ] {
        assert_eq!(
            rollback(bin.path(), &["pin", "1", "--until", until]),
            failed(1, "Error: date value out of range\n"),
            "{until}"
        );
    }
    assert_eq!(state(bin.path()), original);
}

#[test]
fn until_reads_the_iso_forms_python_accepts() {
    let cases = [
        ("2099-06-15T12:00:00Z", FUTURE_TEXT),
        ("2099-06-15 12:00:00+00:00", FUTURE_TEXT),
        ("2099-06-15T14:00:00+02:00", FUTURE_TEXT),
        (
            "2099-06-15T12:00:00.5+00:00",
            "2099-06-15T12:00:00.500000+00:00",
        ),
        ("2099-06-15T12:00+00:00", FUTURE_TEXT),
    ];

    for (given, stored) in cases {
        let bin = bin();
        let id = publish(bin.path(), &[("gdaemon", b"build-one", Some("1.0.0"))]);

        let output = rollback(bin.path(), &["pin", "1", "--until", given]);

        assert_eq!(
            output,
            printed(&format!("Pinned generation {id} until {stored}.\n")),
            "{given}"
        );
        assert_eq!(
            state(bin.path())["pins"][&id]["until"],
            json!(stored),
            "{given}"
        );
    }
}

#[test]
fn until_reads_a_naive_time_or_date_as_local_time() {
    let midnight = NaiveDate::from_ymd_opt(2099, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    let expected = utc_text(
        Local
            .from_local_datetime(&midnight)
            .single()
            .unwrap()
            .with_timezone(&Utc),
    );

    for given in ["2099-01-01T00:00:00", "2099-01-01"] {
        let bin = bin();

        let output = rollback(
            bin.path(),
            &["hold", "set", "--task", "t-1", "--until", given],
        );

        assert_eq!(output.exit, 0, "{given}: {output:?}");
        assert_eq!(
            state(bin.path())["hold"]["expires_at"],
            json!(expected),
            "{given}"
        );
    }
}

#[test]
fn until_rejects_times_that_are_neither_iso_nor_relative() {
    for until in ["soon", "+2d", "+h"] {
        let bin = bin();

        let output = rollback(
            bin.path(),
            &["hold", "set", "--task", "t-1", "--until", until],
        );

        let message = format!(
            "Invalid value for '--until': '{until}' is not an ISO-8601 time or +<N>m / +<N>h"
        );
        assert_eq!(output, misused("hold set", "", &message), "{until}");
        assert_eq!(state(bin.path()), json!({}), "{until}");
    }
}

#[test]
fn until_quotes_an_invalid_value_as_python_repr_does() {
    let bin = bin();

    assert_eq!(
        rollback(bin.path(), &["pin", "99", "--until", "it's"]),
        misused(
            "pin pin",
            " GENERATION",
            "Invalid value for '--until': \"it's\" is not an ISO-8601 time or +<N>m / +<N>h",
        ),
    );
    assert_eq!(
        rollback(bin.path(), &["pin", "99", "--until", "a\u{1b}b"]),
        misused(
            "pin pin",
            " GENERATION",
            "Invalid value for '--until': 'a\\x1bb' is not an ISO-8601 time or +<N>m / +<N>h",
        ),
    );
}

#[test]
fn until_takes_the_last_value_given() {
    let bin = bin();

    assert_eq!(
        rollback(
            bin.path(),
            &["pin", "99", "--until", "soon", "--until", "+2h"]
        ),
        failed(1, "Error: no generation matches '99'\n"),
    );
}

#[test]
fn pin_refuses_a_generation_that_is_already_pinned() {
    let bin = bin();
    let id = publish(bin.path(), &[("gdaemon", b"build-one", Some("1.0.0"))]);
    pin(bin.path(), &id);

    assert_eq!(
        rollback(bin.path(), &["pin", "1", "--until", LATER_TEXT]),
        failed(1, &format!("Error: generation {id} is already pinned\n")),
    );
    assert_eq!(state(bin.path())["pins"][&id]["until"], json!(FUTURE_TEXT));
}

#[test]
fn pin_names_an_unknown_generation_before_checking_the_expiry() {
    let bin = bin();

    assert_eq!(
        rollback(
            bin.path(),
            &["pin", "99", "--until", "2000-01-01T00:00:00+00:00"]
        ),
        failed(1, "Error: no generation matches '99'\n"),
    );
}

#[test]
fn pin_refuses_an_expiry_that_is_not_later_than_now() {
    let bin = bin();
    publish(bin.path(), &[("gdaemon", b"build-one", Some("1.0.0"))]);
    let before = state(bin.path());

    assert_eq!(
        rollback(
            bin.path(),
            &["pin", "1", "--until", "2000-01-01T00:00:00+00:00"]
        ),
        failed(
            1,
            "Error: pin expiry 2000-01-01T00:00:00+00:00 is not later than now\n"
        ),
    );
    assert_eq!(state(bin.path()), before);
}

#[test]
fn pin_usage_errors_match_click() {
    let bin = bin();

    assert_eq!(rollback(bin.path(), &["pin"]), failed(2, PIN_GROUP_HELP));
    assert_eq!(
        rollback(bin.path(), &["pin", "1"]),
        misused("pin pin", " GENERATION", "Missing option '--until'."),
    );
    assert_eq!(
        rollback(bin.path(), &["pin", "--until", "+2h"]),
        misused("pin pin", " GENERATION", "Missing argument 'GENERATION'."),
    );
    assert_eq!(
        rollback(bin.path(), &["pin", "--nope"]),
        misused("pin pin", " GENERATION", "No such option '--nope'."),
    );
    assert_eq!(
        rollback(bin.path(), &["pin", "1", "--until"]),
        failed(2, "Error: Option '--until' requires an argument.\n"),
    );
    assert_eq!(
        rollback(bin.path(), &["pin", "extend", "1"]),
        misused("pin extend", " GENERATION", "Missing option '--until'."),
    );
}

#[test]
fn pin_extend_moves_an_existing_pin_to_the_new_expiry() {
    let bin = bin();
    let id = publish(bin.path(), &[("gdaemon", b"build-one", Some("1.0.0"))]);
    pin(bin.path(), &id);

    let output = rollback(bin.path(), &["pin", "extend", &id, "--until", LATER_TEXT]);

    assert_eq!(
        output,
        printed(&format!(
            "Extended the pin on generation {id} until {LATER_TEXT}.\n"
        ))
    );
    assert_eq!(state(bin.path())["pins"][&id]["until"], json!(LATER_TEXT));
}

#[test]
fn pin_extend_relative_until_counts_from_now() {
    let bin = bin();
    let id = publish(bin.path(), &[("gdaemon", b"build-one", Some("1.0.0"))]);
    pin(bin.path(), &id);

    let output = rollback(bin.path(), &["pin", "extend", "1", "--until", "+4h"]);

    let four_hours = "2026-11-17T16:00:00.123456+00:00";
    assert_eq!(
        output,
        printed(&format!(
            "Extended the pin on generation {id} until {four_hours}.\n"
        ))
    );
    assert_eq!(state(bin.path())["pins"][&id]["until"], json!(four_hours));
}

#[test]
fn pin_extend_refuses_a_generation_without_a_pin() {
    let bin = bin();
    let id = publish(bin.path(), &[("gdaemon", b"build-one", Some("1.0.0"))]);

    assert_eq!(
        rollback(bin.path(), &["pin", "extend", "1", "--until", LATER_TEXT]),
        failed(1, &format!("Error: generation {id} is not pinned\n")),
    );
}

#[test]
fn unpin_removes_the_pin_and_reports_whether_one_was_removed() {
    let bin = bin();
    let id = publish(bin.path(), &[("gdaemon", b"build-one", Some("1.0.0"))]);
    pin(bin.path(), &id);

    let removed = rollback(bin.path(), &["unpin", &id]);
    let nothing_to_remove = rollback(bin.path(), &["unpin", "1"]);

    assert_eq!(removed, printed(&format!("Unpinned generation {id}.\n")));
    assert_eq!(
        nothing_to_remove,
        printed(&format!("Generation {id} was not pinned.\n"))
    );
    assert_eq!(state(bin.path())["pins"], json!({}));
}

#[test]
fn unpin_usage_errors_match_click() {
    let bin = bin();

    assert_eq!(
        rollback(bin.path(), &["unpin"]),
        misused("unpin", " GENERATION", "Missing argument 'GENERATION'."),
    );
    assert_eq!(
        rollback(bin.path(), &["unpin", "99"]),
        failed(1, "Error: no generation matches '99'\n"),
    );
}

#[test]
fn hold_set_prints_the_token_once_on_its_own_line_and_stores_it() {
    let bin = bin();

    let output = rollback(
        bin.path(),
        &["hold", "set", "--task", "t-1", "--until", FUTURE_TEXT],
    );

    let stored = state(bin.path())["hold"].clone();
    let token = stored["token"].as_str().unwrap_or_default();
    assert_eq!(
        output,
        printed(&format!(
            "Hold set for task t-1 until {FUTURE_TEXT}.\nhold token: {token}\n"
        )),
    );
    assert_eq!(token.len(), 43);
    assert_eq!(
        (
            &stored["task_id"],
            &stored["session_id"],
            &stored["set_at"],
            &stored["expires_at"]
        ),
        (
            &json!("t-1"),
            &json!("operator"),
            &json!(NOW_TEXT),
            &json!(FUTURE_TEXT)
        ),
    );
}

#[test]
fn hold_set_takes_its_session_from_the_environment_unless_one_is_given() {
    let from_env = bin();
    let explicit = bin();
    let words = ["hold", "set", "--task", "t-1", "--until", FUTURE_TEXT];

    let env_output = rollback_as(from_env.path(), &words, Some("sess-env"), now());
    let flag_output = rollback_as(
        explicit.path(),
        &[&words[..], &["--session", "sess-flag"]].concat(),
        Some("sess-env"),
        now(),
    );

    assert_eq!((env_output.exit, flag_output.exit), (0, 0));
    assert_eq!(
        state(from_env.path())["hold"]["session_id"],
        json!("sess-env")
    );
    assert_eq!(
        state(explicit.path())["hold"]["session_id"],
        json!("sess-flag")
    );
}

#[test]
fn hold_set_relative_until_counts_from_now() {
    let bin = bin();

    let output = rollback(bin.path(), &["hold", "set", "--task=t-1", "--until=+2h"]);

    assert_eq!(output.exit, 0, "{output:?}");
    assert_eq!(
        state(bin.path())["hold"]["expires_at"],
        json!("2026-11-17T14:00:00.123456+00:00")
    );
}

#[test]
fn hold_set_requires_a_task_and_writes_nothing() {
    let bin = bin();

    assert_eq!(
        rollback(bin.path(), &["hold", "set", "--until", FUTURE_TEXT]),
        misused("hold set", "", "Missing option '--task'."),
    );
    assert_eq!(state(bin.path()), json!({}));
}

#[test]
fn hold_set_refuses_while_another_hold_is_unexpired_and_prints_no_token() {
    let bin = bin();
    hold(bin.path(), "t-1");

    assert_eq!(
        rollback(
            bin.path(),
            &["hold", "set", "--task", "t-2", "--until", FUTURE_TEXT]
        ),
        failed(
            1,
            &format!("Error: hold is already set by task t-1 until {FUTURE_TEXT}\n")
        ),
    );
}

#[test]
fn hold_set_refusal_escapes_the_stored_task() {
    let bin = bin();
    hold(bin.path(), "t\u{1b}[2J");

    assert_eq!(
        rollback(
            bin.path(),
            &["hold", "set", "--task", "t-2", "--until", FUTURE_TEXT]
        ),
        failed(
            1,
            &format!("Error: hold is already set by task t\\u{{1b}}[2J until {FUTURE_TEXT}\n")
        ),
    );
}

#[test]
fn hold_extend_moves_the_expiry_for_the_token_holder() {
    let bin = bin();
    let token = hold(bin.path(), "t-1");

    let output = rollback(
        bin.path(),
        &[
            "hold",
            "extend",
            "--hold-token",
            &token,
            "--until",
            LATER_TEXT,
        ],
    );

    assert_eq!(
        output,
        printed(&format!("Hold extended until {LATER_TEXT}.\n"))
    );
    assert_eq!(state(bin.path())["hold"]["expires_at"], json!(LATER_TEXT));
}

#[test]
fn hold_extend_refuses_a_token_that_is_not_the_holders() {
    let bin = bin();
    hold(bin.path(), "t-1");

    assert_eq!(
        rollback(
            bin.path(),
            &[
                "hold",
                "extend",
                "--hold-token",
                "not-the-token",
                "--until",
                LATER_TEXT
            ]
        ),
        failed(1, "Error: generation hold token does not match\n"),
    );
    assert_eq!(state(bin.path())["hold"]["expires_at"], json!(FUTURE_TEXT));
}

#[test]
fn hold_extend_requires_the_token() {
    let bin = bin();

    assert_eq!(
        rollback(bin.path(), &["hold", "extend", "--until", "+2h"]),
        misused("hold extend", "", "Missing option '--hold-token'."),
    );
}

#[test]
fn hold_status_says_when_no_hold_is_stored() {
    let bin = bin();

    assert_eq!(
        rollback(bin.path(), &["hold", "status"]),
        printed("No generation hold is set.\n")
    );
    assert_eq!(
        rollback(bin.path(), &["hold", "status", "--json"]),
        printed("null\n")
    );
}

#[test]
fn hold_status_describes_the_hold_without_its_token() {
    let bin = bin();
    hold(bin.path(), "t-1");

    assert_eq!(
        rollback(bin.path(), &["hold", "status"]),
        printed(&format!(
            "Hold (active) for task t-1 by session s-1, set {NOW_TEXT}, expires {FUTURE_TEXT}.\n"
        )),
    );
    assert_eq!(
        rollback_as(bin.path(), &["hold", "status"], None, instant(LATER_TEXT)),
        printed(&format!(
            "Hold (expired) for task t-1 by session s-1, set {NOW_TEXT}, expires {FUTURE_TEXT}.\n"
        )),
    );
}

#[test]
fn hold_status_json_is_pythons_compact_object_without_the_token() {
    let bin = bin();
    hold(bin.path(), "t-1");

    assert_eq!(
        rollback(bin.path(), &["hold", "status", "--json"]),
        printed(&format!(
            "{{\"task_id\": \"t-1\", \"session_id\": \"s-1\", \"set_at\": \"{NOW_TEXT}\", \
             \"expires_at\": \"{FUTURE_TEXT}\", \"first_seq\": 1, \"expired\": false}}\n"
        )),
    );
}

#[test]
fn hold_status_escapes_the_stored_values() {
    let bin = bin();
    set_hold(
        bin.path(),
        "t\u{1b}1",
        "s\u{7}1",
        instant(FUTURE_TEXT),
        now(),
    )
    .unwrap();
    let mut stored = state(bin.path());
    stored["hold"]["set_at"] = json!(format!("{NOW_TEXT}\r"));
    stored["hold"]["expires_at"] = json!(format!("{FUTURE_TEXT}\n"));
    fs::write(
        bin.path().join("generations/state.json"),
        serde_json::to_vec(&stored).unwrap(),
    )
    .unwrap();

    assert_eq!(
        rollback(bin.path(), &["hold", "status"]),
        printed(&format!(
            "Hold (active) for task t\\u{{1b}}1 by session s\\u{{7}}1, \
             set {NOW_TEXT}\\r, expires {FUTURE_TEXT}\\n.\n"
        )),
    );
    assert_eq!(
        rollback(
            bin.path(),
            &["hold", "set", "--task", "t-2", "--until", FUTURE_TEXT]
        ),
        failed(
            1,
            &format!("Error: hold is already set by task t\\u{{1b}}1 until {FUTURE_TEXT}\\n\n")
        ),
    );
}

#[test]
fn hold_group_usage_errors_match_click() {
    let bin = bin();

    assert_eq!(rollback(bin.path(), &["hold"]), failed(2, HOLD_GROUP_HELP));
    assert_eq!(
        rollback(bin.path(), &["hold", "nope"]),
        misused("hold", " COMMAND [ARGS]...", "No such command 'nope'."),
    );
}

#[test]
fn burn_records_the_generations_gdaemon_version_as_burned() {
    let bin = bin();
    let id = publish(bin.path(), &[("gdaemon", b"build-one", Some("1.0.0"))]);

    let output = rollback(bin.path(), &["burn", &id]);

    assert_eq!(
        output,
        printed(&format!("Burned gdaemon 1.0.0 from generation {id}.\n"))
    );
    assert_eq!(
        state(bin.path())["burned"]["gdaemon"]["1.0.0"]["generation"],
        json!(id)
    );
}

#[test]
fn burn_names_the_binary_given_with_bin() {
    let bin = bin();
    let id = publish(
        bin.path(),
        &[
            ("gdaemon", b"build-one", Some("1.0.0")),
            ("ghook", b"hook-one", Some("2.0.0")),
        ],
    );

    let output = rollback(bin.path(), &["burn", "1", "--bin", "ghook"]);

    assert_eq!(
        output,
        printed(&format!("Burned ghook 2.0.0 from generation {id}.\n"))
    );
    let burned = &state(bin.path())["burned"];
    assert_eq!(
        (&burned["ghook"]["2.0.0"]["generation"], &burned["gdaemon"]),
        (&json!(id), &Value::Null)
    );
}

#[test]
fn burn_refuses_a_binary_the_generation_does_not_record() {
    let bin = bin();
    let id = publish(bin.path(), &[("gdaemon", b"build-one", Some("1.0.0"))]);

    assert_eq!(
        rollback(bin.path(), &["burn", &id, "--bin", "ghook"]),
        failed(
            1,
            &format!("Error: generation {id} does not record ghook\n")
        ),
    );
    assert_eq!(state(bin.path())["burned"], Value::Null);
}

#[test]
fn burn_refuses_a_generation_that_records_no_version() {
    let bin = bin();
    let id = publish(bin.path(), &[("gdaemon", b"build-one", None)]);

    assert_eq!(
        rollback(bin.path(), &["burn", &id]),
        failed(
            1,
            &format!("Error: generation {id} records no version for gdaemon\n")
        ),
    );
    assert_eq!(state(bin.path())["burned"], Value::Null);
}

#[test]
fn burn_refuses_a_binary_outside_the_managed_set() {
    let bin = bin();

    assert_eq!(
        rollback(bin.path(), &["burn", "1", "--bin", "nope"]),
        misused(
            "burn",
            " GENERATION",
            "Invalid value for '--bin': 'nope' is not one of 'gcode', 'gdaemon', 'ghook', \
             'gclient', 'gmcp', 'gterm'.",
        ),
    );
}

#[path = "restore_tests.rs"]
mod restore_tests;

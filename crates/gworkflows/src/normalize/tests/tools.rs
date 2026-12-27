//! Setup-free oracle rows of `_normalization_tools.py`, `_normalization_notifications.py`
//! and `_normalization_paths._extract_change_path`.
//! Checkout-backed rows replay through the RULE-N2 tool handlers.

use gobby_core::hook_ledger::EpochScope;
use serde_json::{Map, Value, json};

use crate::matching::navigation::metadata::sed_line_count;
use crate::normalize::notifications::normalize_notification_input;
use crate::normalize::tools::paths::extract_change_path;
use crate::normalize::tools::{
    normalize_tool_display_fields, normalize_tool_fields, provider_native_input_updates,
};
use crate::seams::memory::ScriptedCheckout;
use crate::seams::{CheckoutReads, LocalCheckout};

const ENTRIES: [&str; 4] = [
    "gobby.hooks._normalization_notifications.normalize_notification_input",
    "gobby.hooks._normalization_tools.normalize_tool_display_fields",
    "gobby.hooks._normalization_tools.provider_native_input_updates",
    "gobby.hooks._normalization_paths._extract_change_path",
];

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().expect("object argument")
}

/// Normalizes with a backend that holds no script, so any checkout request fails.
fn without_checkout(
    run: impl FnOnce(&mut CheckoutReads<'_, ScriptedCheckout>) -> Result<(), String>,
) {
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, "/", &local, &mut backend);
    run(&mut reads).expect("no checkout read");
}

#[test]
fn setup_free_tool_rows_equal() {
    let oracle: Value = serde_json::from_str(include_str!(
        "../../../../../tests/contracts/rules/normalize_vectors.json"
    ))
    .expect("Python normalization oracle");
    let rows: Vec<&Value> = oracle["vectors"]
        .as_array()
        .expect("vector array")
        .iter()
        .filter(|row| ENTRIES.iter().any(|entry| row["entry"] == *entry))
        .collect();
    assert_eq!(rows.len(), 8, "setup-free tool rows");
    for row in rows {
        let args = &row["input"]["args"];
        let expected = row["expect"].get("result").unwrap_or(&row["expect"]);
        let actual = match row["entry"].as_str().unwrap_or_default() {
            entry if entry == ENTRIES[0] => {
                let mut data = object(&args[0]);
                normalize_notification_input(&mut data);
                Value::Object(data)
            }
            entry if entry == ENTRIES[1] => {
                let mut data = object(&args[0]);
                without_checkout(|reads| {
                    normalize_tool_display_fields(reads, &mut data).map_err(|e| format!("{e:?}"))
                });
                Value::Object(data)
            }
            entry if entry == ENTRIES[3] => json!(extract_change_path(&args[0])),
            _ => Value::Object(provider_native_input_updates(
                &object(&args[0]),
                &object(&args[1]),
            )),
        };
        assert_eq!(&actual, expected, "{}", row["id"]);
    }
}

/// `test_case_arm_boundary_preserves_write_scope`: an arm command fused to its pattern,
/// even one retokenized out of a word crossing the terminator, keeps its write scope.
#[test]
fn case_arm_boundary_preserves_write_scope() {
    let root = tempfile::tempdir().expect("temporary project");
    let root_text = root.path().to_str().expect("UTF-8 temporary path");
    for (command, paths) in [
        ("case x in a)(touch a.py);; esac", json!(["a.py"])),
        ("case x in a) (touch a.py);; esac", json!(["a.py"])),
        ("case x in a)(rm -rf src);; esac", json!(["src"])),
        ("case x in a) (rm -rf src);; esac", json!(["src"])),
        ("case x in (a)(touch a.py);; esac", json!(["a.py"])),
        ("case x in (a) (touch a.py);; esac", json!(["a.py"])),
        (
            "case x in a)(touch a.py)&&(touch b.py);; esac",
            json!(["a.py", "b.py"]),
        ),
        (
            "case x in a) (touch a.py)&&(touch b.py);; esac",
            json!(["a.py", "b.py"]),
        ),
        ("case x in ${x:-(})touch a.py;; esac", json!(["a.py"])),
        ("case x in ${x:-)})touch a.py;; esac", json!(["a.py"])),
    ] {
        let mut data = object(&json!({
            "tool_name": "Bash",
            "tool_input": {"command": command, "cwd": root_text},
            "project_path": root_text,
        }));
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, root_text, &local, &mut backend);
        normalize_tool_fields(&mut reads, &mut data, false).expect("hub-local read");
        assert_eq!(data["canonical_tool_kind"], "write", "{command}");
        assert_eq!(data["canonical_repo_mutation"], true, "{command}");
        assert_eq!(data["canonical_file_paths"], paths, "{command}");
        assert!(
            data.get("canonical_repo_mutation_scope_unknown").is_none(),
            "{command}"
        );
    }
}

/// A line continuation joins two lines, so a command that bash reads across them has the facts
/// of its one-line form.
#[test]
fn a_continued_command_has_the_facts_of_its_one_line_form() {
    let root = tempfile::tempdir().expect("temporary project");
    let root_text = root.path().to_str().expect("UTF-8 temporary path");
    let facts = |command: &str| {
        let mut data = object(&json!({
            "tool_name": "Bash",
            "tool_input": {"command": command, "cwd": root_text},
            "project_path": root_text,
        }));
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, root_text, &local, &mut backend);
        normalize_tool_fields(&mut reads, &mut data, false)
            .map_err(|error| format!("{error:?}"))?;
        Ok::<_, String>([
            data.get("canonical_tool_kind").cloned(),
            data.get("canonical_repo_mutation").cloned(),
            data.get("canonical_file_paths").cloned(),
            data.get("canonical_repo_mutation_scope_unknown").cloned(),
        ])
    };
    for (continued, one_line) in [
        ("echo a \\\n b > out", "echo a  b > out"),
        (
            "f() ( echo a$$'..\\..'\\\n ); f > out",
            "f() ( echo a$$'..\\..' ); f > out",
        ),
    ] {
        let expected = facts(one_line);
        assert!(expected.is_ok(), "{one_line}: {expected:?}");
        assert_eq!(facts(continued), expected, "{continued}");
    }
    // Bash ends this quote at the first `'`, zsh at a later one, so nothing after it is certain.
    let ambiguous = "f() ( echo a$$'b\\' \\\n 'c' ); f > out";
    assert_eq!(
        facts(ambiguous),
        Err("Parse(UnclosedQuoteOrEscape)".to_owned())
    );
}

/// Bash joins no line after a comment, inside single quotes, in a here-document with a quoted
/// delimiter, or after an even number of backslashes, so the write on the next line runs.
#[test]
fn a_backslash_that_joins_no_line_hides_no_later_write() {
    let root = tempfile::tempdir().expect("temporary project");
    let root_text = root.path().to_str().expect("UTF-8 temporary path");
    for command in [
        "echo a # note \\\ntouch b.py",
        "# note \\\ntouch b.py",
        "echo 'a\\'\ntouch b.py",
        "echo 'a\\\n'\ntouch b.py",
        "cat <<'EOF'\na\\\nEOF\ntouch b.py",
        "cat <<\\EOF\na\\\nEOF\ntouch b.py",
        "echo a\\\\\ntouch b.py",
        "echo a\\\\\\\\\ntouch b.py",
    ] {
        let mut data = object(&json!({
            "tool_name": "Bash",
            "tool_input": {"command": command, "cwd": root_text},
            "project_path": root_text,
        }));
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, root_text, &local, &mut backend);
        normalize_tool_fields(&mut reads, &mut data, false).expect("hub-local read");
        assert_eq!(data["canonical_file_paths"], json!(["b.py"]), "{command}");
        assert_eq!(data["canonical_repo_mutation"], true, "{command}");
    }
}

/// A head bound times its stdin repeats past `u64` stays broad, as Python's big int does.
#[test]
fn overflowing_head_bound_stays_broad() {
    let root = tempfile::tempdir().expect("temporary project");
    let root_text = root.path().to_str().expect("UTF-8 temporary path");
    let mut data = object(&json!({
        "tool_name": "Bash",
        "tool_input": {"command": "cat big.py | head -n 9223372036854775808 - -", "cwd": root_text},
        "project_path": root_text,
    }));
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, root_text, &local, &mut backend);
    normalize_tool_fields(&mut reads, &mut data, false).expect("hub-local read");
    assert_eq!(data["canonical_code_navigation_broad"], true);
    assert!(data.get("canonical_source_line_count").is_none());
}

#[test]
fn non_tool_events_keep_their_payload() {
    let mut data = object(&json!({"type": "turn_end", "exit_code": 7}));
    without_checkout(|reads| {
        normalize_tool_fields(reads, &mut data, false).map_err(|e| format!("{e:?}"))
    });
    assert_eq!(
        Value::Object(data),
        json!({"type": "turn_end", "exit_code": 7, "canonical_code_navigation_segments": []})
    );
}

/// Normalizes one hub-local Bash command and returns its fields, or the panic it raised.
fn bash_fields(command: &str) -> std::thread::Result<Map<String, Value>> {
    let root = tempfile::tempdir().expect("temporary project");
    let root_text = root.path().to_str().expect("UTF-8 temporary path");
    let mut data = object(&json!({
        "tool_name": "Bash",
        "tool_input": {"command": command, "cwd": root_text},
        "project_path": root_text,
    }));
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, root_text, &local, &mut backend);
        normalize_tool_fields(&mut reads, &mut data, false).expect("hub-local read");
    }))
    .map(|()| data)
}

/// Python counts a sed window in unbounded integers: a window reaching past `u64::MAX`
/// stays broad, and neither bound may overflow.
#[test]
fn sed_windows_past_u64_stay_broad() {
    for command in [
        "sed -n -e 1p -e 0,18446744073709551615p src/x.py",
        "sed -e 1!d -e 0,18446744073709551615!d src/x.py",
        "sed -n -e 18446744073709551616,99999999999999999999999p src/x.py",
    ] {
        let fields = bash_fields(command);
        assert!(fields.is_ok(), "{command} panicked");
        let fields = fields.unwrap_or_default();
        assert_eq!(
            fields.get("canonical_code_navigation_broad"),
            Some(&Value::Bool(true)),
            "{command}"
        );
    }
}

/// Windows whose bounds both exceed `u64` keep Python's exact difference and its reversed
/// window, which counts no lines.
#[test]
fn sed_windows_between_large_bounds_keep_their_size() {
    let count = |window: &str| {
        let parts: Vec<String> = ["sed", "-n", window, "src/x.py"].map(str::to_owned).into();
        sed_line_count(&parts, &parts[2..])
    };
    assert_eq!(count("18446744073709551616,18446744073709551620p"), Some(5));
    assert_eq!(count("99999999999999999999999,18446744073709551616p"), None);
}

#[test]
fn sed_window_numeric_boundaries_preserve_navigation_scope() {
    let oversized_endpoint = "9".repeat(4301);
    let cases = [
        ("small", "1,5p".to_owned(), 5, false),
        ("wide", "1,18446744073709551616p".to_owned(), u64::MAX, true),
        (
            "long-equal",
            format!("{oversized_endpoint},{oversized_endpoint}p"),
            1,
            false,
        ),
    ];
    for (label, program, count, broad) in cases {
        let fields = bash_fields(&format!("sed -n '{program}' src/x.py"))
            .expect("sed should normalize without panicking");
        let segments = fields["canonical_code_navigation_segments"]
            .as_array()
            .expect("sed should publish navigation segments");
        assert_eq!(segments.len(), 1, "{label}");
        assert_eq!(
            fields["canonical_source_line_count"],
            json!(count),
            "{label}"
        );
        assert_eq!(
            fields["canonical_code_navigation_broad"],
            json!(broad),
            "{label}"
        );
        assert_eq!(
            segments[0]["canonical_source_line_count"],
            json!(count),
            "{label} segment"
        );
        assert_eq!(
            segments[0]["canonical_code_navigation_broad"],
            json!(broad),
            "{label} segment"
        );
    }
}

/// `_normalize_tool_fields` assigns in place and pops, so a repeat pass keeps the key order
/// Python's dict gives (probed on `{tool_name, tool_input, note}`).
#[test]
fn repeat_passes_keep_python_key_order() {
    let python_order = [
        "tool_name",
        "tool_input",
        "note",
        "_raw_tool_input",
        "command",
        "canonical_tool_kind",
        "canonical_tool_confidence",
        "canonical_read_only",
        "canonical_code_navigation_segments",
        "tool_outcome",
    ];
    let mut data = object(&json!({
        "tool_name": "Bash",
        "tool_input": {"command": "ls"},
        "note": "kept in place"
    }));
    for pass in ["first", "second"] {
        without_checkout(|reads| {
            normalize_tool_fields(reads, &mut data, false).map_err(|error| format!("{error:?}"))
        });
        let keys: Vec<&str> = data.keys().map(String::as_str).collect();
        assert_eq!(keys, python_order, "{pass} pass");
    }
}

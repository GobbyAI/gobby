//! The `cli` ledger key rules of the Rust loader, pinned against the Python loader
//! (`tests/contracts/test_corpus_cli.py`).
//!
//! A ledger row names a full Click command path, `CLI gobby <word> [<word> ...]`, with its words
//! separated by single spaces. A case filed under that row runs an argv whose leading items are
//! the key's words, in order.

use super::corpus::parse_case;
use serde_json::{Value, json};

/// A valid schema 3 cli case keyed `key` that runs `argv`.
fn cli_case(key: &str, argv: &[&str]) -> Value {
    json!({
        "schema_version": 3,
        "name": "cli_key_probe",
        "kind": "cli",
        "family": "health",
        "backend": "up",
        "credential": "none",
        "ledger_key": key,
        "invocation": {"argv": argv, "stdin": null},
        "response": {"exit": 0, "stdout": "", "stderr": ""},
        "mask": []
    })
}

/// The loader's refusal of `value`, or `None` when it loads.
fn refusal(value: &Value) -> Option<String> {
    parse_case(value).err().map(|error| error.to_string())
}

#[test]
fn a_multi_word_cli_key_loads_and_only_single_spaces_separate_its_words() {
    let keyed: [(&str, &[&str]); 3] = [
        ("tasks list", &["tasks", "list", "--json"]),
        (
            "rollback hold set",
            &["rollback", "hold", "set", "--hours", "1"],
        ),
        (
            "comms channels list-default",
            &["comms", "channels", "list-default"],
        ),
    ];
    for (words, argv) in keyed {
        let key = format!("CLI gobby {words}");
        assert_eq!(
            refusal(&cli_case(&key, argv)),
            None,
            "a case keyed {key:?} running {argv:?} does not load"
        );
        let malformed = [
            (
                "double-space",
                format!("CLI gobby {}", words.replacen(' ', "  ", 1)),
            ),
            ("trailing-space", format!("CLI gobby {words} ")),
            (
                "tab-separated",
                format!("CLI gobby {}", words.replacen(' ', "\t", 1)),
            ),
        ];
        for (label, key) in malformed {
            let refused = refusal(&cli_case(&key, argv)).unwrap_or_default();
            assert!(
                refused.contains("is not a cli key"),
                "the {label} key {key:?} is not refused as a cli key: {refused:?}"
            );
        }
    }
}

#[test]
fn a_cli_argv_must_start_with_every_word_of_its_ledger_key() {
    let argvs: [&[&str]; 4] = [
        &["tasks"],
        &["tasks", "show", "list"],
        &["list", "tasks"],
        &["tasks", "lists"],
    ];
    for argv in argvs {
        let refused = refusal(&cli_case("CLI gobby tasks list", argv)).unwrap_or_default();
        assert!(
            refused.contains("argv") && refused.contains("ledger_key"),
            "argv {argv:?} is not refused for its argv under \"CLI gobby tasks list\": {refused:?}"
        );
    }
}

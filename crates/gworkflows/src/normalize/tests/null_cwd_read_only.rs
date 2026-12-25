//! Read-only classification of a shell command whose working directory is unproven.
//! The Codex adapter strips `workdir` and `cwd`, sets a null `cwd`, and normalizes the
//! call as a shell call; the door then admits it only when `canonical_read_only` holds
//! (gingress adapters/codex.rs, the unproven branch). A read-only command must classify
//! as read-only here, and nothing that can write may.

use gobby_core::hook_ledger::EpochScope;
use serde_json::{Map, Value, json};

use crate::normalize::tools::normalize_tool_fields;
use crate::seams::memory::ScriptedCheckout;
use crate::seams::{CheckoutReads, LocalCheckout};

/// The unscoped map the Codex adapter normalizes, keyed the way the provider sent it.
fn unscoped(key: &str, command: &str) -> Map<String, Value> {
    Map::from_iter([
        ("tool_name".into(), json!("Bash")),
        ("tool_input".into(), json!({ key: command })),
        ("cwd".into(), Value::Null),
    ])
}

/// `canonical_read_only` after normalizing with a backend that serves no checkout read.
fn read_only(key: &str, command: &str) -> bool {
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, "/", &local, &mut backend);
    let mut data = unscoped(key, command);
    normalize_tool_fields(&mut reads, &mut data, false)
        .unwrap_or_else(|error| panic!("normalizing {command:?} under {key:?}: {error:?}"));
    data.get("canonical_read_only") == Some(&Value::Bool(true))
}

const READ_ONLY: [&str; 4] = [
    "date",
    "uptime",
    "gcode outline crates/gworkflows/src/normalize/metadata.rs",
    "gcode grep -F \"canonical_read_only\" -m 5",
];

const NOT_READ_ONLY: [&str; 11] = [
    "touch x",
    "date -s 10:00",
    "date 0101120026",
    "date; rm x",
    "date && touch x",
    "date || touch x",
    "date > f",
    "echo $(rm x)",
    "echo `rm x`",
    "date | tee f",
    "rm -rf build",
];

#[test]
fn read_only_commands_classify_read_only_with_a_null_cwd() {
    for key in ["cmd", "command"] {
        let refused: Vec<&str> = READ_ONLY
            .into_iter()
            .filter(|command| !read_only(key, command))
            .collect();
        assert!(
            refused.is_empty(),
            "not proven read-only under {key:?} with a null cwd: {refused:?}"
        );
    }
}

#[test]
fn commands_that_can_write_never_classify_read_only_with_a_null_cwd() {
    for key in ["cmd", "command"] {
        let admitted: Vec<&str> = NOT_READ_ONLY
            .into_iter()
            .filter(|command| read_only(key, command))
            .collect();
        assert!(
            admitted.is_empty(),
            "classified read-only under {key:?} with a null cwd: {admitted:?}"
        );
    }
}

use std::path::{Path, PathBuf};

use gobby_core::hook_ledger::EpochScope;
use serde_json::json;
use uuid::Uuid;

use super::{PathHost, current_tool_cwd, is_session_transcript, py_suffix, re_escape};
use crate::condition::regex_specs::{MatchMode, NativeCompiler, PatternCompiler, RegexSpec};
use crate::condition::value::Value;
use crate::seams::memory::ScriptedCheckout;
use crate::seams::{CheckoutReads, LocalCheckout};

#[test]
fn escaped_anchor_fullmatches_itself_under_the_native_matcher() {
    // `re.escape` output must compile and match literally: every escaped character appears.
    let root = "/synthetic/a b&c~d#e-f(g)[h]{i}?j*k+l|m^n$o.p\tq";
    let spec = RegexSpec {
        field: String::new(),
        pattern: format!("{}/.*[.]md", re_escape(root)),
        mode: MatchMode::FullMatch,
        ignore_case: false,
    };
    let mut compiler = NativeCompiler;
    let prepared = compiler.compile(&spec).expect("escaped anchor compiles");
    let inside = format!("{root}/note.md");
    let outside = "/synthetic/abXc/note.md";
    assert_eq!(
        compiler.group0(&prepared, &inside),
        Ok(Some(0..inside.len()))
    );
    assert_eq!(compiler.group0(&prepared, outside), Ok(None));
}

#[test]
fn node_tool_directories_stay_lexical_and_read_nothing() {
    // _path_scope.py:113-122,284-297: a node path is `Path(...)`, joined, never resolved.
    let event = Value::from_json(&json!({
        "cwd": "/node/./a//b/../c",
        "tool_input": {"workdir": "sub/./d"},
    }))
    .expect("synthetic event converts");
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(
        EpochScope::Remote(Uuid::from_u128(1)),
        "/node",
        &local,
        &mut backend,
    );
    assert_eq!(
        current_tool_cwd(&mut reads, &event),
        Ok(Some(PathBuf::from("/node/a/b/../c/sub/d")))
    );
    let blank = Value::from_json(&json!({"cwd": "  ", "tool_input": {"workdir": "x"}}))
        .expect("synthetic event converts");
    assert_eq!(current_tool_cwd(&mut reads, &blank), Ok(None));
    assert!(backend.is_complete(), "{backend:?}");
}

#[test]
fn transcript_roots_compare_casefolded_string_prefixes() {
    // condition_helpers_paths.py:343-358.
    let host = PathHost {
        transcript_roots: vec!["/Synthetic/Config/projects".into()],
        ..PathHost::default()
    };
    for (path, expected) in [
        ("/synthetic/config/projects/quartz/S.JSONL", true),
        ("/SYNTHETIC/CONFIG/PROJECTS/quartz/s.jsonl", true),
        ("/synthetic/config/projects-other/quartz/s.jsonl", false),
        ("/synthetic/config/projects/quartz/.jsonl", false),
        ("/synthetic/config/projects/quartz/s.jsonl.bak", false),
    ] {
        assert_eq!(
            is_session_transcript(&host, Path::new(path)),
            expected,
            "{path}"
        );
    }
}

#[test]
fn suffix_follows_python_3_14() {
    for (name, suffix) in [
        ("a.jsonl", ".jsonl"),
        ("a.b.md", ".md"),
        (".jsonl", ""),
        (".env", ""),
        (".", ""),
        ("..", ""),
        ("...", ""),
        ("..py", ""),
        ("..foo", ""),
        ("...py", ""),
        ("..foo.py", ".py"),
        (".hidden.md", ".md"),
        (".hidden.", "."),
        ("a.", "."),
        ("a..", "."),
        ("plain", ""),
        ("", ""),
        ("λ.", "."),
        ("..λ.π", ".π"),
    ] {
        assert_eq!(py_suffix(name), suffix, "{name}");
    }
}

//! The clean-ledger release mutator and its checkout root, against Python's
//! `release_session_dirty_files` (session_edit_ledger.py:163-221), `_session_dirty_file_checkouts`
//! (:17-26), `release_task_live_edit_starts` (task_claim_state.py:480-494) and
//! `normalize_task_checkout_root` (:148-155). Each answer is read off the Python source for the
//! same input.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::engine::observers::{
    MalformedLiveStarts, normalize_task_checkout_root, release_session_dirty_files,
};

const ROOT: &str = "/srv/main";
const OTHER: &str = "/srv/other";

struct Row {
    name: &'static str,
    stored: Value,
    requested: &'static [&'static str],
    root: Option<&'static str>,
    /// The released paths and the variables written, or `None` for no write.
    answer: Result<(Vec<&'static str>, Option<Value>), MalformedLiveStarts>,
}

fn rows() -> Vec<Row> {
    vec![
        Row {
            name: "released from the root's checkout list",
            stored: json!({
                "session_dirty_files": ["a.py", "b.py"],
                "session_dirty_file_checkouts": {ROOT: ["a.py", "b.py"]},
                "task_live_edit_starts": {},
            }),
            requested: &["a.py"],
            root: Some(ROOT),
            answer: Ok((
                vec!["a.py"],
                Some(json!({
                    "session_dirty_files": ["b.py"],
                    "session_dirty_file_checkouts": {ROOT: ["b.py"]},
                    "task_live_edit_starts": {},
                })),
            )),
        },
        // :193-198 alone changes the checkouts, so it writes with nothing released; :216-219
        // still ends the requested live starts under the root.
        Row {
            name: "kept while another checkout still records it",
            stored: json!({
                "session_dirty_files": ["a.py"],
                "session_dirty_file_checkouts": {ROOT: ["a.py"], OTHER: ["a.py"]},
                "task_live_edit_starts": {"t1": {ROOT: {"a.py": 5}, OTHER: {"a.py": 6}}},
            }),
            requested: &["a.py"],
            root: Some(ROOT),
            answer: Ok((
                vec![],
                Some(json!({
                    "session_dirty_files": ["a.py"],
                    "session_dirty_file_checkouts": {OTHER: ["a.py"]},
                    "task_live_edit_starts": {"t1": {OTHER: {"a.py": 6}}},
                })),
            )),
        },
        Row {
            name: "a path recorded only in another checkout is never released",
            stored: json!({
                "session_dirty_files": ["a.py"],
                "session_dirty_file_checkouts": {OTHER: ["a.py"]},
                "task_live_edit_starts": {"t1": {ROOT: {"a.py": 1}}},
            }),
            requested: &["a.py"],
            root: Some(ROOT),
            answer: Ok((vec![], None)),
        },
        // :216: with no root the released paths end the live starts in every checkout.
        Row {
            name: "no root releases only paths no checkout records",
            stored: json!({
                "session_dirty_files": ["a.py", "c.py"],
                "session_dirty_file_checkouts": {OTHER: ["a.py"]},
                "task_live_edit_starts": {
                    "t1": {ROOT: {"c.py": 1, "a.py": 3}, OTHER: {"c.py": 2}},
                },
            }),
            requested: &["a.py", "c.py"],
            root: None,
            answer: Ok((
                vec!["c.py"],
                Some(json!({
                    "session_dirty_files": ["a.py"],
                    "session_dirty_file_checkouts": {OTHER: ["a.py"]},
                    "task_live_edit_starts": {"t1": {ROOT: {"a.py": 3}}},
                })),
            )),
        },
        Row {
            name: "non-list stored values release nothing",
            stored: json!({
                "session_dirty_files": "a.py",
                "session_dirty_file_checkouts": {ROOT: "a.py", OTHER: ["b.py"]},
                "task_live_edit_starts": {},
            }),
            requested: &["a.py"],
            root: Some(ROOT),
            answer: Ok((vec![], None)),
        },
        Row {
            name: "a checkout map that is not an object is empty",
            stored: json!({
                "session_dirty_files": ["a.py"],
                "session_dirty_file_checkouts": ["a.py"],
                "task_live_edit_starts": {},
            }),
            requested: &["a.py"],
            root: Some(ROOT),
            answer: Ok((
                vec!["a.py"],
                Some(json!({
                    "session_dirty_files": [],
                    "session_dirty_file_checkouts": {},
                    "task_live_edit_starts": {},
                })),
            )),
        },
        // The requested and session paths are normalized; the checkout-map paths are only
        // str()'d, falsy ones dropped and deduplicated (:17-26), so `./a.py` there neither
        // matches the requested `a.py` nor holds it dirty. A write rewrites both ledgers.
        Row {
            name: "a write rewrites the ledgers in their normalized forms",
            stored: json!({
                "session_dirty_files":
                    ["./a.py", "b.py", "b.py", "/abs.py", "", 7, "../x.py", "c//d.py"],
                "session_dirty_file_checkouts": {
                    ROOT: ["a.py", "a.py", "", null, 7, "./a.py"],
                    OTHER: "not a list",
                    "/srv/third": ["e.py", false, 0],
                },
                "task_live_edit_starts": {},
            }),
            requested: &["./a.py", "/abs.py", "../x.py"],
            root: Some(ROOT),
            answer: Ok((
                vec!["a.py"],
                Some(json!({
                    "session_dirty_files": ["b.py", "c/d.py"],
                    "session_dirty_file_checkouts": {
                        ROOT: ["7", "./a.py"],
                        "/srv/third": ["e.py"],
                    },
                    "task_live_edit_starts": {},
                })),
            )),
        },
        // :216-219 with a root: every requested path ends under the root, emptied checkouts and
        // tasks are dropped, and other roots are left alone.
        Row {
            name: "live starts end for every requested path under the root",
            stored: json!({
                "session_dirty_files": ["a.py"],
                "session_dirty_file_checkouts": {ROOT: ["a.py"]},
                "task_live_edit_starts": {
                    "t1": {ROOT: {"a.py": 1}},
                    "t2": {ROOT: {"a.py": 2, "z.py": 3}, OTHER: {"a.py": 4}},
                    "t3": {OTHER: {"a.py": 5}},
                },
            }),
            requested: &["a.py", "q.py"],
            root: Some(ROOT),
            answer: Ok((
                vec!["a.py"],
                Some(json!({
                    "session_dirty_files": [],
                    "session_dirty_file_checkouts": {},
                    "task_live_edit_starts": {
                        "t2": {ROOT: {"z.py": 3}, OTHER: {"a.py": 4}},
                        "t3": {OTHER: {"a.py": 5}},
                    },
                })),
            )),
        },
        Row {
            name: "nothing requested writes nothing",
            stored: json!({
                "session_dirty_files": ["a.py"],
                "session_dirty_file_checkouts": {ROOT: ["a.py"]},
                "task_live_edit_starts": {},
            }),
            requested: &["/abs.py", "../x.py", ""],
            root: Some(ROOT),
            answer: Ok((vec![], None)),
        },
        // Python iterates `list(starts)`: an empty string has no task to release.
        Row {
            name: "an empty string of live starts is passed over",
            stored: json!({
                "session_dirty_files": ["a.py"],
                "session_dirty_file_checkouts": {},
                "task_live_edit_starts": "",
            }),
            requested: &["a.py"],
            root: Some(ROOT),
            answer: Ok((
                vec!["a.py"],
                Some(json!({
                    "session_dirty_files": [],
                    "session_dirty_file_checkouts": {},
                    "task_live_edit_starts": "",
                })),
            )),
        },
        // `checkout != root` skips another root's entry before it is read (:487-488), and a
        // non-empty list is kept (:493).
        Row {
            name: "a malformed entry outside the root is passed over",
            stored: json!({
                "session_dirty_files": ["a.py"],
                "session_dirty_file_checkouts": {},
                "task_live_edit_starts": {"t1": {OTHER: ["a.py"]}, "t2": [OTHER]},
            }),
            requested: &["a.py"],
            root: Some(ROOT),
            answer: Ok((
                vec!["a.py"],
                Some(json!({
                    "session_dirty_files": [],
                    "session_dirty_file_checkouts": {},
                    "task_live_edit_starts": {"t1": {OTHER: ["a.py"]}, "t2": [OTHER]},
                })),
            )),
        },
        // `"x".get` raises AttributeError (:484-485).
        Row {
            name: "live starts that are a string raise",
            stored: json!({
                "session_dirty_files": ["a.py"],
                "session_dirty_file_checkouts": {},
                "task_live_edit_starts": "x",
            }),
            requested: &["a.py"],
            root: Some(ROOT),
            answer: Err(MalformedLiveStarts),
        },
        // `list(None)` raises TypeError (session_edit_ledger.py:218).
        Row {
            name: "null live starts raise",
            stored: json!({
                "session_dirty_files": ["a.py"],
                "session_dirty_file_checkouts": {},
                "task_live_edit_starts": null,
            }),
            requested: &["a.py"],
            root: Some(ROOT),
            answer: Err(MalformedLiveStarts),
        },
        // `list.pop(path, None)` raises TypeError (:490).
        Row {
            name: "a list under the root raises",
            stored: json!({
                "session_dirty_files": ["a.py"],
                "session_dirty_file_checkouts": {},
                "task_live_edit_starts": {"t1": {ROOT: ["a.py"]}},
            }),
            requested: &["a.py"],
            root: Some(ROOT),
            answer: Err(MalformedLiveStarts),
        },
        // `list(5)` raises TypeError (:486).
        Row {
            name: "a number for a task raises",
            stored: json!({
                "session_dirty_files": ["a.py"],
                "session_dirty_file_checkouts": {},
                "task_live_edit_starts": {"t1": 5},
            }),
            requested: &["a.py"],
            root: Some(ROOT),
            answer: Err(MalformedLiveStarts),
        },
        // `starts.get("t1", {})` answers the stored None, and `list(None)` raises TypeError
        // (:485-486).
        Row {
            name: "null for a task raises",
            stored: json!({
                "session_dirty_files": ["a.py"],
                "session_dirty_file_checkouts": {},
                "task_live_edit_starts": {"t1": null},
            }),
            requested: &["a.py"],
            root: Some(ROOT),
            answer: Err(MalformedLiveStarts),
        },
        // `"s".pop` raises AttributeError (:490).
        Row {
            name: "a string under the root raises",
            stored: json!({
                "session_dirty_files": ["a.py"],
                "session_dirty_file_checkouts": {},
                "task_live_edit_starts": {"t1": {ROOT: "s"}},
            }),
            requested: &["a.py"],
            root: Some(ROOT),
            answer: Err(MalformedLiveStarts),
        },
        // `list("x")` is `["x"]`, another root, and a non-empty string is kept (:486-494).
        Row {
            name: "a string for a task is passed over under a root",
            stored: json!({
                "session_dirty_files": ["a.py"],
                "session_dirty_file_checkouts": {},
                "task_live_edit_starts": {"t1": "x"},
            }),
            requested: &["a.py"],
            root: Some(ROOT),
            answer: Ok((
                vec!["a.py"],
                Some(json!({
                    "session_dirty_files": [],
                    "session_dirty_file_checkouts": {},
                    "task_live_edit_starts": {"t1": "x"},
                })),
            )),
        },
        // With no root nothing is skipped, and `"x"["x"]` raises TypeError (:490).
        Row {
            name: "a string for a task raises with no root",
            stored: json!({
                "session_dirty_files": ["a.py"],
                "session_dirty_file_checkouts": {},
                "task_live_edit_starts": {"t1": "x"},
            }),
            requested: &["a.py"],
            root: None,
            answer: Err(MalformedLiveStarts),
        },
        // Python reaches the live starts only on a write (:209-219).
        Row {
            name: "malformed live starts without a write are never read",
            stored: json!({
                "session_dirty_files": [],
                "session_dirty_file_checkouts": {},
                "task_live_edit_starts": "x",
            }),
            requested: &["a.py"],
            root: Some(ROOT),
            answer: Ok((vec![], None)),
        },
    ]
}

#[test]
fn clean_ledger_release_matches_python() {
    let rows = rows();
    for row in &rows {
        let Value::Object(stored) = row.stored.clone() else {
            panic!("{}: stored variables are an object", row.name);
        };
        let mut variables: Map<String, Value> = stored.clone();
        let requested: BTreeSet<String> = row.requested.iter().map(|p| (*p).to_owned()).collect();
        let answer = release_session_dirty_files(&mut variables, &requested, row.root);
        match &row.answer {
            Err(malformed) => assert_eq!(answer, Err(*malformed), "{}", row.name),
            Ok((released, written)) => {
                let released: Vec<String> = released.iter().map(|p| (*p).to_owned()).collect();
                assert_eq!(answer, Ok((released, written.is_some())), "{}", row.name);
                match written {
                    Some(written) => {
                        assert_eq!(&Value::Object(variables), written, "{}", row.name);
                    }
                    None => assert_eq!(variables, stored, "{}", row.name),
                }
            }
        }
    }
    assert_eq!(rows.len(), 20);
}

#[test]
fn clean_ledger_root_matches_python() {
    for (raw, answer) in [
        ("", None),
        ("   ", None),
        ("relative/main", None),
        // Another user's home is refused, as the landed ports refuse it.
        ("~fixture-other-user/main", None),
        ("/", Some("/")),
        (
            "/p4b-fixture-missing/main/",
            Some("/p4b-fixture-missing/main"),
        ),
        // A missing component is no link, so its `..` folds it away.
        (
            "/p4b-fixture-missing/x/../main",
            Some("/p4b-fixture-missing/main"),
        ),
    ] {
        assert_eq!(
            normalize_task_checkout_root(raw).as_deref(),
            answer,
            "{raw:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn clean_ledger_root_resolves_links_before_parents() {
    let scratch = tempfile::tempdir().expect("scratch directory");
    let base = std::fs::canonicalize(scratch.path()).expect("canonical scratch");
    let nested = base.join("real").join("nested");
    std::fs::create_dir_all(&nested).expect("nested directory");
    let alias = base.join("alias");
    std::os::unix::fs::symlink(&nested, &alias).expect("alias link");
    let text = |path: &Path| path.to_str().expect("utf-8 scratch path").to_owned();

    // `resolve` reads `alias` as `real/nested` first, so `..` leaves `real`; a lexical fold
    // would answer the scratch directory itself.
    assert_eq!(
        normalize_task_checkout_root(&format!("{}/..", text(&alias))),
        Some(text(&base.join("real")))
    );
    assert_eq!(
        normalize_task_checkout_root(&format!("{}/missing", text(&alias))),
        Some(text(&nested.join("missing")))
    );
}

#[test]
fn clean_ledger_root_expands_the_callers_home() {
    // The expectation reads the same home the root does; the test sets no environment.
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let Ok(home) = std::fs::canonicalize(home) else {
        return;
    };
    let text = |path: &Path| path.to_str().map(str::to_owned);
    assert_eq!(normalize_task_checkout_root("~"), text(&home));
    assert_eq!(
        normalize_task_checkout_root("~/p4b-fixture-missing"),
        text(&home.join("p4b-fixture-missing"))
    );
}

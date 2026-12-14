use std::path::Path;

use gobby_core::hook_ledger::EpochScope;
use uuid::Uuid;

use super::{FileIdentities, Judge, grandparent, placeholder_folder};
use crate::condition::HelperError;
use crate::condition::helpers::read_path_patterns::{py_join_parts, py_parts};
use crate::seams::memory::ScriptedCheckout;
use crate::seams::{CheckoutReads, LocalCheckout};

struct NoIdentities;

impl FileIdentities for NoIdentities {
    fn identity(&mut self, _path: &Path) -> Option<(u64, u64)> {
        None
    }
}

#[test]
fn boundary_matches_the_python_oracle() {
    // workspace_read_targets.py:686-722 over a node delivery, where a case-only alias is
    // unverifiable; values from the Python oracle under a synthetic environment.
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(
        EpochScope::Remote(Uuid::from_u128(1)),
        "/synthetic",
        &local,
        &mut backend,
    );
    let mut judge = Judge {
        reads: &mut reads,
        identities: &mut NoIdentities,
    };
    let root = py_parts("/synthetic/workspaces");
    for (raw, start, expected) in [
        (
            "/synthetic/workspaces/proj/*/note.md",
            4,
            Some("/synthetic/workspaces/proj"),
        ),
        ("/synthetic/*/x", 2, Some("/synthetic/workspaces")),
        ("/other/*/x", 2, None),
        (
            "/synthetic/workspaces/proj/../../*",
            6,
            Some("/synthetic/workspaces"),
        ),
        ("/synthetic/Workspaces/*", 3, Some("/synthetic/workspaces")),
        ("/tmp/x", 1, None),
        (
            "/synthetic/workspaces/a/b",
            0,
            Some("/synthetic/workspaces/a/b"),
        ),
        (
            "/synthetic/workspaces/a*/b",
            4,
            Some("/synthetic/workspaces/a*/b"),
        ),
        (
            "/synthetic/workspaces/../workspaces/q/*",
            5,
            Some("/synthetic/workspaces/q"),
        ),
        ("/synthetic/**/note.md", 2, Some("/synthetic/workspaces")),
        ("/synthetic/w*/x", 2, Some("/synthetic/workspaces")),
    ] {
        let actual = judge.boundary(&py_parts(raw), &root, start);
        assert_eq!(
            actual.as_deref().map(py_join_parts).as_deref(),
            expected,
            "{raw} from {start}"
        );
    }
}

#[test]
fn placeholder_names_follow_the_python_pattern() {
    // `<[A-Za-z_][\w-]*>` with Python's Unicode `\w` after an ASCII first character.
    let root = py_parts("/synthetic/workspaces");
    for (name, expected) in [
        ("<session>", true),
        ("<1abc>", false),
        ("<a b>", false),
        ("<a-b_c>", true),
        ("<\u{e9}>", false),
        ("<a\u{e9}>", true),
        ("<>", false),
        ("session", false),
    ] {
        let path = py_parts(&format!("/synthetic/workspaces/{name}/x"));
        assert_eq!(placeholder_folder(&path, &root), expected, "{name}");
    }
    assert!(!placeholder_folder(&root, &root));
}

#[test]
fn the_anchor_is_the_grandparent_and_a_shallow_folder_raises() {
    // `Path.parents[1]`: absolute folders count the root, relative ones end at `.`.
    let anchor = |folder: &str| grandparent(&py_parts(folder)).map(|parts| py_join_parts(&parts));
    assert_eq!(
        anchor("/synthetic/p/q/session-1").as_deref(),
        Ok("/synthetic/p")
    );
    assert_eq!(anchor("/a/b").as_deref(), Ok("/"));
    assert_eq!(anchor("a/b").as_deref(), Ok("."));
    assert_eq!(anchor("/a"), Err(HelperError::Exception));
    assert_eq!(anchor("a"), Err(HelperError::Exception));
}

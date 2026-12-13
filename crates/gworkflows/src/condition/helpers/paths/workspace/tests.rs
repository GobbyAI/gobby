use std::collections::HashMap;
use std::path::{Path, PathBuf};

use gobby_core::hook_ledger::EpochScope;
use uuid::Uuid;

use super::{FileIdentities, Scope, may_commit};
use crate::seams::memory::ScriptedCheckout;
use crate::seams::{CheckoutReads, LocalCheckout};

#[test]
fn commit_trigger_covers_every_form_the_parser_reads() {
    // git_commit_parsing.py:57-188: lex-failure fallback, substitutions, nested shells,
    // path-qualified and wrapped Git, and quoting or escapes that still spell Git.
    for command in [
        "git commit -m synthetic -- note.md",
        "\"git\" commit -m synthetic",
        "/usr/bin/git commit",
        "env GIT_DIR=x git -C sub commit",
        "(git commit)",
        "{ git commit; }",
        "g\\it commit",
        "'g'it commit",
        "gi\\\nt commit",
        "sh -c 'ls'",
        "/bin/bash -lc 'ls'",
        "eval ls",
        "echo $(ls)",
        "echo `ls`",
        "echo $'\\x67it'",
        "git commit -m 'unterminated",
    ] {
        assert!(may_commit(command), "{command:?}");
    }
}

#[test]
fn commands_without_git_or_nested_parses_do_not_trigger() {
    for command in [
        "ls synthetic",
        "cat digit.txt",
        "ls sh-tools",
        "ls legit",
        "make git.o",
    ] {
        assert!(!may_commit(command), "{command:?}");
    }
}

#[derive(Default)]
struct Identities(HashMap<PathBuf, (u64, u64)>);

impl FileIdentities for Identities {
    fn identity(&mut self, path: &Path) -> Option<(u64, u64)> {
        self.0.get(path).copied()
    }
}

const OWN: &str = "/synthetic/workspaces/q/session-one";
const ALIAS: &str = "/synthetic/workspaces/q/Session-one/note.md";

#[test]
fn case_alias_is_unverifiable_on_a_node_and_compared_by_identity_on_the_hub() {
    // condition_helpers_paths.py:117-129; coordinator 3c76c247.
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut identities = Identities::default();
    let mut reads = CheckoutReads::new(
        EpochScope::Remote(Uuid::from_u128(1)),
        "/synthetic",
        &local,
        &mut backend,
    );
    let mut scope = Scope {
        reads: &mut reads,
        identities: &mut identities,
        root: PathBuf::from("/synthetic/workspaces"),
        allowed: Vec::new(),
        task_worktree: None,
    };
    assert_eq!(scope.contains(Path::new(ALIAS), Path::new(OWN)), None);
    assert_eq!(
        scope.contains(
            Path::new("/synthetic/workspaces/q/session-two/a"),
            Path::new(OWN)
        ),
        Some(false)
    );
    assert_eq!(
        scope.contains(Path::new(&format!("{OWN}/a")), Path::new(OWN)),
        Some(true)
    );
    assert!(backend.is_complete(), "{backend:?}");

    let alias = PathBuf::from("/synthetic/workspaces/q/Session-one");
    for (identity, expected) in [
        ((7, 19), Some(true)),
        ((8, 19), Some(false)),
        ((7, 20), Some(false)),
    ] {
        let mut identities = Identities(HashMap::from([
            (PathBuf::from(OWN), (7, 19)),
            (alias.clone(), identity),
        ]));
        let mut backend = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, "/synthetic", &local, &mut backend);
        let mut scope = Scope {
            reads: &mut reads,
            identities: &mut identities,
            root: PathBuf::from("/synthetic/workspaces"),
            allowed: Vec::new(),
            task_worktree: None,
        };
        assert_eq!(
            scope.contains(Path::new(ALIAS), Path::new(OWN)),
            expected,
            "{identity:?}"
        );
    }
    // A failed stat is unverifiable, as Python's OSError.
    let mut identities = Identities::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, "/synthetic", &local, &mut backend);
    let mut scope = Scope {
        reads: &mut reads,
        identities: &mut identities,
        root: PathBuf::from("/synthetic/workspaces"),
        allowed: Vec::new(),
        task_worktree: None,
    };
    assert_eq!(scope.contains(Path::new(ALIAS), Path::new(OWN)), None);
}

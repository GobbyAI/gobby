//! `CheckoutReads::resolve_tool_path` and `CheckoutReads::is_dir` by delivery origin.

use super::memory::{ScriptedCheckout, ScriptedRead};
use super::{
    CheckoutFacts, CheckoutReads, LocalCheckout, NodeReply, NodeRequest, PathFact, PathKind,
};
use gobby_core::hook_ledger::EpochScope;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const MACHINE: Uuid = Uuid::from_u128(0x5678);
const CWD: &str = "/node/project";

fn remote<'a>(
    local: &'a LocalCheckout,
    backend: &'a mut ScriptedCheckout,
) -> CheckoutReads<'a, ScriptedCheckout> {
    CheckoutReads::new(EpochScope::Remote(MACHINE), CWD, local, backend)
}

fn fact(path: &str, resolved: &str, kind: PathKind) -> PathFact {
    PathFact {
        path: path.into(),
        resolved: resolved.into(),
        kind,
        checkout_root: Some(CWD.into()),
        git_common_dir: Some(format!("{CWD}/.git")),
        project_root: Some(CWD.into()),
        project_id: Some("project-1".into()),
        data: None,
        truncated: false,
    }
}

fn files(cwd: &str, path: &str, reply: PathFact) -> ScriptedRead {
    ScriptedRead {
        machine_id: MACHINE,
        request: NodeRequest::Files {
            cwd: cwd.into(),
            paths: vec![path.into()],
            read_limit: None,
        },
        reply: Ok(NodeReply::Files(CheckoutFacts {
            root: cwd.into(),
            project_id: "project-1".into(),
            home: "/node".into(),
            temp_dir: "/tmp".into(),
            files: vec![reply],
        })),
    }
}

#[test]
fn node_tool_path_refuses_relative_without_cwd_and_sends_words_unchanged() {
    let local = LocalCheckout::default();

    // Refusal: a relative word with no cwd, or a blank word, resolves to nothing unasked.
    let mut silent = ScriptedCheckout::new([]);
    let mut reads = remote(&local, &mut silent);
    assert_eq!(reads.resolve_tool_path("notes/a.txt", None), Ok(None));
    assert_eq!(
        reads.resolve_tool_path("  ", Some(Path::new(CWD))),
        Ok(None)
    );
    assert!(silent.is_complete(), "no backend request: {silent:?}");

    // Positive control: the same relative word under a cwd is resolved by the node.
    let base = "/node/project/sub";
    let resolved = "/node/project/sub/notes/a.txt";
    let mut backend = ScriptedCheckout::new([files(
        base,
        "notes/a.txt",
        fact("notes/a.txt", resolved, PathKind::File),
    )]);
    let mut reads = remote(&local, &mut backend);
    assert_eq!(
        reads.resolve_tool_path("notes/a.txt", Some(Path::new(base))),
        Ok(Some(PathBuf::from(resolved)))
    );
    assert!(backend.is_complete(), "{backend:?}");

    // `~` is the node's to expand: the word travels unexpanded on the delivery cwd.
    let mut backend = ScriptedCheckout::new([files(
        CWD,
        "~/notes",
        fact("~/notes", "/node/notes", PathKind::Dir),
    )]);
    let mut reads = remote(&local, &mut backend);
    assert_eq!(
        reads.resolve_tool_path("~/notes", None),
        Ok(Some(PathBuf::from("/node/notes")))
    );
    assert!(backend.is_complete(), "{backend:?}");
}

#[test]
fn node_is_dir_requires_a_directory_fact() {
    let local = LocalCheckout::default();
    let path = "/node/project/out";
    for (kind, expected) in [
        (PathKind::Outside, false),
        (PathKind::Missing, false),
        (PathKind::File, false),
        (PathKind::Other, false),
        (PathKind::Dir, true),
    ] {
        let mut backend = ScriptedCheckout::new([files(CWD, path, fact(path, path, kind))]);
        let mut reads = remote(&local, &mut backend);
        assert_eq!(reads.is_dir(Path::new(path)), Ok(expected), "{kind:?}");
        assert!(backend.is_complete(), "{kind:?}: {backend:?}");
    }
}

#[cfg(unix)]
#[test]
fn local_tool_path_and_is_dir_read_the_hub_disk() -> std::io::Result<()> {
    use std::fs;

    let temp = tempfile::tempdir()?;
    let root = fs::canonicalize(temp.path())?;
    let directory = root.join("dir");
    let file = root.join("file.txt");
    let link = root.join("link");
    fs::create_dir(&directory)?;
    fs::write(&file, b"x")?;
    std::os::unix::fs::symlink(&directory, &link)?;
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::new([]);
    let mut reads = CheckoutReads::new(EpochScope::Local, CWD, &local, &mut backend);

    // Refusal beside its control: a file or a missing path is no directory.
    assert_eq!(reads.is_dir(&file), Ok(false));
    assert_eq!(reads.is_dir(&root.join("missing")), Ok(false));
    assert_eq!(reads.is_dir(&directory), Ok(true));
    assert_eq!(
        reads.is_dir(&link),
        Ok(true),
        "a link to a directory follows"
    );

    // Refusal beside its control: relative with no cwd stays unresolved.
    assert_eq!(reads.resolve_tool_path("file.txt", None), Ok(None));
    assert_eq!(
        reads.resolve_tool_path("file.txt", Some(&root)),
        Ok(Some(file))
    );
    assert_eq!(
        reads.resolve_tool_path("link", Some(&root)),
        Ok(Some(directory)),
        "links resolve"
    );
    assert!(
        backend.is_complete(),
        "a hub-local delivery asks no node: {backend:?}"
    );
    Ok(())
}

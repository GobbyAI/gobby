use super::checkout::TestProofs;
use super::memory::{ScriptedCheckout, ScriptedRead};
use super::{
    CheckoutFacts, CheckoutReadCode as Code, CheckoutReadError, CheckoutReadUnavailable,
    CheckoutReads, LocalCheckout, LocalProof, NodeGitResult, NodeReadError, NodeReply, NodeRequest,
    PathFact, PathKind,
};
use gobby_core::git_child::{GitChildError, GitExit, GitOutput};
use gobby_core::hook_ledger::EpochScope;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;
use uuid::Uuid;

const MACHINE: Uuid = Uuid::from_u128(0x1234);
const CWD: &str = "/node/project";
const PROJECT: &str = "project-1";
const GIT_TIMEOUT: Duration = Duration::from_secs(1);
const READ_BUDGET: usize = 8 * 1024 * 1024;

#[test]
fn node_facts_match_python_budget_and_order() {
    let local = LocalCheckout::default();
    let mut first = fact("first", PathKind::File);
    first.data = Some(vec![b'a'; READ_BUDGET]);
    first.truncated = true;
    let mut cut = fact("second", PathKind::File);
    cut.truncated = true;
    let mut second = cut.clone();
    second.truncated = false;
    second.data = Some(vec![b'b', 0, b'c']);
    let dir = fact("dir", PathKind::Dir);
    let other = fact("pipe", PathKind::Other);
    let missing = fact("gone", PathKind::Missing);
    let mut outside = fact("/outside", PathKind::Outside);
    outside.project_root = None;
    outside.project_id = None;
    let limit = Some(READ_BUDGET);
    let mut backend = ScriptedCheckout::new([
        files(
            &["first", "second", "dir", "pipe", "gone", "/outside"],
            limit,
            vec![
                first.clone(),
                cut,
                dir.clone(),
                other.clone(),
                missing.clone(),
                outside.clone(),
            ],
        ),
        files(&["second"], limit, vec![second.clone()]),
    ]);
    let mut reads = remote(&local, &mut backend);
    let requested = paths(&[
        "first", "second", "first", "dir", "pipe", "gone", "/outside",
    ]);
    let expected = facts(vec![
        first.clone(),
        second.clone(),
        first,
        dir,
        other,
        missing,
        outside,
    ]);
    assert_eq!(
        reads
            .path_facts(None, &requested, limit)
            .map(|actual| actual == expected),
        Ok(true),
        "re-query the budget cut, preserve request order and retain duplicate positions",
    );
    assert_eq!(
        reads.path_facts(Some(CWD), &paths(&["second", "second"]), limit),
        Ok(facts(vec![second.clone(), second])),
        "the same cwd and limit replay the memo without another read",
    );
    assert!(backend.is_complete(), "{backend:?}");
}

#[test]
fn node_header_only_and_malformed_replies() {
    let local = LocalCheckout::default();
    let a = fact("a", PathKind::File);
    let b = fact("b", PathKind::Dir);
    let mut backend = ScriptedCheckout::new([
        files(&[], None, vec![]),
        files(&["a", "b"], None, vec![a.clone(), b.clone(), b.clone()]),
        files(&["a", "b"], None, vec![b.clone(), a.clone()]),
        files(&["a", "b"], None, vec![]),
        files(&["a", "b"], None, vec![a.clone(), b.clone()]),
    ]);
    let mut reads = remote(&local, &mut backend);
    assert_eq!(reads.path_facts(None, &[], None), Ok(facts(vec![])));
    assert_eq!(reads.path_facts(Some(CWD), &[], None), Ok(facts(vec![])));
    let both = paths(&["a", "b"]);
    for malformed in ["wrong count", "reordered paths", "missing first entry"] {
        assert_eq!(
            reads.path_facts(None, &both, None),
            Err(unavailable(Code::InvalidPayload)),
            "{malformed} must be rejected before inserting anything into the memo",
        );
    }
    assert_eq!(reads.path_facts(None, &both, None), Ok(facts(vec![a, b])));
    assert!(backend.is_complete(), "{backend:?}");
}

#[test]
fn node_facts_retry_missing_and_budget_cut_suffix_until_answered() {
    let local = LocalCheckout::default();
    let limit = Some(4);
    let a = fact("a", PathKind::Dir);
    let b = fact("b", PathKind::File);
    let c = fact("c", PathKind::Missing);
    let mut cut = b.clone();
    cut.truncated = true;
    let mut backend = ScriptedCheckout::new([
        files(&["a", "b", "c"], limit, vec![a.clone(), cut]),
        files(&["b", "c"], limit, vec![b.clone()]),
        files(&["c"], limit, vec![c.clone()]),
        files(&["empty"], limit, vec![]),
    ]);
    let mut reads = remote(&local, &mut backend);
    assert_eq!(
        reads.path_facts(None, &paths(&["a", "b", "c"]), limit),
        Ok(facts(vec![a, b, c])),
    );
    assert_eq!(
        reads.path_facts(None, &paths(&["empty"]), limit),
        Err(unavailable(Code::InvalidPayload)),
    );
    assert!(backend.is_complete(), "{backend:?}");
}

#[test]
fn latch_follows_python_codes() {
    let local = LocalCheckout::default();
    let present = fact("a", PathKind::File);
    let path = paths(&["a"]);
    for code in [Code::InvalidPayload, Code::NoProjectRoot, Code::Outside] {
        let mut backend = ScriptedCheckout::new([
            step(
                file_request(&["a"], None),
                Err(NodeReadError::Command(code.clone())),
            ),
            files(&["a"], None, vec![present.clone()]),
        ]);
        let mut reads = remote(&local, &mut backend);
        assert_eq!(reads.path_facts(None, &path, None), Err(unavailable(code)));
        assert_eq!(
            reads.path_facts(None, &path, None),
            Ok(facts(vec![present.clone()]))
        );
        assert!(backend.is_complete(), "{backend:?}");
    }

    let mut backend = ScriptedCheckout::new([
        git_reply(None, true, true),
        git_reply(None, false, true),
        git_reply(Some(1), false, false),
    ]);
    let mut reads = remote(&local, &mut backend);
    assert_eq!(run_git(&mut reads), Ok(Err(GitChildError::TimedOut)));
    assert_eq!(run_git(&mut reads), Err(unavailable(Code::Truncated)));
    assert_eq!(
        run_git(&mut reads),
        Ok(Ok(GitOutput {
            status: GitExit::Code(1),
            stdout: vec![0, 255],
            stderr: "café".as_bytes().to_vec(),
        })),
    );
    assert!(backend.is_complete(), "{backend:?}");

    for (failure, expected) in [
        (NodeReadError::TimedOut, Code::NodeTimeout),
        (NodeReadError::ReplyLost, Code::NodeReplyLost),
        (NodeReadError::TransportClosed, Code::ChannelClosed),
        (
            NodeReadError::Command(Code::Other("node_failed".into())),
            Code::Other("node_failed".into()),
        ),
    ] {
        let mut backend = ScriptedCheckout::new([
            step(file_request(&["a"], None), Err(failure)),
            files(&["a"], None, vec![present.clone()]),
        ]);
        let mut reads = remote(&local, &mut backend);
        let error = unavailable(expected);
        assert_eq!(reads.path_facts(None, &path, None), Err(error.clone()));
        assert_eq!(run_git(&mut reads), Err(error.clone()));
        assert_eq!(reads.read_prefix("a", Some(Path::new(CWD)), 5), Err(error));
        let mut next = remote(&local, &mut backend);
        assert_eq!(
            next.path_facts(None, &path, None),
            Ok(facts(vec![present.clone()]))
        );
        assert!(backend.is_complete(), "{backend:?}");
    }

    let mut backend = ScriptedCheckout::new([git_reply(None, false, false)]);
    let mut reads = remote(&local, &mut backend);
    assert_eq!(run_git(&mut reads), Err(unavailable(Code::NodeReplyLost)));
    assert_eq!(
        reads.path_facts(None, &path, None),
        Err(unavailable(Code::NodeReplyLost))
    );
    assert!(backend.is_complete(), "{backend:?}");
}

#[test]
fn delivery_origin_and_scripted_reads() {
    let local = LocalCheckout::default();
    let path = "/node/project/sibling/entry";
    let mut entry = fact(path, PathKind::File);
    entry.data = Some(vec![0, 255]);
    let entry_root = PathBuf::from(CWD);
    let common_dir = entry_root.join(".git");
    // `_bounded_read` resolves the word on the node under the caller's base, then reads
    // the resolved path under the delivery cwd (`shell_execution.py:228-235`).
    let mut resolve = facts(vec![fact(path, PathKind::File)]);
    resolve.root = "/different-base".into();
    let mut backend = ScriptedCheckout::new([
        step(
            NodeRequest::Files {
                cwd: "/different-base".into(),
                paths: paths(&[path]),
                read_limit: None,
            },
            Ok(NodeReply::Files(resolve)),
        ),
        files(&[path], Some(3), vec![entry.clone()]),
        files(&[path], None, vec![entry]),
        git_reply(Some(1), false, false),
    ]);
    let mut reads = remote(&local, &mut backend);
    assert_eq!(
        reads.read_prefix(path, Some(Path::new("/different-base")), 3),
        Ok(Some((PathBuf::from(path), vec![0, 255]))),
        "remote lookup uses the admitted machine and the delivery cwd",
    );
    assert_eq!(reads.checkout_root(Path::new(path)), Ok(Some(entry_root)));
    assert_eq!(reads.git_common_dir(Path::new(path)), Ok(Some(common_dir)));
    assert_eq!(
        run_git(&mut reads).map(|result| result.map(|git| git.status)),
        Ok(Ok(GitExit::Code(1)))
    );
    assert!(backend.is_complete(), "{backend:?}");
}

#[test]
fn local_checkout_has_no_path_facts() {
    let local = LocalCheckout::default();
    let mut local_backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, CWD, &local, &mut local_backend);
    assert_eq!(
        reads.path_facts(None, &[], None),
        Err(CheckoutReadError::NotNodeDelivery)
    );
    assert!(local_backend.is_complete(), "{local_backend:?}");

    let mut remote_backend = ScriptedCheckout::new([files(&[], None, vec![])]);
    let mut reads = remote(&local, &mut remote_backend);
    assert_eq!(
        reads.path_facts(None, &[], None),
        Ok(facts(vec![])),
        "remote positive control"
    );
    assert!(remote_backend.is_complete(), "{remote_backend:?}");
}

#[test]
fn local_only_operations_refuse_node_without_io() -> std::io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let patch = root.join("patch");
    fs::write(&patch, b"checked patch\n")?;
    let local = LocalCheckout::with_test_proofs(TestProofs {
        _patch: |_, operand| fs::read(operand).map_or(LocalProof::Unproven, LocalProof::Proven),
        _uv: |_| LocalProof::Proven(()),
    });
    let mut remote_backend = ScriptedCheckout::default();
    let reads = remote(&local, &mut remote_backend);
    assert_eq!(
        reads.local_path_exists(root, &[PathBuf::from("patch")]),
        LocalProof::Unproven
    );
    assert_eq!(
        reads.validated_patch_bytes(root, &patch),
        LocalProof::Unproven
    );
    assert_eq!(reads.uv_standalone_proof(root), LocalProof::Unproven);
    assert!(remote_backend.is_complete(), "{remote_backend:?}");

    let mut local_backend = ScriptedCheckout::default();
    let reads = CheckoutReads::new(EpochScope::Local, CWD, &local, &mut local_backend);
    assert_eq!(
        reads.local_path_exists(root, &[PathBuf::from("patch")]),
        LocalProof::Proven(true)
    );
    assert_eq!(
        reads.validated_patch_bytes(root, &patch),
        LocalProof::Proven(b"checked patch\n".to_vec())
    );
    assert_eq!(reads.uv_standalone_proof(root), LocalProof::Proven(()));
    assert!(local_backend.is_complete(), "{local_backend:?}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn validated_patch_bytes_confined_fixture_contract() -> std::io::Result<()> {
    const MAX: usize = 1024 * 1024;
    let temp = tempfile::tempdir()?;
    let root = fs::canonicalize(temp.path())?;
    let regular = root.join("sample.patch");
    let bounded = root.join("bounded.patch");
    let oversized = root.join("oversized.patch");
    let invalid = root.join("invalid.patch");
    let nul = root.join("nul.patch");
    let truncated = root.join("truncated.patch");
    let symlink = root.join("symlink.patch");
    let linked = root.join("linked.patch");
    let linked_peer = root.join("linked-peer.patch");
    let directory = root.join("directory.patch");
    let unreadable = root.join("unreadable.patch");
    fs::write(&regular, b"ordinary patch\n")?;
    fs::write(&unreadable, b"ordinary patch\n")?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000))?;
    let mut maximum = vec![b'x'; MAX];
    maximum[MAX - 1] = b'\n';
    fs::write(&bounded, &maximum)?;
    let mut too_large = maximum.clone();
    too_large.push(b'\n');
    fs::write(&oversized, too_large)?;
    fs::write(&invalid, b"\xff\n")?;
    fs::write(&nul, b"x\0\n")?;
    fs::write(&truncated, b"no final newline")?;
    std::os::unix::fs::symlink(&regular, &symlink)?;
    fs::write(&linked, b"linked patch\n")?;
    fs::hard_link(&linked, &linked_peer)?;
    fs::create_dir(&directory)?;
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let cwd = root.to_string_lossy();
    let reads = CheckoutReads::new(EpochScope::Local, &cwd, &local, &mut backend);
    for path in [
        &oversized,
        &invalid,
        &nul,
        &truncated,
        &symlink,
        &linked,
        &directory,
        &root.join("missing.patch"),
    ] {
        assert_eq!(
            reads.validated_patch_bytes(&root, path),
            LocalProof::Unproven,
            "{}",
            path.display()
        );
    }
    // The OS decides readability. A privileged test process may still read mode 000.
    let unreadable_expected = if fs::File::open(&unreadable).is_err() {
        LocalProof::Unproven
    } else {
        LocalProof::Proven(b"ordinary patch\n".to_vec())
    };
    assert_eq!(
        reads.validated_patch_bytes(&root, &unreadable),
        unreadable_expected
    );
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600))?;
    let positive = reads.validated_patch_bytes(&root, &regular);
    let at_limit = reads.validated_patch_bytes(&root, &bounded);
    let mut remote_backend = ScriptedCheckout::default();
    let remote = remote(&local, &mut remote_backend);
    assert_eq!(
        remote.validated_patch_bytes(&root, &regular),
        LocalProof::Unproven
    );
    assert!(remote_backend.is_complete());
    assert_eq!(positive, LocalProof::Proven(b"ordinary patch\n".to_vec()));
    assert_eq!(at_limit, LocalProof::Proven(maximum));
    Ok(())
}

#[cfg(windows)]
#[test]
fn validated_patch_bytes_refuses_windows_without_required_proof() -> std::io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = fs::canonicalize(temp.path())?;
    let patch = root.join("sample.patch");
    fs::write(&patch, b"ordinary patch\n")?;
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let cwd = root.to_string_lossy();
    let reads = CheckoutReads::new(EpochScope::Local, &cwd, &local, &mut backend);
    assert_eq!(
        reads.validated_patch_bytes(&root, &patch),
        LocalProof::Unproven
    );
    Ok(())
}

#[test]
fn bounded_prefix_timeout_does_not_hide_later_reads() -> std::io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::write(root.join("script"), b"first\nsecond\n")?;
    let local = LocalCheckout::default();
    let timeout = Duration::from_secs(1);
    let (release_first, park_first) = mpsc::channel::<()>();
    let (started, observed_start) = mpsc::channel();
    let first_started = started.clone();
    assert_eq!(
        local.read_prefix_with(timeout, move || {
            let _ = first_started.send(1);
            let _ = park_first.recv();
            None
        }),
        None,
    );

    let mut backend = ScriptedCheckout::default();
    let mut later = CheckoutReads::new(EpochScope::Local, CWD, &local, &mut backend);
    let expected = (root.join("script").canonicalize()?, b"first".to_vec());
    assert_eq!(
        later.read_prefix("script", Some(root), 5),
        Ok(Some(expected))
    );
    assert!(backend.is_complete(), "{backend:?}");

    let (release_second, park_second) = mpsc::channel::<()>();
    let second_started = started.clone();
    assert_eq!(
        local.read_prefix_with(timeout, move || {
            let _ = second_started.send(2);
            let _ = park_second.recv();
            None
        }),
        None,
    );
    assert_eq!(
        local.read_prefix_with(timeout, move || {
            let _ = started.send(3);
            Some((PathBuf::from("third"), vec![3]))
        }),
        None,
        "two parked reads exhaust admission for this prefix reader",
    );
    assert_eq!(observed_start.try_iter().collect::<Vec<_>>(), [1, 2]);
    drop((release_first, release_second));
    Ok(())
}

#[test]
fn admitted_local_project_root_rejects_oversized_marker() -> std::io::Result<()> {
    use crate::seams::MAX_SOURCE_BYTES;

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join(".gobby"))?;
    let marker = root.join(".gobby/project.json");
    let simple = serde_json::json!({"id": MACHINE.to_string()});
    fs::write(&marker, simple.to_string())?;
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(
        EpochScope::Local,
        root.to_str().expect("fixture UTF-8 path"),
        &local,
        &mut backend,
    );
    assert_eq!(reads.admitted_project_root(MACHINE), Ok(Some(root.clone())));

    let oversized = serde_json::json!({
        "id": MACHINE.to_string(),
        "padding": "x".repeat(MAX_SOURCE_BYTES),
    });
    fs::write(marker, oversized.to_string())?;
    assert_eq!(reads.admitted_project_root(MACHINE), Ok(None));
    Ok(())
}

#[test]
fn project_root_resolves_then_finds_only_project_json() -> std::io::Result<()> {
    // utils/project_context.py:67-86: `cwd.resolve()`, then the first `.gobby/project.json`.
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    for directory in [
        ".gobby",
        "project/.gobby",
        "project/src",
        "tool/.gobby",
        "tool/sub",
    ] {
        fs::create_dir_all(root.join(directory))?;
    }
    fs::write(root.join(".gobby/project.json"), "{}")?;
    fs::write(root.join("project/.gobby/project.json"), "{}")?;
    fs::write(root.join("tool/.gobby/gcode.json"), "{}")?;
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, CWD, &local, &mut backend);
    assert_eq!(
        reads.project_root(&root.join("project/src")),
        Ok(Some(root.join("project")))
    );
    assert_eq!(
        reads.project_root(&root.join("tool/sub")),
        Ok(Some(root.clone()))
    );
    #[cfg(unix)]
    {
        // A lexical walk from the link would stop at `root`; the resolved walk does not.
        std::os::unix::fs::symlink(root.join("project/src"), root.join("link"))?;
        assert_eq!(
            reads.project_root(&root.join("link")),
            Ok(Some(root.join("project")))
        );
    }
    assert!(backend.is_complete(), "{backend:?}");
    Ok(())
}

/// Both links sit below a project, which Python's literal walk upward would find.
#[cfg(unix)]
#[test]
fn project_root_refuses_a_looping_or_unreadable_link() -> std::io::Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join(".gobby"))?;
    fs::write(root.join(".gobby/project.json"), "{}")?;
    symlink(root.join("second"), root.join("first"))?;
    symlink(root.join("first"), root.join("second"))?;
    let locked = root.join("locked");
    fs::create_dir(&locked)?;
    symlink(&root, locked.join("link"))?;
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, CWD, &local, &mut backend);

    let looping = reads.project_root(&root.join("first"));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))?;
    let unreadable = reads.project_root(&locked.join("link"));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700))?;

    let refused = |code| {
        Err(CheckoutReadError::Unavailable(CheckoutReadUnavailable {
            code,
            machine_id: Uuid::nil(),
        }))
    };
    assert_eq!(looping, refused(Code::LinkLoop));
    assert_eq!(unreadable, refused(Code::LinkUnreadable));
    assert!(backend.is_complete(), "{backend:?}");
    Ok(())
}

#[test]
fn node_project_root_is_the_budgeted_header_root() {
    let request = NodeRequest::Files {
        cwd: format!("{CWD}/sub"),
        paths: Vec::new(),
        read_limit: None,
    };
    let local = LocalCheckout::default();
    let mut backend =
        ScriptedCheckout::new([step(request, Ok(NodeReply::Files(facts(Vec::new()))))]);
    let mut reads = remote(&local, &mut backend);
    let cwd = Path::new(CWD).join("sub");
    assert_eq!(reads.project_root(&cwd), Ok(Some(PathBuf::from(CWD))));
    // The header is memoized per directory: a second ask reads nothing.
    assert_eq!(reads.project_root(&cwd), Ok(Some(PathBuf::from(CWD))));
    assert!(backend.is_complete(), "{backend:?}");
}

#[test]
fn git_common_dir_reads_first_line_like_python() -> std::io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let marker = root.join(".git");
    let git_dir = root.join("linked");
    fs::create_dir(&git_dir)?;
    let git_dir = git_dir.canonicalize()?;
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, CWD, &local, &mut backend);
    fs::write(&marker, "")?;
    assert_eq!(reads.git_common_dir(root), Ok(None));
    for separator in ['\r', '\u{2028}'] {
        fs::write(&marker, format!("gitdir: linked{separator}ignored"))?;
        assert_eq!(reads.git_common_dir(root), Ok(Some(git_dir.clone())));
    }
    assert!(backend.is_complete(), "{backend:?}");
    Ok(())
}

#[test]
fn node_read_limits_and_missing_versus_outside() {
    let local = LocalCheckout::default();
    let first = fact("/node/project/a", PathKind::File);
    let mut empty_cut = fact("/node/project/b", PathKind::File);
    empty_cut.truncated = true;
    empty_cut.data = Some(Vec::new());
    let missing = fact("/node/project/gone", PathKind::Missing);
    let mut outside = fact("/elsewhere", PathKind::Outside);
    outside.project_root = None;
    let both = ["/node/project/a", "/node/project/b"];
    let mut backend = ScriptedCheckout::new([
        files(&both, Some(0), vec![first.clone(), empty_cut.clone()]),
        files(&both, None, vec![first.clone(), empty_cut.clone()]),
        files(&["/node/project/gone"], Some(4), vec![missing.clone()]),
        files(&["/elsewhere"], Some(4), vec![outside.clone()]),
        // `read_prefix` resolves on the node first; its read then replays the memo.
        files(&["/node/project/gone"], None, vec![missing.clone()]),
        files(&["/elsewhere"], None, vec![outside.clone()]),
    ]);
    let mut reads = remote(&local, &mut backend);
    for limit in [Some(0), None] {
        assert_eq!(
            reads.path_facts(None, &paths(&both), limit),
            Ok(facts(vec![first.clone(), empty_cut.clone()])),
            "read_limit {limit:?} never counts a later truncated entry as a budget cut",
        );
    }
    for (path, kind) in [
        ("/node/project/gone", PathKind::Missing),
        ("/elsewhere", PathKind::Outside),
    ] {
        assert_eq!(
            reads
                .path_facts(None, &paths(&[path]), Some(4))
                .map(|f| f.files[0].kind),
            Ok(kind)
        );
    }
    assert_eq!(reads.read_prefix("/node/project/gone", None, 4), Ok(None));
    assert_eq!(reads.read_prefix("/elsewhere", None, 4), Ok(None));
    assert_eq!(reads.read_prefix("relative", None, 4), Ok(None));
    assert_eq!(
        reads.read_prefix(" \u{1f}", Some(Path::new(CWD)), 4),
        Ok(None)
    );
    assert!(backend.is_complete(), "{backend:?}");
}

#[test]
fn local_git_runs_in_the_checkout_with_stdin_bytes() -> std::io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let init = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&root)
        .status()?;
    assert!(init.success());
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, CWD, &local, &mut backend);
    let blob = b"a\0b\xff".as_slice();
    let args = ["hash-object", "-w", "--stdin"].map(OsString::from);
    let stored = reads.run_git(&root, &args, Some(blob), Duration::from_secs(10));
    let id = match stored {
        Ok(Ok(GitOutput {
            status: GitExit::Code(0),
            stdout,
            ..
        })) => stdout,
        other => return Err(std::io::Error::other(format!("hash-object: {other:?}"))),
    };
    let id = String::from_utf8_lossy(&id).trim().to_owned();
    let args = ["cat-file", "-p", id.as_str()].map(OsString::from);
    let read_back = reads.run_git(&root, &args, None, Duration::from_secs(10));
    assert_eq!(
        read_back.map(|git| git.map(|out| (out.status, out.stdout))),
        Ok(Ok((GitExit::Code(0), blob.to_vec()))),
        "stdin bytes reach Git and stdout bytes come back unchanged",
    );
    let args = ["rev-parse", "--verify", "--quiet", "refs/heads/absent"].map(OsString::from);
    let absent = reads.run_git(&root, &args, None, Duration::from_secs(10));
    assert_eq!(
        absent.map(|git| git.map(|out| out.status)),
        Ok(Ok(GitExit::Code(1)))
    );
    let nested = root.join("nested");
    fs::create_dir(&nested)?;
    assert_eq!(reads.checkout_root(&nested), Ok(Some(root.clone())));
    assert_eq!(reads.git_common_dir(&nested), Ok(Some(root.join(".git"))));
    assert!(backend.is_complete(), "{backend:?}");
    Ok(())
}

fn remote<'a>(
    local: &'a LocalCheckout,
    backend: &'a mut ScriptedCheckout,
) -> CheckoutReads<'a, ScriptedCheckout> {
    CheckoutReads::new(EpochScope::Remote(MACHINE), CWD, local, backend)
}

fn unavailable(code: Code) -> CheckoutReadError {
    CheckoutReadError::Unavailable(CheckoutReadUnavailable {
        code,
        machine_id: MACHINE,
    })
}

fn paths(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn facts(files: Vec<PathFact>) -> CheckoutFacts {
    CheckoutFacts {
        root: CWD.into(),
        project_id: PROJECT.into(),
        home: "/node".into(),
        temp_dir: "/tmp".into(),
        files,
    }
}

fn fact(path: &str, kind: PathKind) -> PathFact {
    PathFact {
        path: path.into(),
        resolved: if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("{CWD}/{path}")
        },
        kind,
        checkout_root: Some(CWD.into()),
        git_common_dir: Some(format!("{CWD}/.git")),
        project_root: Some(CWD.into()),
        project_id: Some(PROJECT.into()),
        data: None,
        truncated: false,
    }
}

fn file_request(requested: &[&str], read_limit: Option<usize>) -> NodeRequest {
    NodeRequest::Files {
        cwd: CWD.into(),
        paths: paths(requested),
        read_limit,
    }
}

fn step(request: NodeRequest, reply: Result<NodeReply, NodeReadError>) -> ScriptedRead {
    ScriptedRead {
        machine_id: MACHINE,
        request,
        reply,
    }
}

fn files(requested: &[&str], limit: Option<usize>, entries: Vec<PathFact>) -> ScriptedRead {
    step(
        file_request(requested, limit),
        Ok(NodeReply::Files(facts(entries))),
    )
}

fn git_args() -> [OsString; 2] {
    ["rev-parse", "--show-toplevel"].map(OsString::from)
}

fn git_reply(exit_code: Option<i32>, timed_out: bool, truncated: bool) -> ScriptedRead {
    step(
        NodeRequest::Git {
            cwd: CWD.into(),
            args: git_args().to_vec(),
            stdin: Some(vec![0, 1]),
            timeout_ms: 1_000,
        },
        Ok(NodeReply::Git(NodeGitResult {
            exit_code,
            timed_out,
            stdout: vec![0, 255],
            stderr: "café".into(),
            truncated,
        })),
    )
}

fn run_git(
    reads: &mut CheckoutReads<'_, ScriptedCheckout>,
) -> Result<Result<GitOutput, GitChildError>, CheckoutReadError> {
    reads.run_git(Path::new(CWD), &git_args(), Some(&[0, 1]), GIT_TIMEOUT)
}

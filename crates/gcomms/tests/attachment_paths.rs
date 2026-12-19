//! The pure parts of attachment admission answer as Python's do: `Path(file_path)
//! .expanduser().absolute()`, `Path.resolve(strict=True)` and its OSError, `_is_within`,
//! `mimetypes.guess_type` and the route's content cap read from
//! `communications.attachment_max_bytes`.
//!
//! Errno values and messages were taken from Python 3.14 on macOS (`[Errno 2]`, `[Errno 20]`,
//! `[Errno 62]`). The public OSError text names only a prefix of the caller's own text
//! (named divergence D9): never a resolved, cwd-joined or symlink-target path. For an
//! absolute caller path without symlinks it is Python's text.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use gobby_comms::attachment_send::{
    ATTACHMENT_CAP_KEY, PathRefusal, ResolveFailure, WORKSPACE_STORE_UNAVAILABLE, attachment_cap,
    caller_failure_text, expand_requested, guess_content_type, resolve_strict, within,
};
use gobby_core::family::ConfigEpoch;
use serde_json::{Value, json};

fn canonical(path: &Path) -> Result<PathBuf> {
    Ok(std::fs::canonicalize(path)?)
}

fn epoch(values: Value) -> ConfigEpoch {
    let Value::Object(map) = values else {
        return ConfigEpoch::unpublished();
    };
    ConfigEpoch {
        revision: 1,
        active_values: Arc::new(map),
    }
}

/// The key's name is the coordinator's ruling.
#[test]
fn the_cap_key_is_communications_attachment_max_bytes() {
    assert_eq!(ATTACHMENT_CAP_KEY, "communications.attachment_max_bytes");
    assert_eq!(attachment_cap(&ConfigEpoch::unpublished()), Some(65_536));
}

/// The contract default (65536, `CommunicationsConfig.attachment_max_bytes`) when nothing is
/// configured, the active value when one is, and the default again for a value that is no
/// positive integer, which Python's validator never stores.
#[test]
fn the_cap_is_the_active_value_else_the_contract_default() {
    assert_eq!(attachment_cap(&ConfigEpoch::unpublished()), Some(65_536));
    assert_eq!(
        attachment_cap(&epoch(json!({ATTACHMENT_CAP_KEY: 100}))),
        Some(100)
    );
    assert_eq!(
        attachment_cap(&epoch(json!({ATTACHMENT_CAP_KEY: 1_048_576}))),
        Some(1_048_576)
    );
    assert_eq!(
        attachment_cap(&epoch(json!({ATTACHMENT_CAP_KEY: 0}))),
        Some(65_536)
    );
    assert_eq!(
        attachment_cap(&epoch(json!({ATTACHMENT_CAP_KEY: "big"}))),
        Some(65_536)
    );
    assert_eq!(
        attachment_cap(&epoch(json!({"communications.enabled": true}))),
        Some(65_536)
    );
}

/// `mimetypes.guess_type(name)[0] or "application/octet-stream"`: the recorded `.json`
/// success, `.txt`, an extension Python does not know, no extension, and Python's
/// case-insensitive fallback.
#[test]
fn content_types_match_python_mimetypes() {
    let cases = [
        ("project.json", "application/json"),
        ("corpus-errors.txt", "text/plain"),
        ("data.unknownext", "application/octet-stream"),
        ("Makefile", "application/octet-stream"),
        ("REPORT.JSON", "application/json"),
        ("image.png", "image/png"),
        ("report.pdf", "application/pdf"),
    ];
    for (name, expected) in cases {
        assert_eq!(guess_content_type(name), expected, "{name}");
    }
}

/// `Path(file_path).expanduser().absolute()`: a relative path joins the working directory,
/// `~` expands with `HOME`, repeated separators and `.` drop, and `..` stays for the strict
/// resolution to collapse.
#[test]
fn requested_paths_expand_as_python() {
    let cwd = Path::new("/corpus/cwd");
    let home = Path::new("/corpus/home");
    let cases = [
        ("/abs/file.txt", "/abs/file.txt"),
        ("rel/file.txt", "/corpus/cwd/rel/file.txt"),
        ("rel/./a//b/", "/corpus/cwd/rel/a/b"),
        ("../up.txt", "/corpus/cwd/../up.txt"),
        ("~/report.txt", "/corpus/home/report.txt"),
        ("~", "/corpus/home"),
        ("/abs/./x//y.txt", "/abs/x/y.txt"),
    ];
    for (requested, expected) in cases {
        // The raw spelling: `PathBuf` equality ignores `.` and repeated or trailing separators.
        let expanded = expand_requested(requested, cwd, Some(home));
        assert_eq!(expanded.to_str(), Some(expected), "{requested}");
    }
}

/// A file through a symlinked directory resolves to its real path, and `..` applies after the
/// symlink it follows, as Python's `resolve` does
/// (`src/gobby/mcp_proxy/tools/communications.py:392-393`): `link/..` is the link target's
/// parent, so `link/../real/file.txt` names `deep/real/file.txt`, not the decoy a lexical `..`
/// would reach.
#[cfg(unix)]
#[test]
fn strict_resolution_follows_symlinks() -> Result<()> {
    let base = tempfile::tempdir()?;
    let real = base.path().join("deep/real");
    std::fs::create_dir_all(&real)?;
    std::fs::write(real.join("file.txt"), b"x")?;
    std::fs::create_dir(base.path().join("real"))?;
    std::fs::write(base.path().join("real/file.txt"), b"decoy")?;
    std::os::unix::fs::symlink("deep/real", base.path().join("link"))?;
    let expected = canonical(&real.join("file.txt"))?;
    let decoy = canonical(&base.path().join("real/file.txt"))?;
    assert_eq!(
        resolve_strict(&base.path().join("link/file.txt")),
        Ok(expected.clone())
    );
    let through_parent = resolve_strict(&base.path().join("link/../real/file.txt"));
    assert_eq!(through_parent, Ok(expected));
    assert_ne!(through_parent, Ok(decoy));
    Ok(())
}

/// The number of `Normal` components of `path`.
fn depth(path: &Path) -> usize {
    path.components()
        .filter(|component| matches!(component, Component::Normal(_)))
        .count()
}

/// Strict resolution's failures carry the errno, Python's `strerror` and the depth of the
/// component that failed, and no path: a missing component, a file used as a directory
/// (Python names the file), and a quote in a missing name.
#[cfg(unix)]
#[test]
fn strict_resolution_failures_carry_errno_and_depth() -> Result<()> {
    let base = tempfile::tempdir()?;
    let below = depth(base.path());
    std::fs::write(base.path().join("file.txt"), b"x")?;
    let missing = |depth| ResolveFailure {
        errno: 2,
        strerror: "No such file or directory".to_owned(),
        depth,
    };
    assert_eq!(
        resolve_strict(&base.path().join("missing/x.txt")),
        Err(missing(below + 1))
    );
    assert_eq!(
        resolve_strict(&base.path().join("file.txt/child")),
        Err(ResolveFailure {
            errno: 20,
            strerror: "Not a directory".to_owned(),
            depth: below + 1,
        })
    );
    assert_eq!(
        resolve_strict(&base.path().join("it's-missing/x")),
        Err(missing(below + 1))
    );
    assert_eq!(
        resolve_strict(Path::new("/corpus-missing/corpus-attachment.txt")),
        Err(missing(1))
    );
    Ok(())
}

/// A symlink loop answers `ELOOP` at the link (62 on macOS, 40 on Linux).
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_symlink_loop_carries_eloop() -> Result<()> {
    let base = tempfile::tempdir()?;
    let below = depth(base.path());
    std::os::unix::fs::symlink(base.path().join("loop2"), base.path().join("loop1"))?;
    std::os::unix::fs::symlink(base.path().join("loop1"), base.path().join("loop2"))?;
    let errno = if cfg!(target_os = "macos") { 62 } else { 40 };
    assert_eq!(
        resolve_strict(&base.path().join("loop1/x")),
        Err(ResolveFailure {
            errno,
            strerror: "Too many levels of symbolic links".to_owned(),
            depth: below + 1,
        })
    );
    Ok(())
}

/// D9: the public OSError text names the caller's own normalized text cut after the failing
/// caller component, or the whole text when the failure lies in the base (cwd or home).
/// Python's `repr` quoting: single quotes, double quotes when the text holds `'` and no `"`,
/// and single quotes with `\'` when it holds both.
#[test]
fn failure_texts_name_only_the_callers_own_text() {
    let missing = |depth| ResolveFailure {
        errno: 2,
        strerror: "No such file or directory".to_owned(),
        depth,
    };
    let cases = [
        (
            "/corpus-missing/corpus-attachment.txt",
            "/corpus-missing/corpus-attachment.txt",
            missing(1),
            "[Errno 2] No such file or directory: '/corpus-missing'",
        ),
        (
            "corpus-missing-rel/x.txt",
            "/corpus/cwd/corpus-missing-rel/x.txt",
            missing(3),
            "[Errno 2] No such file or directory: 'corpus-missing-rel'",
        ),
        (
            "~/docs/missing/x",
            "/corpus/home/docs/missing/x",
            missing(4),
            "[Errno 2] No such file or directory: '~/docs/missing'",
        ),
        (
            "//a/./it's/x",
            "//a/it's/x",
            missing(2),
            "[Errno 2] No such file or directory: \"//a/it's\"",
        ),
        (
            "x/y",
            "/corpus/cwd/x/y",
            missing(1),
            "[Errno 2] No such file or directory: 'x/y'",
        ),
        (
            "/a'b\"c/x",
            "/a'b\"c/x",
            missing(1),
            "[Errno 2] No such file or directory: '/a\\'b\"c'",
        ),
        (
            "/corpus/file.txt/child",
            "/corpus/file.txt/child",
            ResolveFailure {
                errno: 20,
                strerror: "Not a directory".to_owned(),
                depth: 2,
            },
            "[Errno 20] Not a directory: '/corpus/file.txt'",
        ),
    ];
    for (file_path, requested, failure, expected) in cases {
        assert_eq!(
            caller_failure_text(file_path, Path::new(requested), &failure),
            expected,
            "{file_path}"
        );
    }
}

/// `_is_within`: the root resolves strictly first, so a root named through a symlink
/// contains the real files under it; a root that does not resolve contains nothing; a
/// sibling with the root's name as a prefix is not inside it.
#[cfg(unix)]
#[test]
fn containment_resolves_the_root_strictly() -> Result<()> {
    let base = tempfile::tempdir()?;
    let root = base.path().join("root");
    std::fs::create_dir(&root)?;
    std::fs::write(root.join("in.txt"), b"x")?;
    std::fs::create_dir(base.path().join("root-sibling"))?;
    std::fs::write(base.path().join("root-sibling/out.txt"), b"x")?;
    std::os::unix::fs::symlink(&root, base.path().join("root-link"))?;
    let inside = canonical(&root.join("in.txt"))?;
    let sibling = canonical(&base.path().join("root-sibling/out.txt"))?;
    assert!(within(&inside, &base.path().join("root-link")));
    assert!(within(&inside, &root));
    assert!(!within(&sibling, &root));
    assert!(!within(&inside, &base.path().join("no-such-root")));
    Ok(())
}

/// Each refusal answers Python's text, echoing only the caller's own `file_path`; a failed
/// root lookup answers fixed text.
#[test]
fn path_refusal_texts_match_python() {
    let path = "/corpus/report.txt";
    assert_eq!(
        PathRefusal::Invalid("[Errno 2] No such file or directory: '/corpus'".into())
            .error_text(path),
        "Invalid attachment path: [Errno 2] No such file or directory: '/corpus'"
    );
    assert_eq!(
        PathRefusal::NotAFile.error_text(path),
        "Attachment path is not a file: /corpus/report.txt"
    );
    assert_eq!(
        PathRefusal::WorkspaceUnavailable.error_text(path),
        "Attachment workspace is unavailable"
    );
    assert_eq!(
        PathRefusal::OutsideWorkspace.error_text(path),
        "Attachment path is outside the workspace: /corpus/report.txt"
    );
    assert_eq!(
        PathRefusal::Store.error_text(path),
        WORKSPACE_STORE_UNAVAILABLE
    );
    assert_eq!(
        WORKSPACE_STORE_UNAVAILABLE,
        "Attachment workspace storage is unavailable"
    );
}

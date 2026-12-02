//! Side-effect captures.
//!
//! `files_home_write` snapshots `<home>/files` (each regular file's path relative to `files`, and
//! the SHA-256 of its bytes) before and after a request. Mtime is not used. The captures are the
//! created, modified and removed paths whose relative path matches the case's glob, in path order.
//! A capture may name another root under the home (`backups`, `runtime`); a `runtime` capture
//! keeps each path with its presence only. `tests/contracts/home_capture_vectors.json` holds the
//! vectors the Python recorder and this module both replay. `pg_notify` and `ws_publish` captures
//! need a live listener and join the full-daemon leg.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Walk `dir` (under `root`) and hash every regular file, and every symbolic link to one. A
/// directory reached through a symbolic link is not entered, as pathlib's `glob` does not recurse
/// through one (recurse_symlinks is false by default).
fn collect_files(root: &Path, dir: &Path, out: &mut FileSnapshot) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        let is_link = metadata.file_type().is_symlink();
        let link_to_file = is_link && std::fs::metadata(&path).is_ok_and(|target| target.is_file());
        if metadata.is_dir() {
            collect_files(root, &path, out)?;
        } else if metadata.is_file() || link_to_file {
            let relative = path.strip_prefix(root).map_err(io::Error::other)?;
            let key = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let digest = Sha256::digest(std::fs::read(&path)?);
            out.insert(key, format!("{digest:x}"));
        }
    }
    Ok(())
}

/// Byte-wise glob match: `**` matches any run of bytes, `*` any run within one segment.
fn glob_bytes(pattern: &[u8], path: &[u8]) -> bool {
    match pattern {
        [] => path.is_empty(),
        // `**/` matches zero or more whole segments, as pathlib's glob does: `**/*.json` reaches a
        // file in the root.
        [b'*', b'*', b'/', rest @ ..] => {
            glob_bytes(rest, path)
                || path
                    .iter()
                    .enumerate()
                    .any(|(index, byte)| *byte == b'/' && glob_bytes(pattern, &path[index + 1..]))
        }
        [b'*', b'*', rest @ ..] => (0..=path.len()).any(|skip| glob_bytes(rest, &path[skip..])),
        [b'*', rest @ ..] => {
            let mut skip = 0;
            loop {
                if glob_bytes(rest, &path[skip..]) {
                    return true;
                }
                if skip == path.len() || path[skip] == b'/' {
                    return false;
                }
                skip += 1;
            }
        }
        [literal, rest @ ..] => path.first() == Some(literal) && glob_bytes(rest, &path[1..]),
    }
}

/// Relative path under `files` to the lowercase hex SHA-256 of the file's bytes.
pub type FileSnapshot = BTreeMap<String, String>;

/// Hash every regular file under `<home>/files`. A missing `files` directory is an empty
/// snapshot, since the daemon creates it on its first write. A `files` that is a symbolic link
/// or not a directory is an error, never followed or skipped, as `home_files_root` of the Python
/// recorder refuses it.
pub fn files_home_snapshot(home: &Path) -> io::Result<FileSnapshot> {
    let files = home.join("files");
    let mut snapshot = FileSnapshot::new();
    match files.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => collect_files(&files, &files, &mut snapshot)?,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the files capture root is not a directory of its own",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(snapshot)
}

/// The created, modified and removed captures between two snapshots whose path matches `glob`.
/// Each capture is `{"change": ..., "path": ...}`. The change kinds come in the order created,
/// modified, removed, and each kind is sorted by path, as `files_captures` of `recorder_v3` orders
/// them.
pub fn files_home_captures(before: &FileSnapshot, after: &FileSnapshot, glob: &str) -> Vec<Value> {
    let paths: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let mut captures = Vec::new();
    for kind in ["created", "modified", "removed"] {
        for path in &paths {
            if glob_matches(glob, path) && change_of(before, after, path) == Some(kind) {
                captures.push(json!({"change": kind, "path": path}));
            }
        }
    }
    captures
}

/// The change kind of one path between two snapshots, or `None` when nothing changed.
fn change_of(before: &FileSnapshot, after: &FileSnapshot, path: &str) -> Option<&'static str> {
    match (before.get(path), after.get(path)) {
        (None, Some(_)) => Some("created"),
        (Some(_), None) => Some("removed"),
        (Some(previous), Some(current)) if previous != current => Some("modified"),
        _ => None,
    }
}

/// The roots under the run home a `files_home_write` capture may name, as `HOME_CAPTURE_ROOTS` of
/// `corpus_v3` lists them.
const FILES_ROOT: &str = "files";
const RUNTIME_ROOT: &str = "runtime";
const HOME_CAPTURE_ROOTS: [&str; 3] = [FILES_ROOT, "backups", RUNTIME_ROOT];

/// The token a whole UUID segment sorts under before the segments are numbered.
const SEGMENT_MASK: &str = "@uuid@";

/// The root a capture names (`match.root`), `files` when it names none.
fn capture_root(capture_match: &Value) -> &str {
    capture_match
        .get("root")
        .and_then(Value::as_str)
        .unwrap_or(FILES_ROOT)
}

/// Hash every regular file under the root a capture names (`match.root`, `files` by default).
/// An unknown root, a root that resolves outside the run home, and a root that is a symbolic link
/// (dangling or not) or not a directory are refused, as `home_files_root` of the Python recorder
/// refuses them. A missing root is an empty snapshot.
pub fn home_root_snapshot(home: &Path, capture_match: &Value) -> io::Result<FileSnapshot> {
    let root = capture_root(capture_match);
    if !HOME_CAPTURE_ROOTS.contains(&root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("a files_home_write capture names an unknown root {root:?}"),
        ));
    }
    let target = home.join(root);
    let mut snapshot = FileSnapshot::new();
    let metadata = match std::fs::symlink_metadata(&target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(snapshot),
        Err(error) => return Err(error),
    };
    // A dangling link resolves to nothing here; the link check below refuses it.
    match target.canonicalize() {
        Ok(resolved) if !resolved.starts_with(home.canonicalize()?) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("the {root} capture root lies outside the run home"),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // `symlink_metadata` describes the link itself, so a linked root is never a directory here.
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the {root} capture root is not a directory of its own"),
        ));
    }
    collect_files(&target, &target, &mut snapshot)?;
    Ok(snapshot)
}

/// The captures of one `files_home_write` effect between two snapshots of its root. A `files` or
/// `backups` root gives `{"change", "path"}` as `files_home_captures` does. A `runtime` root gives
/// `{"path", "present"}`, each path segment that is a whole lowercase UUID written `@uuid:N@`,
/// sorted on the path with those segments masked and then on presence, N numbering ids by first
/// appearance in that order.
pub fn home_captures(
    before: &FileSnapshot,
    after: &FileSnapshot,
    capture_match: &Value,
) -> Vec<Value> {
    let glob = capture_match
        .get("glob")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if capture_root(capture_match) != RUNTIME_ROOT {
        return files_home_captures(before, after, glob);
    }
    let paths: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let mut changed: Vec<(&str, bool)> = paths
        .into_iter()
        .filter(|path| glob_matches(glob, path) && change_of(before, after, path).is_some())
        .map(|path| (path.as_str(), after.contains_key(path)))
        .collect();
    changed.sort_by_cached_key(|(path, present)| (masked(path), *present));
    let mut ordinals: BTreeMap<&str, usize> = BTreeMap::new();
    changed
        .into_iter()
        .map(|(path, present)| {
            let segments: Vec<String> = path
                .split('/')
                .map(|segment| {
                    if is_uuid_segment(segment) {
                        let next = ordinals.len() + 1;
                        let number = *ordinals.entry(segment).or_insert(next);
                        format!("@uuid:{number}@")
                    } else {
                        segment.to_owned()
                    }
                })
                .collect();
            json!({"path": segments.join("/"), "present": present})
        })
        .collect()
}

/// `path` with each whole UUID segment replaced by the sort mask.
fn masked(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            if is_uuid_segment(segment) {
                SEGMENT_MASK
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Whether `segment` is a whole canonical UUID: lowercase hex in groups of 8, 4, 4, 4 and 12.
fn is_uuid_segment(segment: &str) -> bool {
    let groups: Vec<&str> = segment.split('-').collect();
    groups.len() == 5
        && groups.iter().zip([8, 4, 4, 4, 12]).all(|(group, width)| {
            group.len() == width
                && group
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
}

/// Whether `path` matches `pattern`. `*` matches any run of characters within one path segment,
/// and `**` matches any run of characters across segments.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    glob_bytes(pattern.as_bytes(), path.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    fn digest_of(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    #[test]
    fn star_stays_in_one_segment_and_double_star_crosses_segments() {
        assert!(glob_matches("*.json", "a.json"));
        assert!(!glob_matches("*.json", "x/a.json"));
        assert!(glob_matches("**/*.json", "x/y/a.json"));
        assert!(
            glob_matches("**/*.json", "a.json"),
            "** takes zero segments"
        );
        assert!(!glob_matches("**/*.json", "x/c.txt"));
        assert!(glob_matches("notes/*", "notes/a.txt"));
        assert!(!glob_matches("notes/*", "other/a.txt"));
    }

    #[test]
    fn created_modified_and_removed_files_are_captured_by_glob_change_kind_then_path() {
        let before: FileSnapshot = [("a.json", "h1"), ("b.json", "h2"), ("c.txt", "h3")]
            .map(|(path, hash)| (path.to_owned(), hash.to_owned()))
            .into_iter()
            .collect();
        let after: FileSnapshot = [("a.json", "h1x"), ("c.txt", "h3"), ("d.json", "h4")]
            .map(|(path, hash)| (path.to_owned(), hash.to_owned()))
            .into_iter()
            .collect();
        assert_eq!(
            files_home_captures(&before, &after, "*.json"),
            vec![
                json!({"change": "created", "path": "d.json"}),
                json!({"change": "modified", "path": "a.json"}),
                json!({"change": "removed", "path": "b.json"}),
            ]
        );
    }

    #[test]
    fn captures_follow_the_python_files_captures_golden_for_the_glob_forms() {
        // Parity golden (recorder_v3.snapshot_files and files_captures, one run of the Python
        // module): `**/*.json` over a.json, sub/b.json and sub/deep/c.txt finds a.json and
        // sub/b.json; `*.json` finds only a.json.
        let home = tempfile::tempdir().expect("home");
        let files = home.path().join("files");
        std::fs::create_dir_all(files.join("sub").join("deep")).expect("dirs");
        std::fs::write(files.join("a.json"), b"a").expect("write a");
        std::fs::write(files.join("sub").join("b.json"), b"b").expect("write b");
        std::fs::write(files.join("sub").join("deep").join("c.txt"), b"c").expect("write c");
        let snapshot = files_home_snapshot(home.path()).expect("snapshot");
        let empty = FileSnapshot::new();
        assert_eq!(
            files_home_captures(&empty, &snapshot, "**/*.json"),
            vec![
                json!({"change": "created", "path": "a.json"}),
                json!({"change": "created", "path": "sub/b.json"}),
            ]
        );
        assert_eq!(
            files_home_captures(&empty, &snapshot, "*.json"),
            vec![json!({"change": "created", "path": "a.json"})]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_file_is_a_file_and_a_link_to_a_directory_is_not_entered() {
        let home = tempfile::tempdir().expect("home");
        let files = home.path().join("files");
        let elsewhere = home.path().join("elsewhere");
        std::fs::create_dir_all(&files).expect("files");
        std::fs::create_dir_all(&elsewhere).expect("elsewhere");
        std::fs::write(elsewhere.join("target.json"), b"t").expect("write target");
        std::fs::write(elsewhere.join("inner.json"), b"i").expect("write inner");
        std::os::unix::fs::symlink(elsewhere.join("target.json"), files.join("link.json"))
            .expect("file link");
        std::os::unix::fs::symlink(&elsewhere, files.join("dirlink")).expect("dir link");
        let snapshot = files_home_snapshot(home.path()).expect("snapshot");
        assert_eq!(
            snapshot.keys().cloned().collect::<Vec<_>>(),
            vec!["link.json".to_owned()]
        );
    }

    /// Golden: `snapshot_files` of `recorder_v3.py` with the glob `**/*` on this tree gives
    /// `a.json`, `link_file.json` and `sub/b.json`. The link to a file is a file, and the link to
    /// the directory `linkdir` is not entered (pathlib's `glob` does not recurse into it).
    #[cfg(unix)]
    #[test]
    fn the_symlink_tree_matches_the_python_snapshot_golden() {
        let home = tempfile::tempdir().expect("home");
        let files = home.path().join("files");
        std::fs::create_dir_all(files.join("sub")).expect("sub");
        std::fs::write(files.join("a.json"), b"a").expect("a");
        std::fs::write(files.join("sub").join("b.json"), b"b").expect("b");
        std::os::unix::fs::symlink(files.join("a.json"), files.join("link_file.json"))
            .expect("file link");
        std::os::unix::fs::symlink(files.join("sub"), files.join("linkdir")).expect("dir link");
        let snapshot = files_home_snapshot(home.path()).expect("snapshot");
        assert_eq!(
            snapshot.keys().cloned().collect::<Vec<_>>(),
            vec![
                "a.json".to_owned(),
                "link_file.json".to_owned(),
                "sub/b.json".to_owned()
            ]
        );
    }

    #[test]
    fn snapshot_hashes_regular_files_under_files_by_relative_path() {
        let home = tempfile::tempdir().expect("home");
        let files = home.path().join("files");
        std::fs::create_dir_all(files.join("sub")).expect("dirs");
        std::fs::write(files.join("x.json"), b"abc").expect("write x");
        std::fs::write(files.join("sub").join("y.json"), b"def").expect("write y");

        let snapshot = files_home_snapshot(home.path()).expect("snapshot");
        let expected: FileSnapshot = [
            ("sub/y.json".to_owned(), digest_of(b"def")),
            ("x.json".to_owned(), digest_of(b"abc")),
        ]
        .into_iter()
        .collect();
        assert_eq!(snapshot, expected);
    }

    #[cfg(unix)]
    #[test]
    fn a_files_root_that_is_a_link_or_not_a_directory_is_refused() {
        let linked = tempfile::tempdir().expect("home");
        let elsewhere = linked.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("elsewhere");
        std::fs::write(elsewhere.join("a.json"), b"a").expect("write a");
        std::os::unix::fs::symlink(&elsewhere, linked.path().join("files")).expect("root link");
        let plain = tempfile::tempdir().expect("home");
        std::fs::write(plain.path().join("files"), b"not a directory").expect("write files");
        for (label, home) in [("a linked", &linked), ("a plain-file", &plain)] {
            let refused = files_home_snapshot(home.path());
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.to_string().contains("capture root")),
                "{label} files root is not refused: {refused:?}"
            );
        }
    }

    fn capture_vectors() -> Vec<Value> {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/contracts/home_capture_vectors.json");
        let file: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read vectors")).expect("json");
        file["vectors"].as_array().expect("vectors").clone()
    }

    fn vectors_expecting(expect: &str) -> Vec<Value> {
        capture_vectors()
            .into_iter()
            .filter(|vector| vector["expect"] == expect)
            .collect()
    }

    /// Make the run home hold exactly `tree`, from a home that holds `before`.
    fn write_tree(home: &Path, before: &Value, tree: &Value) {
        let tree = tree.as_object().expect("tree");
        for path in before.as_object().expect("before").keys() {
            if !tree.contains_key(path) {
                std::fs::remove_file(home.join(path)).expect("remove");
            }
        }
        for (path, content) in tree {
            let target = home.join(path);
            std::fs::create_dir_all(target.parent().expect("parent")).expect("dirs");
            std::fs::write(&target, content.as_str().expect("content")).expect("write");
        }
    }

    #[test]
    fn the_shared_capture_vectors_replay_through_the_root_dispatch() {
        let vectors = vectors_expecting("captures");
        assert!(!vectors.is_empty(), "the vector file holds capture vectors");
        for vector in vectors {
            let id = vector["id"].as_str().expect("id");
            let home = tempfile::tempdir().expect("home");
            write_tree(home.path(), &json!({}), &vector["before"]);
            let before = home_root_snapshot(home.path(), &vector["match"]).expect("before");
            write_tree(home.path(), &vector["before"], &vector["after"]);
            let after = home_root_snapshot(home.path(), &vector["match"]).expect("after");
            let captures = home_captures(&before, &after, &vector["match"]);
            assert_eq!(Value::Array(captures), vector["captures"], "{id} captures");
        }
    }

    #[test]
    fn the_shared_capture_vectors_refuse_an_unknown_root() {
        let vectors = vectors_expecting("refused");
        assert!(!vectors.is_empty(), "the vector file holds refused vectors");
        for vector in vectors {
            let id = vector["id"].as_str().expect("id");
            let home = tempfile::tempdir().expect("home");
            let refused = home_root_snapshot(home.path(), &vector["match"]).is_err();
            assert!(refused, "{id}: an unknown capture root is refused");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_capture_root_that_resolves_outside_the_run_home_is_refused() {
        let base = tempfile::tempdir().expect("base");
        let home = base.path().join("home");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(&outside).expect("outside");
        std::os::unix::fs::symlink(&outside, home.join("backups")).expect("root link");
        let refused =
            home_root_snapshot(&home, &json!({"root": "backups", "glob": "*/tasks.jsonl"}))
                .is_err();
        assert!(refused, "a root linked outside the run home is refused");
    }

    #[cfg(unix)]
    #[test]
    fn a_capture_root_that_is_a_link_or_not_a_directory_is_refused() {
        let dangling = tempfile::tempdir().expect("home");
        std::os::unix::fs::symlink(
            dangling.path().join("missing"),
            dangling.path().join("files"),
        )
        .expect("dangling link");
        let linked = tempfile::tempdir().expect("home");
        std::fs::create_dir_all(linked.path().join("elsewhere")).expect("elsewhere");
        std::os::unix::fs::symlink(linked.path().join("elsewhere"), linked.path().join("files"))
            .expect("inside link");
        let plain = tempfile::tempdir().expect("home");
        std::fs::write(plain.path().join("files"), b"not a directory").expect("write files");
        for (label, home) in [
            ("a dangling", &dangling),
            ("a linked", &linked),
            ("a plain-file", &plain),
        ] {
            let refused = home_root_snapshot(home.path(), &json!({"root": "files"}));
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.to_string().contains("capture root")),
                "{label} capture root is not refused: {refused:?}"
            );
        }
    }

    #[test]
    fn a_missing_capture_root_has_an_empty_snapshot() {
        let home = tempfile::tempdir().expect("home");
        let snapshot =
            home_root_snapshot(home.path(), &json!({"root": "backups"})).expect("missing root");
        assert!(snapshot.is_empty());
    }

    #[test]
    fn a_home_without_a_files_directory_has_an_empty_snapshot() {
        let home = tempfile::tempdir().expect("home");
        assert!(
            files_home_snapshot(home.path())
                .expect("snapshot")
                .is_empty()
        );
    }
}

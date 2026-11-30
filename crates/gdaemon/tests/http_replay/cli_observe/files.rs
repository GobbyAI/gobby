//! Live file and directory effects from the sealed CLI's declared capture roots.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs;
use std::io;
use std::path::Path;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::super::corpus::Case;
use super::super::side_effects::{FileSnapshot, files_home_captures};
use super::super::{DriverError, shape};

#[derive(Default)]
struct Snapshot {
    files: FileSnapshot,
    directories: BTreeSet<String>,
}

pub(super) struct Capture<'a> {
    index: usize,
    root: &'a Path,
    glob: &'a str,
    before: Snapshot,
}

pub(super) fn arm<'a>(
    case: &'a Case,
    home: &'a Path,
    cwd: &'a Path,
) -> Result<Vec<Capture<'a>>, DriverError> {
    case.side_effects
        .iter()
        .enumerate()
        .filter(|(_, effect)| effect["channel"] == "cli_files_write")
        .map(|(index, effect)| {
            let root = match effect["match"]["root"].as_str() {
                Some("home") => home,
                Some("cwd") => cwd,
                _ => {
                    return Err(shape(format!(
                        "{}: invalid CLI file capture root",
                        case.name
                    )));
                }
            };
            let glob = effect["match"]["glob"]
                .as_str()
                .ok_or_else(|| shape(format!("{}: missing CLI file capture glob", case.name)))?;
            let before = snapshot(root, glob).map_err(DriverError::Io)?;
            Ok(Capture {
                index,
                root,
                glob,
                before,
            })
        })
        .collect()
}

impl Capture<'_> {
    pub(super) fn drain(self) -> Result<(usize, Value), DriverError> {
        let after = snapshot(self.root, self.glob).map_err(DriverError::Io)?;
        Ok((self.index, Value::Array(changes(&self.before, &after))))
    }
}

fn snapshot(root: &Path, glob: &str) -> io::Result<Snapshot> {
    let mut snapshot = Snapshot::default();
    // The selected root is canonical before launch. A deleted or replaced root has no entries.
    match root.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() && root.canonicalize()? == root => {}
        Ok(_) => return Ok(snapshot),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(snapshot),
        Err(error) => return Err(error),
    }
    let pattern: Vec<_> = glob
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if !kind.is_dir() && !kind.is_file() {
                continue;
            }
            let path = entry.path();
            let relative = path.strip_prefix(root).map_err(io::Error::other)?;
            let name = relative.to_string_lossy();
            let parts: Vec<_> = name.split('/').collect();
            let selected = matches(&pattern, &parts);
            if kind.is_dir() {
                if selected {
                    snapshot.directories.insert(name.into_owned());
                }
                pending.push(path);
            } else if selected && !glob.ends_with('/') {
                let digest = Sha256::digest(fs::read(&path)?);
                snapshot
                    .files
                    .insert(name.into_owned(), format!("{digest:x}"));
            }
        }
    }
    Ok(snapshot)
}

fn matches(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => {
            matches(rest, path) || (!path.is_empty() && matches(pattern, &path[1..]))
        }
        Some((segment, rest)) => path
            .split_first()
            .is_some_and(|(name, tail)| segment_matches(segment, name) && matches(rest, tail)),
    }
}

fn segment_matches(pattern: &str, name: &str) -> bool {
    let (Ok(pattern), Ok(name)) = (CString::new(pattern), CString::new(name)) else {
        return false;
    };
    // SAFETY: both NUL-terminated inputs remain alive for the entire call.
    unsafe { libc::fnmatch(pattern.as_ptr(), name.as_ptr(), libc::FNM_NOESCAPE) == 0 }
}

fn changes(before: &Snapshot, after: &Snapshot) -> Vec<Value> {
    let mut items = files_home_captures(&before.files, &after.files, "**");
    for (kind, snapshot, other) in [("created", after, before), ("removed", before, after)] {
        let populated: BTreeSet<_> = snapshot
            .files
            .keys()
            .flat_map(|name| Path::new(name).ancestors().skip(1))
            .collect();
        for dir in snapshot.directories.difference(&other.directories) {
            if !populated.contains(Path::new(dir)) {
                items.push(json!({"change": kind, "path": format!("{dir}/")}));
            }
        }
    }
    items.sort_by(|a, b| {
        a["change"]
            .as_str()
            .cmp(&b["change"].as_str())
            .then_with(|| a["path"].as_str().cmp(&b["path"].as_str()))
    });
    items
}

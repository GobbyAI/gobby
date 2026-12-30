use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    io::{self, Seek},
};

use gobby_core::files_home::RelPath;
use tar::{Archive, EntryType};

use crate::files_archive::{FilesArchiveError, MemberGraph, OperatorPath, restore::is_sparse};

use super::ArchiveError;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Area {
    Home,
    Files,
    Project,
    Docker,
    Postgres,
}

#[derive(Debug)]
pub(super) struct Member {
    pub area: Area,
    pub name: String,
    pub relative: RelPath,
    pub directory: bool,
    pub mode: u32,
    pub offset: u64,
    pub size: u64,
}

pub(super) fn read_members(
    file: &mut File,
    restore_identity: bool,
) -> Result<Vec<Member>, ArchiveError> {
    let length = file.metadata()?.len();
    if length == 0 {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    file.rewind()?;
    let mut tar = Archive::new(file);
    let mut names = HashSet::new();
    let mut graph = BTreeMap::new();
    let mut files = MemberGraph::default();
    let mut members = Vec::new();
    for entry in tar.entries()? {
        let mut entry = entry?;
        let name = String::from_utf8(entry.path_bytes().into_owned())
            .map_err(|_| FilesArchiveError::UnsafeMember)?;
        if !names.insert(name.trim_end_matches('/').to_owned()) {
            return Err(conflict(&name));
        }
        let Some((mut area, relative)) = classify(&name) else {
            continue;
        };
        let directory = match entry.header().entry_type() {
            EntryType::Directory => true,
            EntryType::Regular if !name.ends_with('/') && !is_sparse(&mut entry)? => false,
            _ => {
                return Err(unsafe_member(
                    &name,
                    "only regular files and directories are supported",
                ));
            }
        };
        let mut relative = normalize(&name, relative)?;
        if area == Area::Home {
            let qualified = format!("gobby/{relative}");
            let Some((normalized_area, normalized_path)) = classify(&qualified) else {
                continue;
            };
            area = normalized_area;
            relative = normalized_path.to_owned();
        }
        if area == Area::Home
            && let Some(control) = relative.split('/').next().and_then(control_name)
        {
            if directory
                || relative != control
                || !matches!(control, "bootstrap.yaml" | "machine_id")
            {
                return Err(unsafe_member(&name, "maintenance control path"));
            }
            if control == "machine_id" && !restore_identity {
                continue;
            }
        }
        if relative.is_empty() {
            if directory {
                continue;
            }
            return Err(unsafe_member(
                &name,
                "resolved path must stay within the destination",
            ));
        }
        let size = if directory { 0 } else { entry.size() };
        let offset = entry.raw_file_position();
        if offset.checked_add(size).is_none_or(|end| end > length) {
            return Err(FilesArchiveError::Size.into());
        }
        let relative = if area == Area::Files {
            files.add(&relative, directory, size)?
        } else {
            RelPath::new(&relative).map_err(|_| {
                unsafe_member(&name, "resolved path must stay within the destination")
            })?
        };
        if graph
            .insert((area, relative.as_str().to_owned()), directory)
            .is_some()
        {
            return Err(conflict(&name));
        }
        members.push(Member {
            area,
            name,
            relative,
            directory,
            mode: entry.header().mode()?,
            offset,
            size,
        });
    }
    files.finish()?;
    for member in &members {
        let relative = member.relative.as_str();
        for (end, _) in relative.match_indices('/') {
            if graph.get(&(member.area, relative[..end].to_owned())) == Some(&false) {
                return Err(conflict(&member.name));
            }
        }
    }
    Ok(members)
}

pub(super) const CONTROL_NAMES: [&str; 6] = [
    "gobby.pid",
    "gobby.pid.lock",
    "managed-services.lock",
    ".bootstrap.yaml.lock",
    "bootstrap.yaml",
    "machine_id",
];

pub(super) fn control_name(name: &str) -> Option<&'static str> {
    if name.is_ascii() {
        CONTROL_NAMES
            .into_iter()
            .find(|control| name.eq_ignore_ascii_case(control))
    } else {
        let folded = name.to_uppercase().to_lowercase();
        CONTROL_NAMES.into_iter().find(|control| folded == *control)
    }
}

fn classify(name: &str) -> Option<(Area, &str)> {
    if name == "gobby/manifest.json" {
        return None;
    }
    if name == "gobby/files" {
        return Some((Area::Files, ""));
    }
    if let Some(relative) = name.strip_prefix("gobby/files/") {
        return Some((Area::Files, relative));
    }
    if let Some(relative) = name.strip_prefix("gobby/postgres/") {
        return Some((Area::Postgres, relative));
    }
    if let Some(relative) = name.strip_prefix("gobby/docker-volumes/") {
        return Some((Area::Docker, relative));
    }
    if let Some(relative) = name.strip_prefix("project-gobby") {
        return Some((
            Area::Project,
            relative.strip_prefix('/').unwrap_or(relative),
        ));
    }
    name.strip_prefix("gobby/")
        .map(|relative| (Area::Home, relative))
}

fn normalize(name: &str, relative: &str) -> Result<String, ArchiveError> {
    let bytes = relative.as_bytes();
    let drive = matches!(bytes, [first, b':', ..] if first.is_ascii_alphabetic());
    if relative.starts_with(['/', '\\']) || drive {
        return Err(unsafe_member(name, "absolute paths are not allowed"));
    }
    if relative.split(['/', '\\']).any(|part| part == "..") {
        return Err(unsafe_member(
            name,
            "parent-directory traversal is not allowed",
        ));
    }
    Ok(relative
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect::<Vec<_>>()
        .join("/"))
}

pub(super) fn unsafe_member(name: &str, reason: &'static str) -> ArchiveError {
    ArchiveError::UnsafeMember {
        name: member_name(name),
        reason,
    }
}

pub(super) fn member_name(name: &str) -> String {
    let delimiter = if name.contains('\'') && !name.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut repr = String::new();
    repr.push(delimiter);
    for character in name.chars() {
        match character {
            '\n' => repr.push_str("\\n"),
            '\r' => repr.push_str("\\r"),
            '\t' => repr.push_str("\\t"),
            '\\' => repr.push_str("\\\\"),
            value if value == delimiter => {
                repr.push('\\');
                repr.push(value);
            }
            value @ ('\'' | '"') => repr.push(value),
            value if value.escape_debug().count() > 1 => {
                let value = u32::from(value);
                if value <= 0xff {
                    repr.push_str(&format!("\\x{value:02x}"));
                } else if value <= 0xffff {
                    repr.push_str(&format!("\\u{value:04x}"));
                } else {
                    repr.push_str(&format!("\\U{value:08x}"));
                }
            }
            value => repr.push(value),
        }
    }
    repr.push(delimiter);
    repr
}

fn conflict(name: &str) -> ArchiveError {
    ArchiveError::ConflictingMember(OperatorPath::new(name))
}

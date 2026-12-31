//! Dormant checks for a retained binary generation before restore.

use std::collections::BTreeMap;
use std::fs::{self, Metadata};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{Map, Value};

use super::generations::{promotion_refusal, retention_refusal};
use super::release::native::probe_native_version;
use super::release::{file_digest, open_regular};
use crate::installed_set::{IDENTITY_STAMP_NAME, SET_MEMBERS, native_bin_name, validate_identity};

// Preserve the restore command's ordering for an all-member request.
const RESTORE_ORDER: [&str; 6] = ["gcode", "gdaemon", "ghook", "gclient", "gmcp", "gterm"];
// Format-1 manifests enumerate at most six members and their short sidecar names.
const MAX_JSON_BYTES: u64 = 1024 * 1024;

mod cut;
mod execute;
mod release;
mod run;
mod stage;

pub use execute::{RestoreExecution, RestoreOutcome, execute_restore};
pub use release::{RestoreReleaseRequest, preflight_restore_release};
pub use run::{RestoreRun, run_restore};
pub use stage::RestoreStage;

#[cfg(test)]
mod tests;

/// Select retained members from a generation under a trusted bin directory.
pub struct RestoreRequest<'a> {
    pub bin_dir: &'a Path,
    pub generation_id: &'a str,
    pub names: &'a [&'a str],
    pub all_members: bool,
    pub hold_token: Option<&'a str>,
    pub now: SystemTime,
}

/// Trusted checkout root and absolute Git executable selected by the caller.
pub struct RestoreSource<'a> {
    pub checkout: &'a Path,
    pub git: &'a Path,
}

/// A retained member checked against the recorded version and executable digest.
#[derive(Debug, PartialEq, Eq)]
pub struct RetainedMember {
    pub name: &'static str,
    pub version: String,
    pub sha256: String,
    pub files: Vec<PathBuf>,
}

#[derive(Default)]
struct RestoreMetadata {
    schema_identity: Value,
    source_identities: BTreeMap<&'static str, String>,
    source_commits: BTreeMap<&'static str, String>,
}

/// Check the selected retained members without replacing any installed files.
///
/// The caller supplies an owner-controlled bin directory and trusted retained
/// artifacts. This snapshot is advisory. A restore must bind the checked bytes
/// to its private staged copy and recheck admission under the generation lock.
pub fn preflight_retained_restore(
    request: RestoreRequest<'_>,
) -> Result<Vec<RetainedMember>, String> {
    preflight(request, None, probe_native_version)
}

/// Check runner-cut ancestry and retention as part of a dormant restore preflight.
///
/// Retention tests whether the store can be written with a transient probe file.
/// The trust and byte-binding requirements of [`preflight_retained_restore`]
/// also apply here.
pub fn preflight_admitted_restore(
    request: RestoreRequest<'_>,
    source: RestoreSource<'_>,
) -> Result<Vec<RetainedMember>, String> {
    preflight_admitted_with_probe(request, source, probe_native_version)
}

/// Prepare a private copy of admitted retained files and probe the copy.
/// The retained `gobby` executable alias requires separate admission before staging.
/// The caller must supply an installed bin path with trusted parent directories.
pub fn stage_admitted_restore(
    request: RestoreRequest<'_>,
    source: RestoreSource<'_>,
) -> Result<RestoreStage, String> {
    stage_admitted_with_probe(request, source, probe_native_version)
}

fn stage_admitted_with_probe(
    request: RestoreRequest<'_>,
    source: RestoreSource<'_>,
    probe: impl FnMut(&Path) -> Option<String>,
) -> Result<RestoreStage, String> {
    let bin_dir = request.bin_dir;
    let id = request.generation_id;
    stage::require_bin(bin_dir)?;
    let (members, metadata) = admit(request, Some(source))?;
    let mut stage = stage::stage_checked_restore(bin_dir, id, members, probe)?;
    stage.metadata = metadata;
    Ok(stage)
}

fn preflight_admitted_with_probe(
    request: RestoreRequest<'_>,
    source: RestoreSource<'_>,
    probe: impl FnMut(&Path) -> Option<String>,
) -> Result<Vec<RetainedMember>, String> {
    preflight(request, Some(source), probe)
}

#[cfg(test)]
fn preflight_with_probe(
    request: RestoreRequest<'_>,
    probe: impl FnMut(&Path) -> Option<String>,
) -> Result<Vec<RetainedMember>, String> {
    preflight(request, None, probe)
}

fn preflight(
    request: RestoreRequest<'_>,
    source: Option<RestoreSource<'_>>,
    probe: impl FnMut(&Path) -> Option<String>,
) -> Result<Vec<RetainedMember>, String> {
    let id = request.generation_id;
    let generation = request.bin_dir.join("generations").join(id);
    let (members, _) = admit(request, source)?;
    probe_versions(&generation, id, &members, probe)?;
    Ok(members)
}

fn admit(
    request: RestoreRequest<'_>,
    source: Option<RestoreSource<'_>>,
) -> Result<(Vec<RetainedMember>, RestoreMetadata), String> {
    let id = request.generation_id;
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err("invalid retained generation ID".to_owned());
    }
    let root = fs::metadata(request.bin_dir)
        .map_err(|error| format!("could not inspect installed bin directory: {error}"))?;
    if !root.is_dir() || !trusted_permissions(&root, &root) {
        return Err("installed bin directory must be owner-controlled".to_owned());
    }
    let store = request.bin_dir.join("generations");
    let generation = store.join(id);
    require_directory(&store, &root)
        .map_err(|error| format!("retained generation store: {error}"))?;
    require_directory(&generation, &root)
        .map_err(|error| format!("retained generation directory: {error}"))?;
    let manifest = read_json(&generation.join("manifest.json"), &root)
        .map_err(|error| format!("retained generation manifest: {error}"))?;
    if manifest["format"].as_u64() != Some(1)
        || manifest["id"].as_str() != Some(id)
        || manifest["seq"].as_u64().is_none()
    {
        return Err("retained generation manifest does not match its format or ID".to_owned());
    }
    let records = manifest["members"]
        .as_object()
        .ok_or("retained generation does not record members")?;
    let names = select_members(records, request.names, request.all_members)?;
    check_schema(request.bin_dir, &root, &manifest["schema_identity"], &names)?;
    let state = store.join("state.json");
    match require_file(&state, &root) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("retained generation state: {error}")),
    }

    let mut members = Vec::with_capacity(names.len());
    for &name in &names {
        let member = retained_member(&generation, &root, name, &records[name])?;
        if let Some(reason) = promotion_refusal(
            request.bin_dir,
            name,
            Some(&member.version),
            request.hold_token,
            request.now,
        ) {
            return Err(reason);
        }
        members.push(member);
    }
    if let Some(source) = source {
        cut::check_runner_cut(&source, id, records, &names)?;
        if let Some(reason) = retention_refusal(request.bin_dir, request.now) {
            return Err(reason);
        }
    }
    let recorded_text = |field: &str| {
        names
            .iter()
            .filter_map(|&name| {
                let value = records[name][field]
                    .as_str()
                    .filter(|value| !value.is_empty())?;
                Some((name, value.to_owned()))
            })
            .collect()
    };
    let metadata = RestoreMetadata {
        schema_identity: manifest["schema_identity"].clone(),
        source_identities: recorded_text("source_identity"),
        source_commits: recorded_text("source_commit"),
    };
    Ok((members, metadata))
}

fn probe_versions(
    directory: &Path,
    id: &str,
    members: &[RetainedMember],
    mut probe: impl FnMut(&Path) -> Option<String>,
) -> Result<(), String> {
    for member in members {
        let binary = directory.join(native_bin_name(member.name));
        let observed = probe(&binary);
        if observed.as_deref() != Some(member.version.as_str()) {
            return Err(format!(
                "retained {} reports version {}, but generation {id} records {}",
                member.name,
                observed.as_deref().unwrap_or("unavailable"),
                member.version,
            ));
        }
    }
    Ok(())
}

fn select_members(
    records: &Map<String, Value>,
    names: &[&str],
    all_members: bool,
) -> Result<Vec<&'static str>, String> {
    if all_members {
        if !names.is_empty() {
            return Err("member names and all members cannot be combined".to_owned());
        }
        let selected: Vec<_> = RESTORE_ORDER
            .into_iter()
            .filter(|name| records.contains_key(*name))
            .collect();
        if selected.is_empty() {
            return Err("generation does not record any managed binary".to_owned());
        }
        return Ok(selected);
    }
    let names = if names.is_empty() {
        &["gdaemon"][..]
    } else {
        names
    };
    let mut selected = Vec::with_capacity(RESTORE_ORDER.len());
    for &name in names {
        let managed = RESTORE_ORDER
            .into_iter()
            .find(|managed| *managed == name)
            .ok_or_else(|| format!("{name} is not a managed binary"))?;
        if !records.contains_key(name) {
            return Err(format!("generation does not record {name}"));
        }
        if selected.contains(&managed) {
            return Err(format!("duplicate restore member: {name}"));
        }
        selected.push(managed);
    }
    Ok(selected)
}

fn check_schema(
    bin_dir: &Path,
    root: &Metadata,
    retained: &Value,
    names: &[&str],
) -> Result<(), String> {
    let count = names
        .iter()
        .filter(|name| SET_MEMBERS.contains(name))
        .count();
    if count == 0 || count == SET_MEMBERS.len() {
        return Ok(());
    }
    let matching = read_json(&bin_dir.join(IDENTITY_STAMP_NAME), root)
        .is_ok_and(|installed| installed == *retained && validate_identity(retained).is_ok());
    if !matching {
        return Err("retained and installed schema identity must match for a partial workspace restore; restore gcode, gdaemon and ghook together".to_owned());
    }
    Ok(())
}

fn retained_member(
    generation: &Path,
    root: &Metadata,
    name: &'static str,
    record: &Value,
) -> Result<RetainedMember, String> {
    let binary_name = native_bin_name(name);
    let binary = generation.join(&binary_name);
    require_file(&binary, root).map_err(|error| format!("retained {name}: {error}"))?;
    let mut files = vec![binary.clone()];
    let recorded = record["files"]
        .as_array()
        .ok_or_else(|| format!("retained {name} does not record its files"))?;
    for file in recorded {
        let file = file
            .as_str()
            .filter(|file| *file == binary_name || allowed_sidecar(name, file))
            .ok_or_else(|| format!("invalid retained file name for {name}"))?;
        if file == binary_name {
            continue;
        }
        let path = generation.join(file);
        require_file(&path, root).map_err(|error| format!("retained {file}: {error}"))?;
        if !files.contains(&path) {
            files.push(path);
        }
    }
    let sha256 =
        file_digest(&binary).map_err(|error| format!("retained {name} sha256: {error}"))?;
    if record["sha256"].as_str() != Some(sha256.as_str()) {
        return Err(format!("retained {name} differs from its manifest sha256"));
    }
    let version = record["version"]
        .as_str()
        .filter(|version| !version.is_empty())
        .ok_or_else(|| format!("generation records no version for {name}"))?;
    Ok(RetainedMember {
        name,
        version: version.to_owned(),
        sha256,
        files,
    })
}

fn allowed_sidecar(member: &str, file: &str) -> bool {
    let member_sidecar = file
        .strip_prefix('.')
        .and_then(|file| file.strip_prefix(member));
    matches!(
        member_sidecar,
        Some("-release-identity.json" | "-version" | "-install.json" | "-source-sha256")
    ) || match member {
        "gclient" => file == native_bin_name("gobby"),
        "gdaemon" => file == IDENTITY_STAMP_NAME,
        "ghook" => matches!(file, ".ghook-compatibility" | ".ghook-runtime.json"),
        _ => false,
    }
}

fn require_directory(path: &Path, root: &Metadata) -> io::Result<()> {
    let metadata = path.symlink_metadata()?;
    if metadata.is_dir() && trusted_permissions(&metadata, root) {
        Ok(())
    } else {
        Err(io::Error::other("expected an owner-controlled directory"))
    }
}

fn require_file(path: &Path, root: &Metadata) -> io::Result<()> {
    let metadata = path.symlink_metadata()?;
    if metadata.is_file() && trusted_permissions(&metadata, root) {
        Ok(())
    } else {
        Err(io::Error::other(
            "expected an owner-controlled regular file",
        ))
    }
}

#[cfg(unix)]
fn trusted_permissions(metadata: &Metadata, root: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    metadata.uid() == root.uid() && metadata.mode() & 0o022 == 0
}

#[cfg(not(unix))]
fn trusted_permissions(_metadata: &Metadata, _root: &Metadata) -> bool {
    true
}

fn read_json(path: &Path, root: &Metadata) -> io::Result<Value> {
    require_file(path, root)?;
    let mut bytes = Vec::new();
    open_regular(path)?
        .take(MAX_JSON_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_JSON_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "restore metadata exceeds size limit",
        ));
    }
    serde_json::from_slice(&bytes).map_err(io::Error::from)
}

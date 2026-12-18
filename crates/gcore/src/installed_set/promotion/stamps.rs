//! Dormant workspace promotion stamps.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use serde_json::{Value, json};
use time::OffsetDateTime;

use super::release::native::probe_native_version;
use super::swap::{PreparedSwap, SwapReport, SwapRequest, require_regular_stage, swap_prepared};
use crate::durable_file::durable_replace;
use crate::installed_set::{IDENTITY_STAMP_NAME, Identity, SET_MEMBERS};
use crate::json::{CANONICAL, Json, PYTHON, Style, dumps};

const RUNTIME_STAMP_NAME: &str = ".ghook-runtime.json";

#[cfg(test)]
mod tests;

/// Install sidecar provenance common to a complete workspace promotion.
pub struct WorkspaceMetadata<'a> {
    pub install_method: &'a str,
    pub target: &'a str,
}

/// A staged swap with the schema identity already checked by workspace preflight.
pub struct WorkspaceRequest<'a> {
    pub swap: SwapRequest<'a>,
    pub identity: &'a Identity,
    pub metadata: Option<&'a WorkspaceMetadata<'a>>,
}

/// Install staged workspace members and settle stamps while holding the generation lock.
///
/// Callers supply stages from trusted artifacts and the schema identity from
/// workspace preflight. The callbacks execute inside the generation guard.
pub fn promote_staged_workspace(
    request: WorkspaceRequest<'_>,
    settle: impl FnMut(&str) -> io::Result<()>,
    after_swap: impl FnOnce() -> io::Result<()>,
) -> SwapReport {
    promote_with_probe(request, probe_native_version, settle, after_swap)
}

fn promote_with_probe(
    request: WorkspaceRequest<'_>,
    probe: impl FnMut(&Path) -> Option<String>,
    mut settle: impl FnMut(&str) -> io::Result<()>,
    after_swap: impl FnOnce() -> io::Result<()>,
) -> SwapReport {
    let WorkspaceRequest {
        swap,
        identity,
        metadata,
    } = request;
    let prepared = match PreparedSwap::new(swap) {
        Ok(prepared) => prepared,
        Err(cause) => return SwapReport::preparation_failed(cause),
    };
    let complete = prepared.members().len() == SET_MEMBERS.len();
    let metadata = if let Some(metadata) = metadata {
        if !complete {
            return SwapReport::preparation_failed(io::Error::new(
                io::ErrorKind::InvalidInput,
                "workspace promotion metadata requires all three binary set members",
            ));
        }
        match staged_versions(&prepared, probe) {
            Ok(versions) => Some((metadata, versions)),
            Err(cause) => return SwapReport::preparation_failed(cause),
        }
    } else {
        None
    };
    let runtime = prepared
        .members()
        .find_map(|(staged, _)| staged.runtime_stamp());

    swap_prepared(
        prepared,
        |bin_dir, name, _| {
            if let Some((metadata, versions)) = &metadata {
                let version = versions.get(name).ok_or_else(|| {
                    io::Error::other(format!("missing staged version for {name}"))
                })?;
                write_member_metadata(bin_dir, name, version, metadata)?;
            }
            settle(name)
        },
        |bin_dir, settled| {
            let schema = if settled && complete {
                write_schema_stamp(bin_dir, identity)
            } else {
                Ok(())
            };
            if let Some(runtime) = runtime
                && let Err(error) = write_stamp(bin_dir, RUNTIME_STAMP_NAME, runtime)
            {
                return match schema {
                    Ok(()) => Err(error),
                    Err(schema_error) => Err(io::Error::new(
                        error.kind(),
                        format!("{error} (schema stamp failed first: {schema_error})"),
                    )),
                };
            }
            schema?;
            if settled {
                after_swap()?;
            }
            Ok(())
        },
    )
}

fn staged_versions(
    prepared: &PreparedSwap<'_>,
    mut probe: impl FnMut(&Path) -> Option<String>,
) -> io::Result<BTreeMap<&'static str, String>> {
    prepared
        .members()
        .map(|(staged, path)| {
            let member = staged.member;
            require_regular_stage(path).map_err(|cause| {
                io::Error::new(
                    cause.kind(),
                    format!("{member} version probe refused: {cause}"),
                )
            })?;
            let version = probe(path)
                .ok_or_else(|| io::Error::other(format!("{member} did not report a version")))?;
            Ok((member, version))
        })
        .collect()
}

fn write_member_metadata(
    bin_dir: &Path,
    member: &str,
    version: &str,
    metadata: &WorkspaceMetadata<'_>,
) -> io::Result<()> {
    let sidecar = json!({
        "install_method": metadata.install_method,
        "install_source_url": null,
        "installed_at": installed_at(),
        "installed_version": version,
        "target": metadata.target,
    });
    write_stamp(
        bin_dir,
        &format!(".{member}-version"),
        format!("{version}\n").as_bytes(),
    )?;
    write_json_stamp(
        bin_dir,
        &format!(".{member}-install.json"),
        &sidecar,
        Style {
            sort_keys: true,
            ..PYTHON
        },
    )
}

fn installed_at() -> String {
    let now = OffsetDateTime::now_utc();
    let (hour, minute, second, micros) = now.to_hms_micro();
    let mut stamp = format!("{}T{hour:02}:{minute:02}:{second:02}", now.date());
    if micros != 0 {
        stamp.push_str(&format!(".{micros:06}"));
    }
    stamp.push_str("+00:00");
    stamp
}

fn write_schema_stamp(bin_dir: &Path, identity: &Identity) -> io::Result<()> {
    write_json_stamp(bin_dir, IDENTITY_STAMP_NAME, &json!(identity), CANONICAL)
}

fn write_json_stamp(bin_dir: &Path, name: &str, value: &Value, style: Style) -> io::Result<()> {
    let mut text = dumps(&Json::from(value), style)
        .map_err(|cause| io::Error::other(format!("could not serialize {name}: {cause:?}")))?;
    text.push('\n');
    write_stamp(bin_dir, name, text.as_bytes())
}

pub(super) fn write_stamp(bin_dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    durable_replace(&bin_dir.join(name), bytes, 0o644)
        .map_err(|cause| io::Error::new(cause.kind(), format!("could not write {name}: {cause}")))
}

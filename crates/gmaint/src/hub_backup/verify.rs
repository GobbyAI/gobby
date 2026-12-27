//! Backup verification against disposable datastores.

mod containers;
mod postgres;
mod qdrant;
mod stores;

use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::{
    integrity::{hex_digest, open_exclusive_binary, open_regular_binary},
    manifest::{ArtifactRecord, HubBackupManifest, VerificationState},
};
use crate::services::docker_guard::Docker;

pub struct VerifyContext<'a> {
    pub docker: &'a Docker,
    pub environment: &'a ProviderEnvironment,
    pub root: &'a Path,
    pub image: &'a str,
    pub cancel: &'a CancelSignal,
}

pub async fn verify_store(
    context: &VerifyContext<'_>,
    kind: &str,
    manifest: &HubBackupManifest,
) -> io::Result<(VerificationState, Map<String, Value>)> {
    let method = match kind {
        "postgres" => "scratch-pg-restore+roles+rows+schema-counts",
        "falkordb" => "falkordb-scratch-rdb-load+graph-counts",
        "qdrant" => "qdrant-scratch-recover+point-content-digest",
        "volumes" => "tar-extract+source-content-inventory",
        _ => return Err(invalid("unknown scratch verification store")),
    };
    let details = &manifest
        .stores
        .get(kind)
        .ok_or_else(|| invalid("scratch verification store is absent from manifest"))?
        .details;
    let root = context.root.to_owned();
    let stage_kind = kind.to_owned();
    let records = manifest.artifacts.clone();
    let cancel = context.cancel.clone();
    let artifacts =
        tokio::task::spawn_blocking(move || stage_artifacts(&root, &stage_kind, &records, &cancel))
            .await
            .map_err(|_| io::Error::other("could not stage scratch verification artifacts"))??;
    check_cancel(context.cancel)?;
    let proof = match kind {
        "postgres" => {
            postgres::verify(context, &artifacts, details, &manifest.row_count_probes).await?
        }
        "falkordb" => stores::falkor(context, &artifacts, details).await?,
        "qdrant" => qdrant::verify(context, &artifacts, details).await?,
        _ => {
            let details = details.clone();
            let cancel = context.cancel.clone();
            tokio::task::spawn_blocking(move || stores::volumes(&artifacts, &details, &cancel))
                .await
                .map_err(|_| io::Error::other("could not verify scratch volume archive"))??
        }
    };
    check_cancel(context.cancel)?;
    Ok((
        VerificationState {
            verified: true,
            method: Some(method.into()),
            timestamp: Some(chrono::Utc::now().to_rfc3339()),
        },
        proof,
    ))
}

fn field<'a>(details: &'a Map<String, Value>, name: &str) -> io::Result<&'a Value> {
    details
        .get(name)
        .ok_or_else(|| invalid(format!("scratch verification inventory lacks {name}")))
}

struct StagedArtifacts {
    directory: tempfile::TempDir,
    paths: BTreeMap<String, PathBuf>,
}

impl StagedArtifacts {
    fn get(&self, path: &str) -> io::Result<&Path> {
        self.paths
            .get(path)
            .map(PathBuf::as_path)
            .ok_or_else(|| invalid("required scratch artifact is missing"))
    }
}

fn stage_artifacts(
    root: &Path,
    kind: &str,
    records: &[ArtifactRecord],
    cancel: &CancelSignal,
) -> io::Result<StagedArtifacts> {
    let directory = private_directory(&std::env::temp_dir().canonicalize()?)?;
    let mut paths = BTreeMap::new();
    for record in records {
        let path = Path::new(&record.path);
        if !path.starts_with(kind) {
            continue;
        }
        if path.components().count() < 2
            || !path
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            || record
                .path
                .split('/')
                .any(|part| matches!(part, "" | "." | ".."))
            || paths.contains_key(&record.path)
        {
            return Err(invalid("unsafe or duplicate scratch artifact path"));
        }
        let copy = directory.path().join(paths.len().to_string());
        copy_verified(&root.join(path), &copy, record, cancel)?;
        paths.insert(record.path.clone(), copy);
    }
    Ok(StagedArtifacts { directory, paths })
}

fn private_directory(parent: &Path) -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("gobby-verify-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir_in(parent)
}

fn copy_verified(
    source: &Path,
    copy: &Path,
    record: &ArtifactRecord,
    cancel: &CancelSignal,
) -> io::Result<()> {
    check_cancel(cancel)?;
    let mut source = open_regular_binary(source)?;
    let mismatch = || invalid("scratch artifact size or digest mismatch");
    if source.metadata()?.len() != record.size_bytes {
        return Err(mismatch());
    }
    let mut copy = open_exclusive_binary(copy)?;
    let mut digest = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = [0; 64 * 1024];
    loop {
        check_cancel(cancel)?;
        let read = source.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        size = size.checked_add(read as u64).ok_or_else(mismatch)?;
        if size > record.size_bytes {
            return Err(mismatch());
        }
        let bytes = &buffer[..read];
        digest.update(bytes);
        copy.write_all(bytes)?;
    }
    if size != record.size_bytes || hex_digest(&digest.finalize()) != record.sha256 {
        return Err(mismatch());
    }
    Ok(())
}

fn check_cancel(cancel: &CancelSignal) -> io::Result<()> {
    if cancel.is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "scratch verification cancelled",
        ));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

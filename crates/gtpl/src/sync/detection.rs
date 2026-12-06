//! Bundled detection-manifest publication.

use std::borrow::Cow;
use std::path::Path;

use gobby_core::postgres_pool::Pool;

use super::detection_schema::Manifest;
use super::revisions::database_error;
use crate::agent_model::python::repr;

/// One candidate from the bundled detection directory scan.
pub struct DetectionFile<'a> {
    pub relative_path: &'a Path,
    pub contents: Result<&'a str, &'a str>,
}

/// Publication counters and candidate errors in scan order.
#[derive(Debug, Default)]
pub struct DetectionSyncReport {
    pub synced: usize,
    pub updated: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

/// Publish a complete scan of the existing bundled detection directory.
pub async fn sync_bundled_detection_manifests(
    pool: &Pool,
    files: &[DetectionFile<'_>],
) -> Result<DetectionSyncReport, String> {
    let mut report = DetectionSyncReport::default();
    let mut candidates: Vec<_> = files
        .iter()
        .filter_map(|file| {
            let relative = file.relative_path.strip_prefix("detection").ok()?;
            let name = relative.file_name()?;
            (name == relative.as_os_str() && name.as_encoded_bytes().ends_with(b".toml"))
                .then_some((relative, file.contents))
        })
        .collect();
    candidates.sort_by_key(|(path, _)| *path);

    let mut present = Vec::with_capacity(candidates.len());
    let mut validated = Vec::with_capacity(candidates.len());
    for (relative, contents) in candidates {
        // An invalid candidate still owns its filename in a complete scan.
        let Some(stem) = relative.file_stem().and_then(|stem| stem.to_str()) else {
            report
                .errors
                .push(format!("{}: filename is not UTF-8", relative.display()));
            continue;
        };
        present.push(stem);
        match bundled_manifest(relative, stem, contents) {
            Ok(candidate) => validated.push(candidate),
            Err(error) => report
                .errors
                .push(format!("{}: {error}", relative.display())),
        }
    }

    let mut client = pool.get().await.map_err(|error| error.to_string())?;
    let transaction = client
        .transaction()
        .await
        .map_err(|error| database_error(&error))?;
    // Make each complete scan atomic with other registry writes. Readers can
    // continue to see the previous committed inventory while the scan runs.
    transaction
        .batch_execute("LOCK TABLE detection_manifests IN SHARE ROW EXCLUSIVE MODE")
        .await
        .map_err(|error| database_error(&error))?;
    for (manifest, content) in validated {
        let existing = transaction
            .query_opt(
                "SELECT source FROM detection_manifests WHERE provider_id = $1",
                &[&manifest.id],
            )
            .await
            .map_err(|error| database_error(&error))?;
        let Some(existing) = existing else {
            transaction.execute(
                "INSERT INTO detection_manifests (provider_id, version, engine, content, source)
                 VALUES ($1, $2, $3, $4, 'bundled')",
                &[&manifest.id, &manifest.version, &manifest.engine, &content.as_ref()],
            ).await.map_err(|error| database_error(&error))?;
            report.synced += 1;
            continue;
        };
        // Decide ownership before applying database checks to a proposed row.
        if existing.get::<_, &str>(0) == "user" {
            report.skipped += 1;
            continue;
        }
        let updated = transaction
            .execute(
                "UPDATE detection_manifests SET version = $2, engine = $3, content = $4,
                 updated_at = CURRENT_TIMESTAMP
             WHERE provider_id = $1 AND source = 'bundled'
               AND (version, engine, content) IS DISTINCT FROM ($2, $3, $4)",
                &[
                    &manifest.id,
                    &manifest.version,
                    &manifest.engine,
                    &content.as_ref(),
                ],
            )
            .await
            .map_err(|error| database_error(&error))?;
        if updated > 0 {
            report.updated += 1;
        } else {
            report.skipped += 1;
        }
    }
    transaction
        .execute(
            "DELETE FROM detection_manifests
         WHERE source = 'bundled' AND NOT (provider_id = ANY($1::text[]))",
            &[&present],
        )
        .await
        .map_err(|error| database_error(&error))?;
    transaction
        .commit()
        .await
        .map_err(|error| database_error(&error))?;
    Ok(report)
}

fn bundled_manifest<'a>(
    relative: &Path,
    stem: &str,
    contents: Result<&'a str, &str>,
) -> Result<(Manifest, Cow<'a, str>), String> {
    let contents = contents.map_err(str::to_owned)?;
    let content = if contents.contains('\r') {
        Cow::Owned(contents.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(contents)
    };
    let manifest = Manifest::parse(&content)?;
    if manifest.id != stem {
        return Err(format!(
            "manifest id {} does not match filename {}",
            repr(&manifest.id),
            repr(&relative.to_string_lossy())
        ));
    }
    Ok((manifest, content))
}

/// Validate and save a user-owned manifest, returning its provider ID.
pub async fn save_user_detection_manifest(pool: &Pool, contents: &str) -> Result<String, String> {
    let manifest = Manifest::parse(contents)?;
    let client = pool.get().await.map_err(|error| error.to_string())?;
    client
        .execute(
            "INSERT INTO detection_manifests (provider_id, version, engine, content, source)
         VALUES ($1, $2, $3, $4, 'user') ON CONFLICT (provider_id) DO UPDATE SET
             version = EXCLUDED.version, engine = EXCLUDED.engine, content = EXCLUDED.content,
             source = EXCLUDED.source, updated_at = CURRENT_TIMESTAMP",
            &[&manifest.id, &manifest.version, &manifest.engine, &contents],
        )
        .await
        .map_err(|error| database_error(&error))?;
    Ok(manifest.id)
}

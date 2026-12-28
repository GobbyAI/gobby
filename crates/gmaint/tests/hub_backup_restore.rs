//! Restoring a hub backup.

use std::{fs, io::Write, path::Path};

use chrono::{DateTime, TimeDelta, Utc};
use gobby_maintenance::hub_backup::{
    integrity::{file_digest, open_exclusive_binary},
    manifest::{
        ArtifactRecord, DEFAULT_MAX_AGE, HubBackupManifest, MANIFEST_FORMAT, MANIFEST_NAME,
        MANIFEST_VERSION, STORE_KEYS, SourceIdentity, StoreRecord, VerificationState,
        check_manifest_gate, load_manifest, write_manifest,
    },
};

fn written_manifest(root: &Path, now: DateTime<Utc>) -> std::io::Result<HubBackupManifest> {
    let artifact = root.join("fixture.txt");
    open_exclusive_binary(&artifact)?.write_all(b"fixture")?;
    let (sha256, size_bytes) = file_digest(&artifact)?;
    let verified = VerificationState {
        verified: true,
        method: Some("fixture".into()),
        timestamp: Some(now.to_rfc3339()),
    };
    let manifest = HubBackupManifest {
        manifest_format: MANIFEST_FORMAT.into(),
        manifest_version: MANIFEST_VERSION,
        created_at: now.to_rfc3339(),
        gobby_version: "0.9.0".into(),
        source_identity: SourceIdentity {
            pg_system_identifier: "987654321".into(),
            database_name: "fixture".into(),
            database_oid: 16_384,
        },
        backup_starting_head: 7,
        row_count_probes: Default::default(),
        artifacts: vec![ArtifactRecord {
            name: "fixture".into(),
            path: "fixture.txt".into(),
            sha256,
            size_bytes,
        }],
        stores: STORE_KEYS
            .into_iter()
            .map(|name| {
                (
                    name.into(),
                    StoreRecord {
                        archive_verified: verified.clone(),
                        restore_verified: verified.clone(),
                        details: Default::default(),
                    },
                )
            })
            .collect(),
        epoch_id: None,
    };
    let path = root.join(MANIFEST_NAME);
    write_manifest(&manifest, &path)?;
    load_manifest(&path)
}

#[test]
fn the_manifest_gate_names_each_refusal() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let now = "2026-12-28T00:00:00Z".parse::<DateTime<Utc>>()?;
    let manifest = written_manifest(&root, now)?;
    let gate = |candidate: &HubBackupManifest, source: &SourceIdentity| {
        check_manifest_gate(candidate, &root, source, now, DEFAULT_MAX_AGE)
    };
    let source = &manifest.source_identity;
    let sound = gate(&manifest, source);
    assert!(
        sound.ok,
        "fixture is not a verified backup: {:?}",
        sound.reasons
    );

    let mut old = manifest.clone();
    old.created_at = (now - DEFAULT_MAX_AGE - TimeDelta::seconds(1)).to_rfc3339();
    let decision = gate(&old, source);
    assert!(
        !decision.ok
            && decision
                .reasons
                .iter()
                .any(|reason| reason.contains("maximum age"))
    );

    let mut other = source.clone();
    other.database_oid += 1;
    let decision = gate(&manifest, &other);
    assert!(
        !decision.ok
            && decision
                .reasons
                .iter()
                .any(|reason| reason.contains("identity"))
    );

    let mut unverified = manifest.clone();
    unverified
        .stores
        .get_mut("qdrant")
        .unwrap()
        .restore_verified
        .verified = false;
    let decision = gate(&unverified, source);
    assert!(
        !decision.ok
            && decision
                .reasons
                .iter()
                .any(|reason| reason.contains("qdrant"))
    );

    let mut future = manifest.clone();
    future.created_at = (now + TimeDelta::seconds(300)).to_rfc3339();
    assert!(
        gate(&future, source).ok,
        "exactly 300 seconds ahead is allowed"
    );
    future.created_at = (now + TimeDelta::seconds(301)).to_rfc3339();
    let over_limit = gate(&future, source);

    fs::write(root.join("fixture.txt"), b"changed")?;
    let decision = gate(&manifest, source);
    assert!(
        !decision.ok
            && decision
                .reasons
                .iter()
                .any(|reason| reason.contains("fixture.txt"))
    );
    assert!(
        !over_limit.ok
            && over_limit
                .reasons
                .iter()
                .any(|reason| reason.contains("future")),
        "a backup dated more than 300 seconds ahead must name the future timestamp refusal"
    );
    Ok(())
}

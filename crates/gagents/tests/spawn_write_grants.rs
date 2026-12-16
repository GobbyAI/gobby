use std::{cell::Cell, future::ready};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use gobby_agents::spawn_write_grants::{
    WriteGrantRequest, WriteGrantRun, WriteGrantSession, resolve_write_grant,
};
use serde_json::json;
use uuid::Uuid;

const LOCAL: Uuid = Uuid::from_u128(10);
const REMOTE: Uuid = Uuid::from_u128(11);
const SESSION: Uuid = Uuid::from_u128(20);
const PARENT: Uuid = Uuid::from_u128(21);
const RUN: Uuid = Uuid::from_u128(30);

fn request(paths: &[String]) -> WriteGrantRequest<'_> {
    WriteGrantRequest {
        paths,
        reason: Some("  update project files  "),
        local_machine_id: LOCAL,
        launch_machine_id: LOCAL,
        asserted_at: DateTime::<Utc>::UNIX_EPOCH,
    }
}

fn root_session() -> WriteGrantSession<'static> {
    WriteGrantSession {
        id: SESSION,
        machine_id: LOCAL,
        parent_session_id: None,
        agent_run_id: None,
        run: None,
    }
}

fn identity(paths: Vec<String>) -> std::future::Ready<Result<Vec<String>, String>> {
    ready(Ok(paths))
}

#[tokio::test]
async fn root_local_grant_records_requested_and_deduplicated_canonical_roots() -> Result<()> {
    let paths = [
        "/link/work".into(),
        "/safe/work".into(),
        "/safe/other".into(),
    ];
    let grant = resolve_write_grant(request(&paths), Some(&root_session()), |roots| {
        ready(Ok(roots
            .into_iter()
            .map(|path| path.replace("/link/", "/safe/"))
            .collect()))
    })
    .await;
    assert_eq!(
        grant,
        Ok(Some(json!({
            "requested_roots": ["/link/work", "/safe/work", "/safe/other"],
            "canonical_roots": ["/safe/work", "/safe/other"],
            "reason": "update project files",
            "asserting_session_id": SESSION,
            "parent_run_id": null,
            "asserted_at": "1970-01-01T00:00:00+00:00",
        })))
    );
    Ok(())
}

#[tokio::test]
async fn managed_grant_narrows_current_canonical_parent_roots() -> Result<()> {
    let metadata = json!({"external_write_grant": {
        "requested_roots": ["/link/work"],
        "canonical_roots": ["/safe/work"],
        "reason": "parent work"
    }});
    let session = WriteGrantSession {
        parent_session_id: Some(PARENT),
        agent_run_id: Some(RUN),
        run: Some(WriteGrantRun {
            id: RUN,
            machine_id: LOCAL,
            child_session_id: Some(SESSION),
            resume_metadata: Some(&metadata),
        }),
        ..root_session()
    };
    let narrow = ["/safe/work/child".into()];
    let canonical = |roots: Vec<String>| {
        ready(Ok(roots
            .into_iter()
            .map(|path| path.replace("/link/", "/safe/"))
            .collect()))
    };
    let grant = resolve_write_grant(request(&narrow), Some(&session), canonical)
        .await
        .map_err(anyhow::Error::msg)?;
    let grant = grant.context("expected a narrowed write grant")?;
    assert_eq!(grant["parent_run_id"], json!(RUN));
    assert_eq!(grant["canonical_roots"], json!(["/safe/work/child"]));

    let sibling = ["/safe/work-next".into()];
    assert!(
        resolve_write_grant(request(&sibling), Some(&session), canonical)
            .await
            .is_err()
    );
    assert!(
        resolve_write_grant(request(&narrow), Some(&session), identity)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn remote_grant_requires_root_assertion_and_defers_canonicalization() {
    let paths = ["/remote-only/work".into()];
    let remote = || WriteGrantRequest {
        launch_machine_id: REMOTE,
        ..request(&paths)
    };
    let refuse_local_validation = |_| ready(Err("remote request reached local validator".into()));
    let grant = resolve_write_grant(remote(), Some(&root_session()), refuse_local_validation).await;
    assert_eq!(
        grant,
        Ok(Some(json!({
            "machine_id": REMOTE,
            "requested_roots": ["/remote-only/work"],
            "reason": "update project files",
            "asserting_session_id": SESSION,
            "parent_run_id": null,
            "asserted_at": "1970-01-01T00:00:00+00:00",
        })))
    );
    let managed = WriteGrantSession {
        parent_session_id: Some(PARENT),
        ..root_session()
    };
    assert!(
        resolve_write_grant(remote(), Some(&managed), identity)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn local_grant_requires_matching_session_and_managed_run_provenance() {
    let paths = ["/safe/work".into()];
    let validator_calls = Cell::new(0);
    let record_validation = |roots| {
        validator_calls.set(validator_calls.get() + 1);
        identity(roots)
    };
    let unbound = resolve_write_grant(request(&paths), None, record_validation).await;
    assert!(unbound.is_err());
    let other_machine = WriteGrantSession {
        machine_id: REMOTE,
        ..root_session()
    };
    assert!(
        resolve_write_grant(request(&paths), Some(&other_machine), record_validation)
            .await
            .is_err()
    );
    let missing_run = WriteGrantSession {
        agent_run_id: Some(RUN),
        ..root_session()
    };
    assert!(
        resolve_write_grant(request(&paths), Some(&missing_run), record_validation)
            .await
            .is_err()
    );
    let mismatched_run = WriteGrantSession {
        run: Some(WriteGrantRun {
            id: RUN,
            machine_id: LOCAL,
            child_session_id: Some(PARENT),
            resume_metadata: None,
        }),
        ..missing_run
    };
    assert!(
        resolve_write_grant(request(&paths), Some(&mismatched_run), record_validation)
            .await
            .is_err()
    );
    let remote_run = WriteGrantSession {
        run: Some(WriteGrantRun {
            id: RUN,
            machine_id: REMOTE,
            child_session_id: Some(SESSION),
            resume_metadata: None,
        }),
        ..missing_run
    };
    assert!(
        resolve_write_grant(request(&paths), Some(&remote_run), record_validation)
            .await
            .is_err()
    );
    let no_inherited_grant = WriteGrantSession {
        run: Some(WriteGrantRun {
            id: RUN,
            machine_id: LOCAL,
            child_session_id: Some(SESSION),
            resume_metadata: None,
        }),
        ..remote_run
    };
    assert!(
        resolve_write_grant(
            request(&paths),
            Some(&no_inherited_grant),
            record_validation
        )
        .await
        .is_err()
    );
    assert_eq!(
        resolve_write_grant(request(&[]), None, record_validation).await,
        Ok(None)
    );
    assert_eq!(validator_calls.get(), 0);
}

#[tokio::test]
async fn nonempty_grant_needs_absolute_paths_reason_and_sandbox_approval() {
    let paths = ["/protected".into()];
    let protected = resolve_write_grant(request(&paths), Some(&root_session()), |_| {
        ready(Err(
            "External write root overlaps a protected root: /protected".into(),
        ))
    })
    .await;
    assert_eq!(
        protected,
        Err("External write root overlaps a protected root: /protected".into())
    );
    let no_reason = WriteGrantRequest {
        reason: Some("  "),
        ..request(&paths)
    };
    assert!(
        resolve_write_grant(no_reason, Some(&root_session()), identity)
            .await
            .is_err()
    );
    let relative = ["relative/work".into()];
    assert!(
        resolve_write_grant(request(&relative), Some(&root_session()), identity)
            .await
            .is_err()
    );
}

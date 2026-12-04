#![cfg(unix)]
#![allow(dead_code)]

mod support;
use support::TestDb;
#[path = "support/http.rs"]
mod http;

use anyhow::{Context, Result};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, request::Parts};
use gobby_cron::http_output::{CaptureState, serve_output};
use gobby_cron::output_files::OutputFiles;
use uuid::Uuid;

const DEFAULT_BYTES: usize = 65_536;
const MAX_BYTES: usize = 1_048_576;

fn read(run: Uuid, range: Option<&str>, query: &str) -> Result<Parts> {
    let mut request = Request::get(format!("/api/cron/runs/{run}/output{query}"));
    if let Some(range) = range {
        request = request.header("range", range);
    }
    Ok(request.body(Body::empty())?.into_parts().0)
}

fn run_id(case: &http::Case) -> Result<Uuid> {
    Ok(case.fixture["response"]["body"]["run"]["id"]
        .as_str()
        .context("recorded run ID")?
        .parse()?)
}

#[tokio::test]
async fn raw_output_is_complete_and_bounded() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = http::Case::http("run_get_existing")?;
    case.seed(&db).await?;
    let run = run_id(&case)?;
    let home = http::trusted_files_home()?;
    let files = OutputFiles::hold(home.path())?;
    let source = [b'a', 0xff, b'\n', 0x00].repeat(MAX_BYTES / 4 + DEFAULT_BYTES / 4 + 1);
    let captured = files.capture(run, source.as_slice())?;
    assert!(captured.facts.truncated);
    let request = read(run, None, "")?;
    let response = serve_output(&db.client, case.project, run, &request, &files, || {
        CaptureState::Ready(&captured.facts)
    })
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-type"],
        "application/octet-stream"
    );
    assert_eq!(response.headers()["accept-ranges"], "bytes");
    assert_eq!(
        response.headers()["x-output-bytes-seen"],
        source.len().to_string()
    );
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    let first = to_bytes(response.into_body(), DEFAULT_BYTES).await?;
    assert_eq!(first.as_ref(), &source[..DEFAULT_BYTES]);
    let mut reconstructed = first.to_vec();
    while reconstructed.len() < source.len() {
        let start = reconstructed.len();
        let end = (start + MAX_BYTES).min(source.len()) - 1;
        let request = read(run, Some(&format!("bytes={start}-{end}")), "")?;
        let response = serve_output(&db.client, case.project, run, &request, &files, || {
            CaptureState::Ready(&captured.facts)
        })
        .await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers()["content-range"],
            format!("bytes {start}-{end}/{}", source.len())
        );
        let bytes = to_bytes(response.into_body(), MAX_BYTES).await?;
        assert_eq!(bytes.len(), end - start + 1);
        reconstructed.extend_from_slice(&bytes);
    }
    assert_eq!(reconstructed, source);
    Ok(())
}

#[tokio::test]
async fn range_and_capture_states_are_explicit() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = http::Case::http("run_get_existing")?;
    case.seed(&db).await?;
    let run = run_id(&case)?;
    let home = http::trusted_files_home()?;
    let files = OutputFiles::hold(home.path())?;
    let captured = files.capture(run, b"abcde".as_slice())?;
    for (range, query, status, content_range, expected) in [
        (
            Some("bytes=1-2"),
            "",
            StatusCode::PARTIAL_CONTENT,
            "bytes 1-2/5",
            &b"bc"[..],
        ),
        (
            Some("bytes=3-"),
            "",
            StatusCode::PARTIAL_CONTENT,
            "bytes 3-4/5",
            &b"de"[..],
        ),
        (
            Some("bytes=-2"),
            "",
            StatusCode::PARTIAL_CONTENT,
            "bytes 3-4/5",
            &b"de"[..],
        ),
        (
            Some("bytes=4-8"),
            "",
            StatusCode::PARTIAL_CONTENT,
            "bytes 4-4/5",
            &b"e"[..],
        ),
        (
            Some("bytes=5-"),
            "",
            StatusCode::RANGE_NOT_SATISFIABLE,
            "bytes */5",
            &b""[..],
        ),
        (
            Some("bytes=0-1048576"),
            "",
            StatusCode::BAD_REQUEST,
            "",
            &b""[..],
        ),
        (
            Some("bytes=0-0,2-2"),
            "",
            StatusCode::BAD_REQUEST,
            "",
            &b""[..],
        ),
        (
            Some("bytes=invalid"),
            "",
            StatusCode::BAD_REQUEST,
            "",
            &b""[..],
        ),
        (None, "?offset=1", StatusCode::BAD_REQUEST, "", &b""[..]),
        (None, "?limit=1", StatusCode::BAD_REQUEST, "", &b""[..]),
        (None, "?%6fffset=1", StatusCode::BAD_REQUEST, "", &b""[..]),
    ] {
        let request = read(run, range, query)?;
        let response = serve_output(&db.client, case.project, run, &request, &files, || {
            CaptureState::Ready(&captured.facts)
        })
        .await;
        assert_eq!(response.status(), status, "{range:?} {query}");
        if !content_range.is_empty() {
            assert_eq!(response.headers()["content-range"], content_range);
        }
        if status == StatusCode::PARTIAL_CONTENT {
            assert_eq!(
                to_bytes(response.into_body(), MAX_BYTES).await?.as_ref(),
                expected
            );
        }
    }
    let request = read(run, None, "")?;
    for (capture, status) in [
        (CaptureState::Active, StatusCode::CONFLICT),
        (CaptureState::Missing, StatusCode::NOT_FOUND),
        (CaptureState::Failed, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let response =
            serve_output(&db.client, case.project, run, &request, &files, || capture).await;
        assert_eq!(response.status(), status);
    }
    let empty_home = http::trusted_files_home()?;
    let empty_files = OutputFiles::hold(empty_home.path())?;
    let empty = empty_files.capture(run, b"".as_slice())?;
    let response = serve_output(
        &db.client,
        case.project,
        run,
        &request,
        &empty_files,
        || CaptureState::Ready(&empty.facts),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        to_bytes(response.into_body(), DEFAULT_BYTES)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn raw_output_authority_and_descriptor_are_bounded() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = http::Case::http("run_get_existing")?;
    case.seed(&db).await?;
    let run = run_id(&case)?;
    let home = http::trusted_files_home()?;
    let files = OutputFiles::hold(home.path())?;
    let request = read(run, None, "")?;
    let denied = serve_output(&db.client, db.other_project, run, &request, &files, || {
        panic!("foreign project must not resolve capture metadata")
    })
    .await;
    assert_eq!(denied.status(), StatusCode::NOT_FOUND);

    let captured = files.capture(run, b"admitted bytes".as_slice())?;
    let mut foreign = files.capture(Uuid::new_v4(), b"foreign bytes".as_slice())?;
    let denied = serve_output(&db.client, case.project, run, &request, &files, || {
        CaptureState::Ready(&foreign.facts)
    })
    .await;
    assert_eq!(denied.status(), StatusCode::SERVICE_UNAVAILABLE);
    foreign
        .facts
        .reference
        .clone_from(&captured.facts.reference);
    let denied = serve_output(&db.client, case.project, run, &request, &files, || {
        CaptureState::Ready(&foreign.facts)
    })
    .await;
    assert_eq!(denied.status(), StatusCode::SERVICE_UNAVAILABLE);

    let response = serve_output(&db.client, case.project, run, &request, &files, || {
        CaptureState::Ready(&captured.facts)
    })
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let admitted = home.path().join(cap_path(&captured.facts.reference)?);
    std::fs::rename(&admitted, admitted.with_extension("old"))?;
    let outside = home.path().join("foreign");
    std::fs::write(&outside, b"replacement bytes")?;
    std::os::unix::fs::symlink(&outside, &admitted)?;
    assert_eq!(
        to_bytes(response.into_body(), DEFAULT_BYTES)
            .await?
            .as_ref(),
        b"admitted bytes"
    );
    let refused = serve_output(&db.client, case.project, run, &request, &files, || {
        CaptureState::Ready(&captured.facts)
    })
    .await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);

    let root = home.path().join("live");
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(&root)?;
    let held = OutputFiles::hold(&root)?;
    let captured = held.capture(run, b"held ancestor".as_slice())?;
    let response = serve_output(&db.client, case.project, run, &request, &held, || {
        CaptureState::Ready(&captured.facts)
    })
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let moved = home.path().join("moved");
    std::fs::rename(&root, &moved)?;
    std::os::unix::fs::symlink(&moved, &root)?;
    assert_eq!(
        to_bytes(response.into_body(), DEFAULT_BYTES)
            .await?
            .as_ref(),
        b"held ancestor"
    );
    let refused = serve_output(&db.client, case.project, run, &request, &held, || {
        CaptureState::Ready(&captured.facts)
    })
    .await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    Ok(())
}

fn cap_path(reference: &str) -> Result<&std::path::Path> {
    let candidate = std::path::Path::new(reference);
    anyhow::ensure!(candidate.starts_with("cron"));
    Ok(candidate)
}

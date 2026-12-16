use gobby_voice::stt::artifact::{ArtifactRequest, admit_metadata_redirect};
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, HeaderValue, LOCATION};

const REVISION: &str = "fb5ed9369c26eaf08392504d8446da431e0fffb9";
const ETAG: &str = "\"60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe\"";
const BYTE_URL: &str = "https://us.aws.cdn.hf.co/model?token=synthetic%2Bvalue";

fn pinned_base_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-repo-commit", HeaderValue::from_static(REVISION));
    headers.insert("x-linked-etag", HeaderValue::from_static(ETAG));
    headers.insert(LOCATION, HeaderValue::from_static(BYTE_URL));
    headers
}

#[test]
fn admits_pinned_identity_and_preserves_locator() {
    let url = admit_metadata_redirect(
        ArtifactRequest::Model("base"),
        StatusCode::FOUND,
        &pinned_base_headers(),
    )
    .expect("pinned metadata redirect");
    assert_eq!(url.as_str(), BYTE_URL);
}

#[test]
fn refuses_missing_mismatched_or_ambiguous_identity() {
    for (name, wrong) in [
        ("x-repo-commit", "e5614ed76a5dd4b03fad5068c89efcd2617a9d1e"),
        ("x-linked-etag", "\"wrong-digest\""),
    ] {
        let mut headers = pinned_base_headers();
        headers.append(name, HeaderValue::from_static(wrong));
        let admit = |headers: &HeaderMap| {
            admit_metadata_redirect(ArtifactRequest::Model("base"), StatusCode::FOUND, headers)
        };
        assert!(admit(&headers).is_none(), "ambiguous {name}");
        headers.insert(name, HeaderValue::from_static(wrong));
        assert!(admit(&headers).is_none(), "mismatched {name}");
        headers.remove(name);
        assert!(admit(&headers).is_none(), "missing {name}");
    }
    assert!(
        admit_metadata_redirect(
            ArtifactRequest::Model("../base"),
            StatusCode::FOUND,
            &pinned_base_headers(),
        )
        .is_none()
    );
}

#[test]
fn refuses_invalid_status_and_unapproved_or_ambiguous_location() {
    let admit = |status, headers: &HeaderMap| {
        admit_metadata_redirect(ArtifactRequest::Model("base"), status, headers)
    };
    let mut headers = pinned_base_headers();
    for status in [StatusCode::OK, StatusCode::NOT_MODIFIED] {
        assert!(admit(status, &headers).is_none());
    }
    headers.append(LOCATION, HeaderValue::from_static(BYTE_URL));
    assert!(admit(StatusCode::FOUND, &headers).is_none());
    for location in ["/relative", "https://elsewhere.example/model"] {
        headers.insert(LOCATION, HeaderValue::from_static(location));
        assert!(admit(StatusCode::FOUND, &headers).is_none());
    }
    headers.remove(LOCATION);
    assert!(admit(StatusCode::FOUND, &headers).is_none());
}

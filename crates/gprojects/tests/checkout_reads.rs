//! Checkout read contracts at the Projects route-family boundary.

use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, Response, StatusCode, header};
use gobby_core::admission::{Caller, ObjectScope};
use gobby_core::domain_error::{DomainError, DomainErrorClass, http};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::RouteFamily;
use gobby_projects::ProjectsFamily;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::attachment_upload::{
    Fixture, MACHINE, PROJECT, configured_limits, confined_caller, database, json_response, request,
};

const TREE: &str = "/api/files/tree";
const READ: &str = "/api/files/read";
const IMAGE: &str = "/api/files/image";
const REMOTE_MACHINE: &str = "49220000-0000-4000-8000-000000000001";
pub(super) const REMOTE_PROJECT: &str = "49220000-0000-4000-8000-000000000002";
const UNKNOWN_PROJECT: &str = "49220000-0000-4000-8000-000000000003";
const SVG: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>void 0</script></svg>\n";

pub(super) struct Checkout {
    pub(super) family: ProjectsFamily,
    pool: Arc<Pool>,
    pub(super) local: PathBuf,
    foreign: PathBuf,
    _home: Fixture,
    _root: TempDir,
    _database: RunDatabase,
}

impl Checkout {
    pub(super) async fn new() -> Option<Self> {
        let (database, pool) = database().await?;
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let local = base.join("local");
        let foreign = base.join("foreign");
        fs::create_dir(&local).unwrap();
        fs::create_dir(&foreign).unwrap();
        let db = pool.get().await.unwrap();
        db.batch_execute(&format!(
            "INSERT INTO machines (id, owner_user_id) VALUES ('{REMOTE_MACHINE}', '{MACHINE}');
             INSERT INTO projects (id, name) VALUES ('{REMOTE_PROJECT}', 'Foreign checkout');"
        ))
        .await
        .unwrap();
        db.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES
             ($1::text::uuid, $2::text::uuid, $3), ($4::text::uuid, $5::text::uuid, $6)",
            &[
                &MACHINE,
                &PROJECT,
                &local.to_str().unwrap(),
                &REMOTE_MACHINE,
                &REMOTE_PROJECT,
                &foreign.to_str().unwrap(),
            ],
        )
        .await
        .unwrap();
        drop(db);
        let home = Fixture::new();
        let family = home
            .start(None, configured_limits(), Some(pool.clone()))
            .await;
        Some(Self {
            family,
            pool,
            local,
            foreign,
            _home: home,
            _root: root,
            _database: database,
        })
    }

    pub(super) async fn json(&self, uri: &str) -> (StatusCode, Value) {
        json_response(serve(&self.family, get(uri, Caller::BreakGlass)).await).await
    }
}

pub(super) fn get(uri: &str, caller: Caller) -> Request<Body> {
    request(Method::GET, uri, Body::empty(), caller)
}

pub(super) async fn serve(family: &ProjectsFamily, request: Request<Body>) -> Response<Body> {
    let routes: &dyn RouteFamily<()> = family;
    let path = request.uri().path();
    assert!(
        routes
            .route_claims()
            .iter()
            .any(|claim| claim.matches(request.method(), path, false)),
        "native Projects must claim {path}"
    );
    let peer = SocketAddr::from(([127, 0, 0, 1], 0));
    routes
        .serve_claim(&(), peer, request)
        .await
        .expect_err("Projects must answer its claimed checkout request")
}

pub(super) fn git(root: &Path, args: &[&str]) {
    let result = Command::new("git")
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "git {args:?}: {:?}", result.stderr);
}

fn file_entry(name: &str, size: usize, extension: &str) -> Value {
    json!({"name": name, "path": name, "is_dir": false, "size": size, "extension": extension})
}

#[tokio::test]
async fn tree_matches_python() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    let uri = format!("{TREE}?project_id={PROJECT}");
    fs::create_dir(checkout.local.join("docs")).unwrap();
    fs::write(checkout.local.join("docs/guide.md"), b"guide").unwrap();
    fs::write(checkout.local.join("README.md"), b"readme example").unwrap();
    let docs = json!({"name": "docs", "path": "docs", "is_dir": true});
    let readme = file_entry("README.md", 14, ".md");
    assert_eq!(
        checkout.json(&uri).await,
        (StatusCode::OK, json!([docs, readme]))
    );

    git(&checkout.local, &["init", "--quiet", "--template="]);
    let special = [
        "line\nbreak.txt",
        "quote\"name.txt",
        "slash\\name.txt",
        "tab\tname.txt",
        "Ω.txt",
    ];
    for name in special {
        fs::write(checkout.local.join(name), b"x").unwrap();
    }
    fs::write(checkout.local.join("ignored.txt"), b"hidden").unwrap();
    fs::write(checkout.local.join(".gitignore"), b"ignored.txt\n").unwrap();
    symlink("README.md", checkout.local.join("inside-link.txt")).unwrap();
    git(&checkout.local, &["add", "--", special[0]]);
    assert_eq!(
        checkout.json(&uri).await,
        (
            StatusCode::OK,
            json!([
                docs,
                file_entry(".gitignore", 12, ""),
                file_entry("inside-link.txt", 14, ".txt"),
                file_entry(special[0], 1, ".txt"),
                file_entry(special[1], 1, ".txt"),
                readme,
                file_entry(special[2], 1, ".txt"),
                file_entry(special[3], 1, ".txt"),
                file_entry(special[4], 1, ".txt")
            ])
        )
    );

    // The Linux fixture runs on a filesystem that accepts raw non-UTF-8 names.
    #[cfg(target_os = "linux")]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        fs::write(checkout.local.join(OsStr::from_bytes(b"bad\xff.txt")), b"x").unwrap();
        assert_eq!(
            checkout.json(&uri).await,
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"detail": "Filename is not valid UTF-8"})
            )
        );
    }
}

#[tokio::test]
async fn read_matches_python() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    fs::write(checkout.local.join("README.md"), b"readme example").unwrap();
    fs::write(checkout.local.join("invalid.txt"), b"a\xffb").unwrap();
    fs::write(checkout.local.join("archive.zip"), b"data").unwrap();
    fs::write(checkout.local.join("diagram.svg"), SVG).unwrap();
    let prefix = format!("{READ}?project_id={PROJECT}");
    let cases = [
        (
            "README.md&max_size=0",
            json!({"size": 14, "truncated": true, "binary": false, "image": false,
                "mime_type": "text/markdown", "extension": ".md", "name": "README.md", "content": ""}),
        ),
        (
            "invalid.txt",
            json!({"size": 3, "truncated": false, "binary": false, "image": false,
                "mime_type": "text/plain", "extension": ".txt", "name": "invalid.txt", "content": "a�b"}),
        ),
        (
            "archive.zip&max_size=0",
            json!({"size": 4, "truncated": false, "binary": true, "image": false,
                "mime_type": "application/zip", "extension": ".zip", "name": "archive.zip", "content": null}),
        ),
        (
            "diagram.svg",
            json!({"size": 70, "truncated": false, "binary": true, "image": true,
                "mime_type": "image/svg+xml", "extension": ".svg", "name": "diagram.svg", "content": null}),
        ),
    ];
    for (query, expected) in cases {
        assert_eq!(
            checkout.json(&format!("{prefix}&path={query}")).await,
            (StatusCode::OK, expected)
        );
    }
    assert_eq!(
        checkout
            .json(&format!("{prefix}&path=README.md&max_size=16777217"))
            .await,
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": [{"type": "less_than_equal", "loc": ["query", "max_size"],
                "msg": "Input should be less than or equal to 16777216", "input": "16777217",
                "ctx": {"le": 16777216}}]})
        )
    );
}

#[tokio::test]
async fn image_matches_python() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    fs::write(checkout.local.join("diagram.svg"), SVG).unwrap();
    let uri = format!("{IMAGE}?project_id={PROJECT}&path=diagram.svg");
    let response = serve(&checkout.family, get(&uri, Caller::BreakGlass)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    assert_eq!(headers[header::CONTENT_TYPE], "image/svg+xml");
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
    assert_eq!(headers[header::CONTENT_LENGTH], "70");
    assert_eq!(
        headers[header::CONTENT_SECURITY_POLICY],
        "sandbox; default-src 'none'"
    );
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert!(headers.contains_key(header::LAST_MODIFIED));
    let etag = headers[header::ETAG].clone();
    assert_eq!(
        to_bytes(response.into_body(), SVG.len()).await.unwrap(),
        SVG
    );

    let mut ranged = get(&uri, Caller::BreakGlass);
    ranged
        .headers_mut()
        .insert(header::RANGE, "bytes=0-3".parse().unwrap());
    let response = serve(&checkout.family, ranged).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 0-3/70");
    assert_eq!(response.headers()[header::ETAG], etag);
    assert_eq!(to_bytes(response.into_body(), 4).await.unwrap(), &SVG[..4]);
}

#[tokio::test]
async fn locality_and_paths_are_enforced() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    fs::write(checkout.local.join("inside.txt"), b"local").unwrap();
    fs::write(checkout.foreign.join("secret.txt"), b"foreign").unwrap();
    symlink("inside.txt", checkout.local.join("allowed.txt")).unwrap();
    symlink(&checkout.foreign, checkout.local.join("escape")).unwrap();
    let (status, body) = checkout
        .json(&format!("{READ}?project_id={PROJECT}&path=allowed.txt"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["content"], "local");
    for (route, path) in [
        (TREE, "escape"),
        (READ, "../foreign/secret.txt"),
        (READ, "escape/secret.txt"),
        (IMAGE, "escape/secret.txt"),
    ] {
        assert_eq!(
            checkout
                .json(&format!("{route}?project_id={PROJECT}&path={path}"))
                .await,
            (
                StatusCode::FORBIDDEN,
                json!({"detail": "Path traversal not allowed"})
            )
        );
    }
    let no_checkout = format!("no checkout for machine {MACHINE} project {REMOTE_PROJECT}");
    assert_eq!(
        checkout
            .json(&format!(
                "{READ}?project_id={REMOTE_PROJECT}&path=secret.txt"
            ))
            .await,
        (
            StatusCode::CONFLICT,
            json!({"detail": {"error": "CheckoutNotFoundError", "message": no_checkout}})
        )
    );

    let images = checkout.local.join("images");
    fs::create_dir(&images).unwrap();
    fs::write(images.join("diagram.svg"), SVG).unwrap();
    fs::write(checkout.foreign.join("diagram.svg"), b"foreign replacement").unwrap();
    let uri = format!("{IMAGE}?project_id={PROJECT}&path=images/diagram.svg");
    let response = serve(&checkout.family, get(&uri, Caller::BreakGlass)).await;
    assert_eq!(response.status(), StatusCode::OK);
    fs::rename(&images, checkout.local.join("retired")).unwrap();
    symlink(&checkout.foreign, images).unwrap();
    assert_eq!(
        to_bytes(response.into_body(), SVG.len()).await.unwrap(),
        SVG
    );
    assert_eq!(
        checkout.json(&uri).await,
        (
            StatusCode::FORBIDDEN,
            json!({"detail": "Path traversal not allowed"})
        )
    );
}

#[tokio::test]
async fn safe_error_waiver_keeps_public_refusals() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    let path = checkout.local.join("locked.txt");
    fs::write(&path, b"private diagnostic sentinel").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(
        fs::read(&path).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied,
        "this case requires an unprivileged test process"
    );
    assert_eq!(
        checkout
            .json(&format!("{READ}?project_id={PROJECT}&path=locked.txt"))
            .await,
        http::parts(&DomainError::new(
            DomainErrorClass::Internal,
            "Failed to read file"
        ))
    );
    assert_eq!(
        checkout
            .json(&format!("{READ}?project_id={PROJECT}&path=missing.txt"))
            .await,
        (StatusCode::NOT_FOUND, json!({"detail": "File not found"}))
    );
}

#[tokio::test]
async fn domain_errors_use_shared_adapters() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    fs::write(checkout.local.join("ordinary.txt"), b"text").unwrap();
    for (uri, class, message) in [
        (
            format!("{IMAGE}?project_id={PROJECT}&path=ordinary.txt"),
            DomainErrorClass::Validation,
            "Not an image file".to_owned(),
        ),
        (
            format!("{READ}?project_id={UNKNOWN_PROJECT}&path=ordinary.txt"),
            DomainErrorClass::Missing,
            format!("Project not found: {UNKNOWN_PROJECT}"),
        ),
        (
            format!("{READ}?project_id={PROJECT}&path=../foreign/ordinary.txt"),
            DomainErrorClass::Forbidden,
            "Path traversal not allowed".to_owned(),
        ),
    ] {
        assert_eq!(
            checkout.json(&uri).await,
            http::parts(&DomainError::new(class, message))
        );
    }

    let no_checkout = DomainError::new(
        DomainErrorClass::Conflict,
        format!("no checkout for machine {MACHINE} project {REMOTE_PROJECT}"),
    );
    assert_eq!(
        checkout
            .json(&format!("{TREE}?project_id={REMOTE_PROJECT}"))
            .await,
        http::parts_with(&no_checkout, |err| json!({
            "detail": {"error": "CheckoutNotFoundError", "message": err.message()}
        }))
    );

    let unavailable = Fixture::new();
    let family = unavailable.start(None, configured_limits(), None).await;
    let uri = format!("{READ}?project_id={PROJECT}&path=ordinary.txt");
    assert_eq!(
        json_response(serve(&family, get(&uri, Caller::BreakGlass)).await).await,
        http::parts(&DomainError::new(
            DomainErrorClass::Unavailable,
            "Session manager not available"
        ))
    );
}

/// `src/gobby/storage/project_checkouts.py:299-303` and the sentinel ids it refuses.
#[tokio::test]
async fn sentinel_projects_own_no_checkout() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    let db = checkout.pool.get().await.unwrap();
    for (last, name) in [
        ("000000", "Orphaned"),
        ("000001", "Migrated"),
        ("000002", "Global"),
        ("060887", "Personal"),
    ] {
        let sentinel = format!("00000000-0000-0000-0000-000000{last}");
        db.execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2) ON CONFLICT DO NOTHING",
            &[&sentinel, &name],
        )
        .await
        .unwrap();
        let message = format!("checkout-free sentinel project {sentinel} cannot own a checkout");
        assert_eq!(
            checkout
                .json(&format!("{TREE}?project_id={sentinel}"))
                .await,
            (
                StatusCode::CONFLICT,
                json!({"detail": {"error": "CheckoutSentinelRejectedError", "message": message}})
            )
        );
    }
}

/// `LocalProjectManager.get` reads deleted rows too (`src/gobby/storage/projects.py:393-398`).
#[tokio::test]
async fn a_deleted_project_keeps_its_checkout() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    fs::write(checkout.local.join("kept.txt"), b"kept").unwrap();
    let db = checkout.pool.get().await.unwrap();
    let deleted = db
        .execute(
            "UPDATE projects SET deleted_at = now() WHERE id = $1::text::uuid",
            &[&PROJECT],
        )
        .await
        .unwrap();
    assert_eq!(deleted, 1);
    let (status, body) = checkout
        .json(&format!("{READ}?project_id={PROJECT}&path=kept.txt"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["content"], "kept");
}

#[tokio::test]
async fn confined_checkout_selector_mismatch_refuses() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    fs::write(checkout.local.join("own.txt"), b"permitted").unwrap();
    fs::write(checkout.foreign.join("own.txt"), b"other machine").unwrap();
    let uri = format!("{READ}?project_id={PROJECT}&path=own.txt");
    let (status, body) =
        json_response(serve(&checkout.family, get(&uri, confined_caller())).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["content"], "permitted");

    let family: &dyn RouteFamily<()> = &checkout.family;
    let scope = family
        .browser_scope()
        .expect("Projects declares browser scope");
    for route in [TREE, READ, IMAGE] {
        assert_eq!(
            scope.object_scope(&Method::GET, route),
            Some(ObjectScope::ProjectSelector)
        );
        let uri = format!("{route}?project_id={REMOTE_PROJECT}&path=own.txt");
        let response = serve(&checkout.family, get(&uri, confined_caller())).await;
        assert_eq!(
            json_response(response).await,
            (
                StatusCode::FORBIDDEN,
                json!({"error": "Browser project mismatch"})
            )
        );
    }
}

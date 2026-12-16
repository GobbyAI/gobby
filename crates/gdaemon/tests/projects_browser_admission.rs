//! The Projects family's cookie authority and the route permissions it declares to a
//! class B confined caller.
//!
//! Browser cookies are verified in gdaemon's front door and nowhere else. The source scan
//! pins that the Projects family reads no cookie and verifies none. The permission test
//! pins the scope its `browser_scope` declares on the family's inventory, which must match
//! the routes Python serves to such a caller.

use std::path::{Path, PathBuf};

use axum::http::Method;
use gobby_core::admission::ObjectScope;
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::admission::browser::BROWSER_COOKIE_PREFIX;
use gobby_daemon::front_door::admission::cookie::SESSION_COOKIE;
use gobby_projects::PROJECTS;
use gobby_projects::inventory::{ROUTES, RouteRow};

/// The Projects family's sources, which the scan covers.
const PROJECTS_SOURCES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../gprojects/src");

/// The text a Projects source must not contain. A cookie reader names the cookie header,
/// the `http` constant for it, one of the two cookie names, or a cookie jar or the cookie
/// crate that parses them; a verifier needs the signing primitive or the class A table.
fn forbidden() -> Vec<&'static str> {
    vec![
        "\"cookie\"",
        "\"Cookie\"",
        "COOKIE",
        "CookieJar",
        "cookie::",
        SESSION_COOKIE,
        BROWSER_COOKIE_PREFIX,
        "auth_sessions",
        "hmac",
        "Hmac",
    ]
}

/// The needles `source` contains, in the order of `needles`.
fn scan(source: &str, needles: &[&'static str]) -> Vec<&'static str> {
    needles
        .iter()
        .copied()
        .filter(|needle| source.contains(needle))
        .collect()
}

/// Every `.rs` file under `dir`, recursively.
fn collect_rust_sources(dir: &Path, found: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).expect("the source directory is readable");
    for entry in entries {
        let path = entry.expect("a readable directory entry").path();
        if path.is_dir() {
            collect_rust_sources(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn shared_verifier_is_the_only_cookie_authority() {
    let needles = forbidden();

    // The scanner must flag a reader that uses every forbidden form. An empty scan of the
    // real sources means something only while this holds.
    let reader = format!(
        "let raw = headers.get(\"cookie\");\n\
         let other = headers.get(\"Cookie\");\n\
         let name = header::COOKIE;\n\
         let jar = cookie::CookieJar::new();\n\
         let class_a = \"{SESSION_COOKIE}\";\n\
         let class_b = \"{BROWSER_COOKIE_PREFIX}\";\n\
         let mac = hmac::Hmac::<Sha256>::new(key);\n\
         let row = \"SELECT token_hash FROM auth_sessions\";\n"
    );
    assert_eq!(
        scan(&reader, &needles),
        needles,
        "the scanner flags every forbidden form"
    );

    let mut sources = Vec::new();
    collect_rust_sources(Path::new(PROJECTS_SOURCES), &mut sources);
    assert!(
        sources.iter().any(|path| path.ends_with("lib.rs")),
        "the Projects sources are readable"
    );

    let mut hits = Vec::new();
    for path in &sources {
        let text = std::fs::read_to_string(path).expect("a readable source file");
        for needle in scan(&text, &needles) {
            hits.push(format!("{}: {needle}", path.display()));
        }
    }
    assert_eq!(
        hits,
        Vec::<String>::new(),
        "the Projects family reads no cookie and verifies none"
    );
}

fn family() -> &'static dyn RouteFamily<()> {
    &PROJECTS
}

/// The GET rows that address one object, with the kind of object each serves. Every other
/// GET row of the inventory is scoped by the project and session selectors.
const OBJECT_GETS: &[(&str, &str)] = &[
    ("/api/projects", "project"),
    ("/api/projects/{project_id}", "project"),
    ("/api/projects/{project_id}/checkouts", "project"),
    ("/api/files/projects", "project"),
    (
        "/api/chat/attachments/{attachment_id}/content",
        "attachment",
    ),
    (
        "/api/hub/chat/attachments/{attachment_id}/content",
        "attachment",
    ),
];

/// What the family serves a class B confined caller on `row`: every non-GET row is refused.
fn expected(row: &RouteRow) -> ObjectScope {
    if row.method != "GET" {
        return ObjectScope::Refuse;
    }
    match OBJECT_GETS.iter().find(|(path, _)| *path == row.path) {
        Some(&(_, kind)) => ObjectScope::Object { kind },
        None => ObjectScope::ProjectSelector,
    }
}

/// The pattern with each `{param}` segment replaced by one concrete value.
fn concrete(pattern: &str) -> String {
    pattern
        .split('/')
        .map(|segment| {
            if segment.starts_with('{') && segment.ends_with('}') {
                "p1"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[test]
fn cookie_classes_keep_route_permissions() {
    let scope = family()
        .browser_scope()
        .expect("the Projects family declares a browser scope for a confined caller");

    for (path, _) in OBJECT_GETS {
        assert!(
            ROUTES
                .iter()
                .any(|row| row.method == "GET" && row.path == *path),
            "{path} is a GET row of the inventory"
        );
    }

    for row in ROUTES {
        let method = Method::from_bytes(row.method.as_bytes()).expect("a valid method");
        let path = concrete(row.path);
        assert_eq!(
            scope.object_scope(&method, &path),
            Some(expected(row)),
            "{} {path}",
            row.method
        );
        if row.method == "GET" {
            // Python's `browser_route_allowed` also admits HEAD and OPTIONS. FastAPI adds no
            // HEAD to a GET route, so the family serves HEAD on no row, as `HealthScope`
            // does for `/api/health`.
            assert_eq!(
                scope.object_scope(&Method::HEAD, &path),
                None,
                "HEAD {path} has no row"
            );
        }
    }

    for (method, path) in [
        (Method::GET, "/api/projects/p1/unknown"),
        (Method::POST, "/api/projects/p1"),
        (Method::POST, "/api/nodes/admission"),
    ] {
        assert_eq!(
            scope.object_scope(&method, path),
            None,
            "{method} {path} is outside the inventory"
        );
    }
}

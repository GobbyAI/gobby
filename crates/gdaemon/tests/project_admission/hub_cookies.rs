use super::*;
use std::{fs, os::unix::fs::DirBuilderExt, process::Command};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
const ATTACHMENTS: [&str; 2] = ["/api/chat/attachments", "/api/hub/chat/attachments"];

fn request(method: Method, uri: &str, cookie: Option<&str>) -> axum::http::request::Builder {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", PEER);
    if let Some(cookie) = cookie {
        request = request.header("cookie", cookie);
    }
    request
}

async fn get(door: &FrontDoor, uri: &str, cookie: Option<&str>) -> Answer {
    send(
        door,
        request(Method::GET, uri, cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

fn multipart(project: &str) -> Body {
    let mut bytes = b"--fixture\r\nContent-Disposition: form-data; name=\"file\"; filename=\"pixel.png\"\r\nContent-Type: image/png\r\n\r\n".to_vec();
    bytes.extend_from_slice(PNG);
    bytes.extend_from_slice(format!("\r\n--fixture\r\nContent-Disposition: form-data; name=\"project_id\"\r\n\r\n{project}\r\n--fixture--\r\n").as_bytes());
    Body::from(bytes)
}

async fn upload(door: &FrontDoor, prefix: &str, project: &str, cookie: &str) -> String {
    let response = send(
        door,
        request(Method::POST, prefix, Some(cookie))
            .header("content-type", "multipart/form-data; boundary=fixture")
            .body(multipart(project))
            .unwrap(),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::OK,
        "{prefix}: {:?}",
        response.body
    );
    assert_eq!(response.body["project_id"], project);
    response.body["id"].as_str().unwrap().to_owned()
}

#[test]
fn hub_projects_routes_keep_cookie_permissions_and_object_scope() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    seed(&mut client, &[]);
    insert_session(&mut client, "hub-route-ordinary", "1 hour");
    let ordinary = "gobby_session=hub-route-ordinary";
    let registry = registry(&fresh_clock());
    let confined = format!(
        "gobby_session={}",
        registry.mint(USER, &claims(SESSION, PROJECT))
    );
    let missing = format!(
        "gobby_session={}",
        registry.mint(USER, &claims(SESSION, MISSING_PROJECT))
    );

    let home = machine_home(Some(HUB));
    let home_path = home.path().canonicalize().unwrap();
    let root = home_path.join("checkout");
    fs::create_dir_all(root.join(".gobby")).unwrap();
    fs::write(
        root.join(".gobby/project.json"),
        json!({"id": PROJECT, "name": "Fixture"}).to_string(),
    )
    .unwrap();
    fs::write(root.join("guide.txt"), "original").unwrap();
    fs::write(root.join("diagram.svg"), "<svg></svg>").unwrap();
    let files = home_path.join("files");
    fs::DirBuilder::new().mode(0o700).create(&files).unwrap();
    fs::write(files.join("USER.md"), "Fixture user document").unwrap();
    let files_path = serde_json::to_string(files.to_str().unwrap()).unwrap();
    fs::write(
        home_path.join("bootstrap.yaml"),
        format!("datastore_mode: local\nfiles_home: {files_path}\n"),
    )
    .unwrap();
    let git_path = std::env::var_os("PATH").expect("a PATH containing git");
    for args in [
        &["init", "-q"][..],
        &["add", "guide.txt"],
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            "Fixture",
        ],
    ] {
        assert!(
            Command::new("git")
                .env_clear()
                .env("PATH", &git_path)
                .args(args)
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
    }
    client
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&HUB, &PROJECT, &root.to_str().unwrap()],
        )
        .expect("register hub checkout");

    let (pool, keys) = database_door(run.url());
    runtime().block_on(async {
        let (proxy, target) = proxied_backend().await;
        let family: &'static ProjectsFamily = Box::leak(Box::new(ProjectsFamily::new()));
        <ProjectsFamily as RouteFamily<FrontDoorState>>::start(
            family,
            &context_with_pool(None, &home_path, Some(Arc::clone(&pool))),
        )
        .await
        .expect("start native Projects");
        let door = door_for_family(family, target, keys, true, |state| {
            state
                .with_session_cookies(Arc::new(SessionCookieVerifier::new(Arc::clone(&pool))))
                .with_browser_testing(BrowserTestingOwner::Native, registry, Arc::new(Live(true)))
        });

        check_file_reads(&door, ordinary, &confined).await;
        check_project_reads(&door, ordinary, &confined, &missing).await;
        check_attachments(&door, ordinary, &confined).await;
        check_mutations(&door, &root, ordinary, &confined).await;
        assert!(
            proxy.requests().is_empty(),
            "claimed routes never fall back to Python"
        );
        proxy.shutdown().await;
    });
}

async fn check_file_reads(door: &FrontDoor, ordinary: &str, confined: &str) {
    let selectors = [
        (
            format!("&project_id={OTHER_PROJECT}"),
            "x-gobby-project-id",
            PROJECT,
            "Browser project mismatch",
        ),
        (
            format!("&projectId={OTHER_PROJECT}"),
            "x-gobby-project-id",
            PROJECT,
            "Browser project mismatch",
        ),
        (
            String::new(),
            "x-gobby-project-id",
            OTHER_PROJECT,
            "Browser project mismatch",
        ),
        (
            String::new(),
            "x-gobby-caller-project-id",
            OTHER_PROJECT,
            "Browser project mismatch",
        ),
        (
            String::new(),
            "x-gobby-session-id",
            "foreign-session",
            "Browser session mismatch",
        ),
    ];
    for (route, path) in [
        ("tree", "."),
        ("read", "guide.txt"),
        ("image", "diagram.svg"),
        ("git-status", ""),
        ("git-diff", "guide.txt"),
    ] {
        let uri = format!("/api/files/{route}?project_id={PROJECT}&path={path}");
        assert_eq!(
            get(door, &uri, Some(confined)).await.status,
            StatusCode::OK,
            "{route}"
        );
        for (suffix, header, foreign, message) in &selectors {
            let denied = send(
                door,
                request(Method::GET, &format!("{uri}{suffix}"), Some(confined))
                    .header(*header, *foreign)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(
                denied.status,
                StatusCode::FORBIDDEN,
                "{route} {header} {suffix}"
            );
            assert_eq!(denied.body["error"], *message, "{route} {header} {suffix}");
        }
        assert_refusal(&get(door, &uri, None).await, 401, "missing_auth");
    }
    for uri in ["/api/files/user-md", "/api/hub/user"] {
        assert_refusal(&get(door, uri, None).await, 401, "missing_auth");
        let answer = get(door, uri, Some(ordinary)).await;
        assert_eq!(answer.status, StatusCode::OK, "{uri}");
        assert_eq!(answer.body["content"], "Fixture user document", "{uri}");
    }
}

async fn check_project_reads(door: &FrontDoor, ordinary: &str, confined: &str, missing: &str) {
    for uri in ["/api/projects", "/api/files/projects"] {
        let all = get(door, uri, Some(ordinary)).await;
        assert_eq!(all.status, StatusCode::OK, "{uri}");
        assert!(
            all.body
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == OTHER_PROJECT)
        );
        let only = get(door, uri, Some(confined)).await;
        assert_eq!(only.status, StatusCode::OK, "{uri}");
        assert_eq!(only.body.as_array().unwrap().len(), 1, "{uri}");
        assert_eq!(only.body[0]["id"], PROJECT, "{uri}");
        assert_refusal(&get(door, uri, None).await, 401, "missing_auth");
    }
    for suffix in ["", "/checkouts"] {
        let own_uri = format!("/api/projects/{PROJECT}{suffix}");
        assert_eq!(
            get(door, &own_uri, Some(confined)).await.status,
            StatusCode::OK
        );
        assert_refusal(&get(door, &own_uri, None).await, 401, "missing_auth");

        // The path selector is checked before the object lookup.
        let foreign_uri = format!("/api/projects/{OTHER_PROJECT}{suffix}");
        let denied = get(door, &foreign_uri, Some(confined)).await;
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{foreign_uri}");
        assert_eq!(
            denied.body["error"], "Browser project mismatch",
            "{foreign_uri}"
        );

        let missing_uri = format!("/api/projects/{MISSING_PROJECT}{suffix}");
        let absent = get(door, &missing_uri, Some(missing)).await;
        assert_eq!(absent.status, StatusCode::NOT_FOUND, "{missing_uri}");
    }
}

async fn check_attachments(door: &FrontDoor, ordinary: &str, confined: &str) {
    for prefix in ATTACHMENTS {
        let foreign = upload(door, prefix, OTHER_PROJECT, ordinary).await;
        let own = upload(door, prefix, PROJECT, ordinary).await;
        let content = |id: &str| format!("{prefix}/{id}/content");
        let response = door
            .handle(
                request(Method::GET, &content(&own), Some(confined))
                    .body(Body::empty())
                    .unwrap(),
                peer(),
                false,
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK, "{prefix}");
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .as_ref(),
            PNG
        );
        for id in [&foreign, MISSING_PROJECT] {
            let answer = get(door, &content(id), Some(confined)).await;
            assert_eq!(answer.status, StatusCode::NOT_FOUND, "{prefix}");
            assert_eq!(answer.body, json!({"detail": "Not Found"}), "{prefix}");
        }
        assert_refusal(&get(door, &content(&own), None).await, 401, "missing_auth");
        for (method, uri) in [
            (Method::POST, prefix.to_owned()),
            (Method::DELETE, format!("{prefix}/{own}")),
        ] {
            let make = |cookie| {
                request(method.clone(), &uri, cookie)
                    .body(Body::empty())
                    .unwrap()
            };
            assert_refusal(
                &send(door, make(Some(confined))).await,
                403,
                "browser_authority_refused",
            );
            assert_refusal(&send(door, make(None)).await, 401, "missing_auth");
        }
        for id in [own, foreign] {
            let answer = send(
                door,
                request(Method::DELETE, &format!("{prefix}/{id}"), Some(ordinary))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(answer.status, StatusCode::OK, "{prefix}: {:?}", answer.body);
            assert_eq!(answer.body, json!({"ok": true}));
        }
    }
}

async fn check_mutations(door: &FrontDoor, root: &Path, ordinary: &str, confined: &str) {
    let project_uri = format!("/api/projects/{PROJECT}");
    for (method, uri, body) in [
        (
            Method::POST,
            "/api/files/write",
            json!({"project_id": PROJECT, "path": "guide.txt", "content": "updated"}),
        ),
        (
            Method::PUT,
            project_uri.as_str(),
            json!({"name": "Renamed by PUT"}),
        ),
        (
            Method::PATCH,
            project_uri.as_str(),
            json!({"name": "Renamed by PATCH"}),
        ),
        (Method::DELETE, project_uri.as_str(), Value::Null),
    ] {
        let make = |cookie| {
            request(method.clone(), uri, Some(cookie))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        assert_refusal(
            &send(door, make(confined)).await,
            403,
            "browser_authority_refused",
        );
        let changed = send(door, make(ordinary)).await;
        assert_eq!(
            changed.status,
            StatusCode::OK,
            "{method} {uri}: {:?}",
            changed.body
        );
        match method {
            Method::POST => assert_eq!(
                fs::read_to_string(root.join("guide.txt")).unwrap(),
                "updated"
            ),
            Method::PUT | Method::PATCH => assert_eq!(changed.body["name"], body["name"]),
            Method::DELETE => assert_eq!(
                get(door, &project_uri, Some(ordinary)).await.status,
                StatusCode::NOT_FOUND
            ),
            _ => unreachable!(),
        }
    }
}

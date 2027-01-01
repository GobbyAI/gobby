//! The Sessions usage, detail, changes, diff and lookup routes at the front door.

use super::*;

const FOREIGN_SESSION: &str = "32000000-0000-4000-8000-000000000009";
const UNKNOWN_SESSION: &str = "32000000-0000-4000-8000-00000000000a";
const PARENT_PID: i64 = 424_242;

fn git(checkout: &Path, args: &[&str]) -> anyhow::Result<()> {
    let output = Command::new("git")
        .current_dir(checkout)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Synthetic Checkout")
        .env("GIT_AUTHOR_EMAIL", "checkout@example.test")
        .env("GIT_COMMITTER_NAME", "Synthetic Checkout")
        .env("GIT_COMMITTER_EMAIL", "checkout@example.test")
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "fixture git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// The dirty checkout the change recordings were taken on.
fn recorded_checkout() -> anyhow::Result<tempfile::TempDir> {
    let checkout = tempfile::tempdir()?;
    let readme = checkout.path().join("README.md");
    std::fs::write(&readme, "Synthetic base.\n")?;
    git(checkout.path(), &["init", "--quiet"])?;
    git(checkout.path(), &["config", "core.abbrev", "12"])?;
    git(checkout.path(), &["add", "README.md"])?;
    git(checkout.path(), &["commit", "--quiet", "-m", "base"])?;
    std::fs::write(&readme, "Synthetic base.\nSynthetic dirty line.\n")?;
    Ok(checkout)
}

/// One live terminal session, one token event and one dirty checkout in each project.
async fn seed(pool: &Pool) -> anyhow::Result<[tempfile::TempDir; 2]> {
    let checkouts = [recorded_checkout()?, recorded_checkout()?];
    let client = pool.get().await?;
    for (session, project, external_id, tokens, checkout) in [
        (SESSION, PROJECT, "own", 3_i64, &checkouts[0]),
        (
            FOREIGN_SESSION,
            FOREIGN_PROJECT,
            "foreign",
            5_i64,
            &checkouts[1],
        ),
    ] {
        let terminal = json!({"parent_pid": PARENT_PID}).to_string();
        let root = checkout.path().to_string_lossy().into_owned();
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                                       session_type, terminal_context)
                 VALUES ($1::text::uuid, $2, $3::text::uuid, 'claude', $4::text::uuid, 'active',
                         'terminal', $5::text::jsonb)",
                &[&session, &external_id, &MACHINE, &project, &terminal],
            )
            .await?;
        client
            .execute(
                "INSERT INTO token_events (session_id, project_id, source, origin, input_tokens,
                                           event_at)
                 VALUES ($1::text::uuid, $2::text::uuid, 'claude', 'transcript',
                         $3::text::bigint, now())",
                &[&session, &project, &tokens.to_string()],
            )
            .await?;
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &project, &root],
            )
            .await?;
    }
    Ok(checkouts)
}

async fn read(door: &FrontDoor, path: &str, credential: (&str, &str)) -> (u16, Value) {
    let case = json!({"request": {"method": "GET", "path": path, "headers": {}, "body": null}});
    elected_request(door, &case, Some(credential)).await
}

async fn lookup(
    door: &FrontDoor,
    route: &str,
    body: Value,
    credential: (&str, &str),
) -> (u16, Value) {
    let case = json!({"request": {
        "method": "POST", "path": format!("/api/sessions/{route}"), "headers": {}, "body": body,
    }});
    elected_request(door, &case, Some(credential)).await
}

fn recorded_body(route: &str) -> Value {
    recording(&format!("sessions_http_admission_{route}_api_key"))["response"]["body"].take()
}

#[test]
fn reads_serve_cross_project_api_keys_and_cookies() -> anyhow::Result<()> {
    with_sessions_hub(async |door, pool, _, _| {
        let _checkouts = seed(pool).await?;
        let cookie = format!("gobby_session={COOKIE}");
        for credential in [("authorization", API_KEY), ("cookie", cookie.as_str())] {
            for (query, sessions, tokens) in [
                (String::new(), 2, 8),
                (format!("?project_id={PROJECT}"), 1, 3),
                (format!("?project_id={FOREIGN_PROJECT}"), 1, 5),
            ] {
                let path = format!("/api/sessions/usage{query}");
                let (status, body) = read(door, &path, credential).await;
                assert_eq!(status, 200, "{path}: {body}");
                assert_eq!(body["session_count"], sessions, "{path}: {body}");
                assert_eq!(body["total_input_tokens"], tokens, "{path}: {body}");
            }
            for (session, project, external_id) in [
                (SESSION, PROJECT, "own"),
                (FOREIGN_SESSION, FOREIGN_PROJECT, "foreign"),
            ] {
                let object = format!("/api/sessions/{session}");
                let (status, body) = read(door, &object, credential).await;
                assert_eq!(status, 200, "{body}");
                assert_eq!(body["status"], "success");
                assert_eq!(body["session"]["id"], session);
                assert_eq!(body["session"]["project_id"], project);
                assert_eq!(
                    read(door, &format!("{object}/changes"), credential).await,
                    (200, recorded_body("get_sessions_session_id_changes"))
                );
                assert_eq!(
                    read(
                        door,
                        &format!("{object}/changes/diff?path=README.md"),
                        credential
                    )
                    .await,
                    (200, recorded_body("get_sessions_session_id_changes_diff"))
                );
                for (route, body) in [
                    (
                        "find_current",
                        json!({
                            "external_id": external_id, "source": "claude", "project_id": project,
                        }),
                    ),
                    (
                        "find_by_terminal_context",
                        json!({"project_id": project, "parent_pid": PARENT_PID}),
                    ),
                ] {
                    let (status, body) = lookup(door, route, body, credential).await;
                    assert_eq!(status, 200, "{route}: {body}");
                    assert_eq!(body["session"]["id"], session, "{route}: {body}");
                }
            }
        }
        Ok(())
    })
}

/// The port confines these reads where Python does not: usage counts only the verified
/// project, and another project's session answers as an unknown one.
#[test]
fn a_confined_browser_reads_only_its_own_project() -> anyhow::Result<()> {
    with_sessions_hub(async |door, pool, _, confined| {
        let _checkouts = seed(pool).await?;
        let cookie = ("cookie", confined);
        for query in [String::new(), format!("?project_id={PROJECT}")] {
            let (status, body) = read(door, &format!("/api/sessions/usage{query}"), cookie).await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["session_count"], 1, "{body}");
            assert_eq!(body["total_input_tokens"], 3, "{body}");
        }
        let (status, body) = read(
            door,
            &format!("/api/sessions/usage?project_id={FOREIGN_PROJECT}"),
            cookie,
        )
        .await;
        assert_eq!(
            (status, body),
            (403, json!({"error": "Browser project mismatch"}))
        );

        for suffix in ["", "/changes", "/changes/diff?path=README.md"] {
            let object = |id: &str| format!("/api/sessions/{id}{suffix}");
            let (status, body) = read(door, &object(SESSION), cookie).await;
            assert_eq!(status, 200, "own{suffix}: {body}");
            let foreign = read(door, &object(FOREIGN_SESSION), cookie).await;
            assert_eq!(foreign.0, 404, "foreign{suffix}: {}", foreign.1);
            assert_eq!(
                foreign,
                read(door, &object(UNKNOWN_SESSION), cookie).await,
                "foreign{suffix}"
            );
        }
        for (route, body) in [
            (
                "find_current",
                json!({"external_id": "own", "source": "claude", "project_id": PROJECT}),
            ),
            (
                "find_by_terminal_context",
                json!({"project_id": PROJECT, "parent_pid": PARENT_PID}),
            ),
        ] {
            let (status, body) = lookup(door, route, body, cookie).await;
            assert_eq!(
                (status, &body["code"]),
                (403, &json!("browser_authority_refused")),
                "{route}"
            );
        }
        Ok(())
    })
}

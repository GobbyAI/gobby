use serde_json::Value;

use crate::hubs::{
    HubSkill, claude_plugins::search_rows as claude_plugins_search_rows,
    clawdhub::search_rows as clawdhub_search_rows, github_collection::directories,
    github_topic::item_id as github_topic_item_id, skillsmp::search_rows as skillsmp_search_rows,
};

fn fixtures() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/hub_clients/replies.json"
    ))
    .expect("the synthetic replies are valid JSON")
}

#[test]
fn clawdhub_search_ignores_status_and_preserves_version_and_fallback() {
    let fixture = fixtures();
    let body = fixture["clawdhub"]["search_stdout"].as_str().unwrap();

    let rows = clawdhub_search_rows(body);

    let fields: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.slug.as_str(),
                row.version.as_deref(),
                row.description.as_str(),
            )
        })
        .collect();
    assert_eq!(
        fields,
        [
            (
                "commit-message",
                Some("1.0.0"),
                "Generate conventional commits",
            ),
            (
                "fixture-line-audit",
                Some("2.1.0"),
                "Review code for issues"
            ),
            ("plain-slug", None, "Fallback summary"),
        ]
    );
}

#[test]
fn skillsmp_search_projects_enveloped_and_legacy_replies() {
    let fixture = fixtures();
    let skillsmp = &fixture["skillsmp"];

    let current = skillsmp_search_rows(&skillsmp["search_reply"]);
    let legacy = skillsmp_search_rows(&skillsmp["legacy_reply"]);

    let fields = |rows: Vec<HubSkill>| {
        rows.into_iter()
            .map(|row| (row.slug, row.display_name, row.score, row.version))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        fields(current),
        [(
            "owner-react-tool".to_string(),
            "react-tool".to_string(),
            Some(27.0),
            None,
        )]
    );
    assert_eq!(
        fields(legacy),
        [(
            "old-id".to_string(),
            "old-skill".to_string(),
            Some(2.5),
            None
        )]
    );
}

#[test]
fn github_collection_contents_keeps_skill_directories_in_reply_order() {
    let fixture = fixtures();
    let entries = &fixture["github_collection"]["contents_reply"];

    let names: Vec<_> = directories(entries).map(|(name, _)| name).collect();

    assert_eq!(names, ["commit-message", "fixture-line-audit"]);
}

#[test]
fn github_topic_item_id_preserves_repo_and_relative_path() {
    assert_eq!(
        github_topic_item_id("acme/tools:skills/fixture-line-audit"),
        Ok("acme/tools:skills/fixture-line-audit".to_string())
    );
    assert_eq!(
        github_topic_item_id("acme/tools:skills/../fixture-line-audit"),
        Err("invalid GitHub topic path")
    );
}

#[test]
fn claude_plugins_search_projects_name_and_score_without_version() {
    let fixture = fixtures();
    let reply = &fixture["claude_plugins"]["search_reply"];

    let rows = claude_plugins_search_rows(reply);

    let fields: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.slug.as_str(),
                row.display_name.as_str(),
                row.score,
                row.version.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        fields,
        [("example-skill", "example-skill", Some(15.0), None)]
    );
}

#[tokio::test]
async fn claude_plugins_never_sends_api_credentials_to_raw_hosts() {
    use std::time::Duration;

    use crate::hubs::{
        HubConfig, HubProvider, claude_plugins,
        support::{Http, Reply, Request, Transport},
    };
    use gobby_core::route_family::BoxFut;
    use reqwest::StatusCode;

    struct Recorded;
    impl Transport for Recorded {
        fn fetch<'a>(
            &'a self,
            request: Request<'a>,
        ) -> BoxFut<'a, Result<Reply, crate::hubs::support::FetchError>> {
            Box::pin(async move {
                let (status, location, body) = match request.url.host_str() {
                    Some("plugins.example") => {
                        assert_eq!(request.bearer, Some("fixture-registry-token"));
                        assert_eq!(request.limit, 10 * 1024 * 1024);
                        assert_eq!(request.url.path(), "/api/skills");
                        if request.url.query() == Some("q=oversize&limit=10") {
                            return Err(crate::hubs::support::FetchError::TooLarge);
                        }
                        assert_eq!(request.url.query(), Some("q=fixture+line+audit&limit=10"));
                        (StatusCode::OK, None, br#"{"skills":[{"name":"fixture-line-audit","metadata":{"rawFileUrl":"https://raw.githubusercontent.com/acme/tools/initial/SKILL.md"}}]}"#.to_vec())
                    }
                    Some("raw.githubusercontent.com") => {
                        assert_eq!(request.bearer, None);
                        assert_eq!(request.limit, 1024 * 1024);
                        match request.url.path() {
                            "/acme/tools/initial/SKILL.md" => (
                                StatusCode::FOUND,
                                Some("../pinned/SKILL.md".to_string()),
                                Vec::new(),
                            ),
                            "/acme/tools/pinned/SKILL.md" => {
                                (StatusCode::OK, None, b"recorded skill".to_vec())
                            }
                            path => panic!("Unexpected raw path: {path}"),
                        }
                    }
                    host => panic!("Unexpected request host: {host:?}"),
                };
                Ok(Reply {
                    status,
                    location,
                    body,
                })
            })
        }
    }

    let provider = claude_plugins::Client::with_http(
        HubConfig {
            name: "fixture-hub".into(),
            base_url: Some("https://plugins.example".into()),
            repo: None,
            branch: None,
            path: None,
            topic: String::new(),
            cache_ttl: Duration::ZERO,
            auth_token: Some("fixture-registry-token".into()),
        },
        Http::recorded(Recorded),
    );
    let target = tempfile::tempdir().unwrap();
    let Err(response_error) = provider.search("oversize", 10).await else {
        panic!("an oversized response must fail instead of returning search rows");
    };
    assert_eq!(
        response_error.message(),
        "claude-plugins.dev response exceeded its size limit"
    );
    let download = provider
        .download("fixture-line-audit", Some("ignored"), target.path())
        .await
        .unwrap();
    assert_eq!(download.path, target.path());
    assert_eq!(download.version, None);
    assert_eq!(
        std::fs::read(target.path().join("SKILL.md")).unwrap(),
        b"recorded skill"
    );
}

#[test]
fn clawdhub_keeps_token_argument_order_and_redacts_echoes() {
    use crate::hubs::clawdhub::{command_args, redact};
    let token = "fixture-cli-token";
    assert_eq!(
        command_args(
            "search",
            Some(token),
            ["--limit", "20", "--", "line audit"].map(Into::into)
        ),
        [
            "search",
            "--token",
            token,
            "--limit",
            "20",
            "--",
            "line audit"
        ]
        .map(std::ffi::OsString::from),
    );
    assert_eq!(
        redact("denied fixture-cli-token (request 91)", Some(token)),
        "denied [REDACTED] (request 91)"
    );
    assert_eq!(
        redact("denied (request 91)", Some(token)),
        "denied (request 91)"
    );
}

#[test]
fn skillsmp_resolves_exact_raw_source_and_override_ref() {
    use crate::hubs::skillsmp::{github_source, lookup_queries};
    let (source, path) = github_source(
        "https://raw.githubusercontent.com/acme/tools/main/skills/fixture-line-audit/SKILL.md",
        Some("v1.2"),
    )
    .unwrap();
    assert_eq!(source.owner(), "acme");
    assert_eq!(source.repository(), "tools");
    assert_eq!(source.reference(), Some("v1.2"));
    assert_eq!(
        path.unwrap(),
        std::path::Path::new("skills/fixture-line-audit")
    );
    assert!(github_source("https://github.com.example/acme/tools", None).is_err());
    assert!(
        github_source(
            "https://github.com/acme/tools/tree/main/%2e%2e/fixture",
            None
        )
        .is_err()
    );
    assert_eq!(
        &lookup_queries("acme-tools-skills-fixture-line-audit-skill-md")[..2],
        [
            "acme-tools-skills-fixture-line-audit-skill-md",
            "fixture-line-audit"
        ]
    );
}

#[tokio::test]
async fn github_collection_probes_once_then_filters_nested_results() {
    let provider = crate::hubs::github_collection::Client::with_http(
        crate::hubs::HubConfig {
            name: "fixture-hub".into(),
            base_url: Some("https://unused.example".into()),
            repo: Some("acme/tools".into()),
            branch: Some("fixture-branch".into()),
            path: Some("skills".into()),
            topic: String::new(),
            cache_ttl: std::time::Duration::ZERO,
            auth_token: Some("fixture-token".into()),
        },
        crate::hubs::support::Http::recorded(RecordedCollection),
    );
    use crate::hubs::HubProvider;
    let rows = provider.search("LINE", 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].slug, "category/fixture-line-audit");
    assert_eq!(rows[0].display_name, "fixture-line-audit");
}

struct RecordedCollection;
impl crate::hubs::support::Transport for RecordedCollection {
    fn fetch<'a>(
        &'a self,
        request: crate::hubs::support::Request<'a>,
    ) -> gobby_core::route_family::BoxFut<
        'a,
        Result<crate::hubs::support::Reply, crate::hubs::support::FetchError>,
    > {
        Box::pin(async move {
            use reqwest::{Method, StatusCode};
            assert_eq!(request.url.host_str(), Some("api.github.com"));
            assert_eq!(request.url.query(), Some("ref=fixture-branch"));
            assert_eq!(request.bearer, Some("fixture-token"));
            let (status, body) = match (request.method, request.url.path()) {
                (Method::GET, "/repos/acme/tools/contents/skills") => (
                    StatusCode::OK,
                    r#"[{"type":"dir","name":"category","url":"present"}]"#,
                ),
                (Method::HEAD, "/repos/acme/tools/contents/skills/category/SKILL.md") => {
                    (StatusCode::NOT_FOUND, "")
                }
                (Method::GET, "/repos/acme/tools/contents/skills/category") => (
                    StatusCode::OK,
                    r#"[{"type":"dir","name":"fixture-line-audit"},{"type":"dir","name":"other"}]"#,
                ),
                request => panic!("Unexpected collection request {request:?}"),
            };
            Ok(crate::hubs::support::Reply {
                status,
                location: None,
                body: body.as_bytes().to_vec(),
            })
        })
    }
}

#[tokio::test]
async fn github_topic_pins_version_and_drops_credentials_at_archive_redirect() {
    use crate::hubs::{HubConfig, HubProvider, github_topic, support::Http};
    let provider = github_topic::Client::with_http(
        HubConfig {
            name: "fixture-hub".into(),
            base_url: Some("https://topics.example".into()),
            repo: None,
            branch: None,
            path: None,
            topic: "fixture-topic".into(),
            cache_ttl: std::time::Duration::from_secs(60),
            auth_token: Some("fixture-token".into()),
        },
        Http::recorded(RecordedTopic),
    );
    let rows = provider.search("line-audit", 20).await.unwrap();
    let slug = "acme/tools:skills/fixture-line-audit";
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].slug, slug);
    assert_eq!(rows[0].version.as_deref(), Some(TOPIC_SHA));
    let target = tempfile::tempdir().unwrap();
    assert!(
        provider
            .download(slug, Some("wrong-version"), target.path())
            .await
            .is_err()
    );
    let result = provider
        .download(slug, Some(TOPIC_SHA), target.path())
        .await
        .unwrap();
    assert_eq!(result.version.as_deref(), Some(TOPIC_SHA));
    assert_eq!(result.provenance.unwrap()["item_id"], slug);
    assert_eq!(
        std::fs::read(target.path().join("SKILL.md")).unwrap(),
        b"recorded topic skill"
    );
    assert_eq!(
        std::fs::read(target.path().join("references/notes.md")).unwrap(),
        b"recorded notes"
    );
}

const TOPIC_SHA: &str = "abcdef0123456789abcdef0123456789abcdef01";

struct RecordedTopic;
impl crate::hubs::support::Transport for RecordedTopic {
    fn fetch<'a>(
        &'a self,
        request: crate::hubs::support::Request<'a>,
    ) -> gobby_core::route_family::BoxFut<
        'a,
        Result<crate::hubs::support::Reply, crate::hubs::support::FetchError>,
    > {
        Box::pin(async move {
            use reqwest::StatusCode;
            let (status, location, body) = match request.url.host_str() {
                Some("topics.example") => {
                    assert_eq!(request.bearer, Some("fixture-token"));
                    match request.url.path() {
                        "/search/repositories" => (
                            StatusCode::OK,
                            None,
                            serde_json::json!({"items": [{"full_name": "acme/tools", "default_branch": "main"}]}),
                        ),
                        "/repos/acme/tools/commits/main" => {
                            (StatusCode::OK, None, serde_json::json!({"sha": TOPIC_SHA}))
                        }
                        path if path == format!("/repos/acme/tools/git/trees/{TOPIC_SHA}") => (
                            StatusCode::OK,
                            None,
                            serde_json::json!({"tree": [{"type": "blob", "path": "skills/fixture-line-audit/SKILL.md", "size": 42}]}),
                        ),
                        path if path == format!("/repos/acme/tools/tarball/{TOPIC_SHA}") => (
                            StatusCode::FOUND,
                            Some("https://archives.example/payload".into()),
                            Value::Null,
                        ),
                        path => panic!("Unexpected topic request {path}"),
                    }
                }
                Some("archives.example") => {
                    assert_eq!(request.bearer, None);
                    assert_eq!(request.limit, 10 * 1024 * 1024);
                    return Ok(crate::hubs::support::Reply {
                        status: StatusCode::OK,
                        location: None,
                        body: topic_tar(),
                    });
                }
                host => panic!("Unexpected topic host {host:?}"),
            };
            Ok(crate::hubs::support::Reply {
                status,
                location,
                body: serde_json::to_vec(&body).unwrap(),
            })
        })
    }
}

fn topic_tar() -> Vec<u8> {
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;

    let mut compressed = GzEncoder::new(Vec::new(), Compression::default());
    let members: [(&str, &[u8]); 2] = [
        (
            "snapshot/skills/fixture-line-audit/SKILL.md",
            b"recorded topic skill",
        ),
        (
            "snapshot/skills/fixture-line-audit/references/notes.md",
            b"recorded notes",
        ),
    ];
    for (name, data) in members {
        let mut header = [0_u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..108].copy_from_slice(b"0000644\0");
        header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
        header[148..156].fill(b' ');
        header[156] = b'0';
        header[257..265].copy_from_slice(b"ustar\x0000");
        let checksum: u32 = header.iter().copied().map(u32::from).sum();
        header[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
        compressed.write_all(&header).unwrap();
        compressed.write_all(data).unwrap();
        compressed.write_all(&[0; 512][..512 - data.len()]).unwrap();
    }
    compressed.write_all(&[0; 1024]).unwrap();
    compressed.finish().unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn checkout_copy_follows_internal_links_and_refuses_external_links() {
    use crate::hubs::support::copy_tree;
    use std::{fs, os::unix::fs::symlink};

    let fixture = tempfile::tempdir().unwrap();
    let checkout = fixture.path().join("checkout");
    let skill = checkout.join("skill");
    let destination = fixture.path().join("download");
    let rejected = fixture.path().join("rejected");
    fs::create_dir_all(&skill).unwrap();
    fs::create_dir_all(skill.join(".git")).unwrap();
    fs::create_dir(&destination).unwrap();
    fs::create_dir(&rejected).unwrap();
    fs::write(skill.join("SKILL.md"), b"fixture skill").unwrap();
    fs::write(checkout.join("notes.md"), b"companion notes").unwrap();
    fs::write(fixture.path().join("outside.md"), b"outside content").unwrap();
    symlink("../notes.md", skill.join("notes.md")).unwrap();
    copy_tree(&checkout, &skill, &destination).await.unwrap();
    assert_eq!(
        fs::read(destination.join("notes.md")).unwrap(),
        b"companion notes"
    );
    assert!(!destination.join(".git").exists());
    symlink("../../outside.md", skill.join("outside.md")).unwrap();
    let error = copy_tree(&checkout, &skill, &rejected).await.unwrap_err();
    assert_eq!(error.message(), "GitHub skill link leaves the checkout");
    assert!(!rejected.join("outside.md").exists());
}

#[tokio::test]
async fn live_transport_sets_app_agent_and_rejects_oversize_body() {
    use crate::hubs::support::{FetchError, Http, Request};
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        time::Duration,
    };

    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/metadata", server.local_addr().unwrap());
    let fixture = std::thread::spawn(move || {
        let (mut connection, _) = server.accept().unwrap();
        connection
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let request = BufReader::new(&connection);
        let headers: Vec<_> = request
            .lines()
            .map_while(Result::ok)
            .take_while(|line| !line.is_empty())
            .collect();
        assert!(headers.iter().any(|header| {
            header
                .to_ascii_lowercase()
                .starts_with("user-agent: gobby/")
        }));
        connection
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\n12345")
            .unwrap();
    });
    let mut request = Request::get(url.parse().unwrap());
    request.limit = 4;
    request.timeout = Duration::from_secs(5);
    let result = Http::new().fetch(request).await;
    assert!(matches!(result, Err(FetchError::TooLarge)));
    fixture.join().unwrap();
}

#[test]
fn claude_plugins_rejects_userinfo_on_raw_hops() {
    use crate::hubs::claude_plugins::validate_raw_url;

    let allowed =
        reqwest::Url::parse("https://raw.githubusercontent.com/acme/tools/main/SKILL.md").unwrap();
    assert!(validate_raw_url(&allowed).is_ok());
    let unsafe_hop = allowed
        .join("https://fixture-user:fixture-password@raw.githubusercontent.com/next")
        .unwrap();
    let error = validate_raw_url(&unsafe_hop).unwrap_err();
    assert_eq!(
        error.message(),
        "Skill download URL must not contain credentials"
    );
}

#[test]
fn clawdhub_reports_capped_output_and_redacts_successful_rows() {
    use crate::hubs::clawdhub::{command_output, search_rows};
    use gobby_core::child::{Captured, Cleanup, RunOutcome};

    let token = "fixture-secret";
    let outcome = |stdout_total| RunOutcome::Exited {
        code: 0,
        capture: Captured {
            stdout: b"fixture-row v1.0.0 echoed fixture-secret".to_vec(),
            stdout_total,
            ..Captured::default()
        },
        cleanup: Cleanup::Confirmed,
    };
    let status = command_output(outcome(42), Some(token)).unwrap();
    assert_eq!(search_rows(&status)[0].description, "echoed [REDACTED]");
    let error = command_output(outcome(5 * 1024 * 1024), Some(token)).unwrap_err();
    assert_eq!(error.message(), "ClawHub CLI stdout exceeds size limit");

    let timed_out = RunOutcome::TimedOut {
        capture: Captured::default(),
        cleanup: Cleanup::Confirmed,
    };
    assert_eq!(
        command_output(timed_out, Some(token))
            .unwrap_err()
            .message(),
        "ClawHub CLI command timed out"
    );
}

//! Verifying a hub backup in disposable containers.

#![cfg(unix)]

use std::fs;
use std::io;
use std::net::Ipv4Addr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use flate2::{Compression, write::GzEncoder};
use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_maintenance::hub_backup::integrity::file_digest;
use gobby_maintenance::hub_backup::inventory::qdrant_points_digest;
use gobby_maintenance::hub_backup::manifest::{
    ArtifactRecord, HubBackupManifest, MANIFEST_FORMAT, MANIFEST_VERSION, SourceIdentity,
    StoreRecord, VerificationState,
};
use gobby_maintenance::hub_backup::verify::{VerifyContext, verify_store};
use gobby_maintenance::services::docker_guard::Docker;
use serde_json::{Map, Value, json};
use tempfile::{TempDir, tempdir_in};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;

const WAIT: Duration = Duration::from_secs(5);
const CONTAINER_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const IMAGE_ID: &str = "sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
const FAKE_DOCKER: &str = r#"#!/bin/sh
printf '<%s>\n' "$@" >> "$FIXTURE_ROOT/calls"
case "$1" in
run)
    shift
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --name) shift; printf '%s' "$1" > "$FIXTURE_ROOT/name" ;;
            io.gobby.run-id=*) printf '%s' "${1#*=}" > "$FIXTURE_ROOT/nonce" ;;
            type=bind,src=*,readonly)
                if [ -n "$FIXTURE_PORT" ]; then
                    spec=${1#type=bind,src=}
                    path=${spec%%,dst=*}
                    /bin/cat "$path" > "$FIXTURE_ROOT/qdrant-mounted" || exit 96
                fi
                ;;
        esac
        shift
    done
    [ -s "$FIXTURE_ROOT/name" ] && [ -s "$FIXTURE_ROOT/nonce" ] || exit 90
    printf '%s\n' "$FIXTURE_ID"
    ;;
cp) ;;
port)
    [ "$2" = "$FIXTURE_ID" ] && [ "$3" = 6333/tcp ] && [ -n "$FIXTURE_PORT" ] || exit 91
    printf '127.0.0.1:%s\n' "$FIXTURE_PORT"
    ;;
container|inspect)
    for target do :; done
    [ "$target" = "$FIXTURE_ID" ] || exit 92
    if [ -f "$FIXTURE_ROOT/removed" ]; then
        printf 'Error: No such container: %s\n' "$target" >&2
        exit 1
    fi
    name=$(/bin/cat "$FIXTURE_ROOT/name")
    nonce=$(/bin/cat "$FIXTURE_ROOT/nonce")
    id=$FIXTURE_ID
    disposable=true
    compose=
    case "$FIXTURE_OWNERSHIP" in
        id) id=ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff ;;
        name) name=other-run ;;
        nonce) nonce=other-run ;;
        label) disposable=false ;;
        compose) compose=',"com.docker.compose.project":"existing-hub"' ;;
        malformed) printf 'not JSON\n'; exit 0 ;;
    esac
    printf '[{"Id":"%s","Name":"/%s","Config":{"Labels":{"io.gobby.disposable":"%s","io.gobby.run-id":"%s"%s}}}]\n' \
        "$id" "$name" "$disposable" "$nonce" "$compose"
    ;;
rm)
    for target do :; done
    printf '%s\n' "$target" >> "$FIXTURE_ROOT/removals"
    [ "$target" = "$FIXTURE_ID" ] && [ "$FIXTURE_OWNERSHIP" = owned ] || exit 93
    : > "$FIXTURE_ROOT/removed"
    ;;
exec)
    case " $* " in
        *' pg_isready '*) ;;
        *' pg_restore '*) ;;
        *' createdb '*) ;;
        *' FROM pg_roles '*) printf 'app\tf\tt\n' ;;
        *' FROM pg_class '*) printf 'table\t1\n' ;;
        *'SELECT count(*) FROM '*) printf '1\n' ;;
        *' psql '*) ;;
        *' PING '*) printf 'PONG\n' ;;
        *' GRAPH.LIST '*) printf 'fixture\n' ;;
        *' RETURN count(n)'*)
            if [ -f "$FIXTURE_ROOT/block" ]; then
                : > "$FIXTURE_ROOT/query-started"
                /bin/sleep 3
            fi
            printf '1\n'
            ;;
        *' RETURN count(r)'*) printf '2\n' ;;
        *) exit 94 ;;
    esac
    ;;
*) exit 95 ;;
esac
"#;

struct Fixture {
    state: TempDir,
    backup: PathBuf,
    environment: ProviderEnvironment,
}

impl Fixture {
    fn new(ownership: &str, port: Option<u16>) -> Self {
        let state = tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let docker = state.path().join("docker");
        fs::write(&docker, FAKE_DOCKER).unwrap();
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o700)).unwrap();
        let environment = ProviderEnvironment::from([
            ("PATH".into(), state.path().as_os_str().into()),
            ("FIXTURE_ROOT".into(), state.path().as_os_str().into()),
            ("FIXTURE_ID".into(), CONTAINER_ID.into()),
            ("FIXTURE_OWNERSHIP".into(), ownership.into()),
            (
                "FIXTURE_PORT".into(),
                port.map_or_else(String::new, |n| n.to_string()).into(),
            ),
            ("GOBBY_TEST_PROTECT".into(), "1".into()),
            ("GOBBY_TEST_ALLOW_DOCKER".into(), "1".into()),
        ]);
        let backup = state.path().join("backup");
        fs::create_dir(&backup).unwrap();
        Self {
            state,
            backup,
            environment,
        }
    }

    fn calls(&self, file: &str) -> String {
        fs::read_to_string(self.state.path().join(file)).unwrap_or_default()
    }

    async fn verify(
        &self,
        kind: &str,
        manifest: &HubBackupManifest,
    ) -> io::Result<(VerificationState, Map<String, Value>)> {
        self.verify_until(kind, manifest, &CancelSignal::new())
            .await
    }

    async fn verify_until(
        &self,
        kind: &str,
        manifest: &HubBackupManifest,
        cancel: &CancelSignal,
    ) -> io::Result<(VerificationState, Map<String, Value>)> {
        let docker = Docker::find(&self.environment).unwrap();
        let context = VerifyContext {
            docker: &docker,
            environment: &self.environment,
            root: &self.backup,
            image: IMAGE_ID,
            cancel,
        };
        tokio::time::timeout(WAIT, verify_store(&context, kind, manifest))
            .await
            .expect("synthetic verification must settle")
    }
}

fn artifact(root: &Path, path: &str, bytes: &[u8]) -> ArtifactRecord {
    let location = root.join(path);
    fs::create_dir_all(location.parent().unwrap()).unwrap();
    fs::write(&location, bytes).unwrap();
    let (sha256, size_bytes) = file_digest(&location).unwrap();
    ArtifactRecord {
        name: path.replace('/', "-"),
        path: path.into(),
        sha256,
        size_bytes,
    }
}

fn manifest(kind: &str, details: Value, artifacts: Vec<ArtifactRecord>) -> HubBackupManifest {
    let status = VerificationState {
        verified: false,
        method: None,
        timestamp: None,
    };
    HubBackupManifest {
        manifest_format: MANIFEST_FORMAT.into(),
        manifest_version: MANIFEST_VERSION,
        created_at: "2026-12-26T00:00:00Z".into(),
        gobby_version: "0.9.0".into(),
        source_identity: SourceIdentity {
            pg_system_identifier: "1".into(),
            database_name: "gobby".into(),
            database_oid: 1,
        },
        backup_starting_head: 1,
        row_count_probes: [("tasks".into(), 1)].into(),
        artifacts,
        stores: [(
            kind.into(),
            StoreRecord {
                archive_verified: status.clone(),
                restore_verified: status,
                details: details.as_object().cloned().unwrap_or_else(Map::new),
            },
        )]
        .into(),
        epoch_id: None,
    }
}

fn falkor(fixture: &Fixture, nodes: u64) -> HubBackupManifest {
    manifest(
        "falkordb",
        json!({"graph_inventory": {"fixture": {"nodes": nodes, "edges": 2}}}),
        vec![artifact(
            &fixture.backup,
            "falkordb/dump.rdb",
            b"synthetic RDB",
        )],
    )
}

fn postgres(fixture: &Fixture, case: &str) -> HubBackupManifest {
    let mut manifest = manifest(
        "postgres",
        json!({
            "roles": [{"rolname": "app", "rolsuper": case == "roles", "rolcanlogin": true}],
            "schema_object_counts": {"table": if case == "objects" { 2 } else { 1 }},
        }),
        vec![
            artifact(&fixture.backup, "postgres/gobby.dump", b"PGDMPfixture"),
            artifact(
                &fixture.backup,
                "postgres/globals.sql",
                b"CREATE ROLE app;\n",
            ),
        ],
    );
    if case == "rows" {
        manifest.row_count_probes.insert("tasks".into(), 2);
    }
    manifest
}

fn volume(fixture: &Fixture) -> HubBackupManifest {
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let mut header = tar::Header::new_gnu();
    header.set_size(4);
    header.set_mode(0o600);
    header.set_cksum();
    archive
        .append_data(&mut header, "item", &b"data"[..])
        .unwrap();
    let bytes = archive.into_inner().unwrap().finish().unwrap();
    manifest(
        "volumes",
        json!({"volumes": ["fixture"], "source_inventories": {
            "fixture": {"members": 1, "sha256": "0".repeat(64)}
        }}),
        vec![artifact(&fixture.backup, "volumes/fixture.tar.gz", &bytes)],
    )
}

async fn qdrant_server() -> (u16, tokio::task::JoinHandle<io::Result<()>>) {
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = server.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        loop {
            let (stream, _) = server.accept().await?;
            let mut socket = BufReader::new(stream);
            let mut line = String::new();
            socket.read_line(&mut line).await?;
            let path = line.split_whitespace().nth(1).unwrap_or_default();
            let result = match path {
                "/" | "/readyz" => json!(true),
                "/collections/memory/points/count" => json!({"count": 1}),
                "/collections/memory/points/scroll" => json!({
                    "points": [{"id": 1, "vector": [1]}], "next_page_offset": null
                }),
                _ => {
                    return Err(io::Error::other(format!(
                        "unexpected fixture request {line}"
                    )));
                }
            };
            let mut content_length = 0;
            loop {
                line.clear();
                if socket.read_line(&mut line).await? == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().expect("fixture request length");
                    }
                }
            }
            let mut request_body = vec![0; content_length];
            socket.read_exact(&mut request_body).await?;
            let body = json!({"result": result, "status": "ok"});
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.to_string().len()
            );
            socket.get_mut().write_all(header.as_bytes()).await?;
        }
    });
    (port, task)
}

fn qdrant(fixture: &Fixture, points: u64, digest: &str) -> HubBackupManifest {
    manifest(
        "qdrant",
        json!({"collections": {"memory": {
            "points": points, "snapshot": "qdrant/memory.snapshot", "content_sha256": digest
        }}}),
        vec![artifact(
            &fixture.backup,
            "qdrant/memory.snapshot",
            b"synthetic snapshot",
        )],
    )
}

#[tokio::test]
async fn mismatches_fail_their_store() {
    for (case, expected) in [
        (
            "roles",
            "Scratch restore role/ACL verification failed: app (rolsuper: expected True, got False)",
        ),
        (
            "rows",
            "Scratch restore row-count verification failed: tasks (expected 2, got 1)",
        ),
        (
            "objects",
            "Scratch restore schema object verification failed: table (expected 2, got 1)",
        ),
    ] {
        let fixture = Fixture::new("owned", None);
        let error = fixture
            .verify("postgres", &postgres(&fixture, case))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }

    let fixture = Fixture::new("owned", None);
    let error = fixture
        .verify("falkordb", &falkor(&fixture, 3))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "FalkorDB restore content verification failed: fixture nodes (expected 3, got 1)"
    );

    let error = fixture
        .verify("volumes", &volume(&fixture))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Volume archive fixture content inventory differs from source"),
        "{error}"
    );

    for (points, expected) in [
        (2, "expected 2 points, got 1"),
        (1, "source content digest"),
    ] {
        let (port, server) = qdrant_server().await;
        let fixture = Fixture::new("owned", Some(port));
        let manifest = qdrant(&fixture, points, &"0".repeat(64));
        let result = fixture.verify("qdrant", &manifest).await;
        server.abort();
        if let Ok(finished) = server.await {
            finished.expect("fixture server must handle every request");
        }
        let error = result.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Qdrant restore verification failed for collection memory"),
            "{error}"
        );
        assert!(error.to_string().contains(expected), "{error}");
    }
}

#[tokio::test]
async fn matching_qdrant_snapshot_is_verified_in_its_own_container() {
    let (port, server) = qdrant_server().await;
    let fixture = Fixture::new("owned", Some(port));
    let digest = qdrant_points_digest(&[json!({"id": 1, "vector": [1]})]).unwrap();
    let result = fixture
        .verify("qdrant", &qdrant(&fixture, 1, &digest))
        .await;
    server.abort();
    if let Ok(finished) = server.await {
        finished.expect("fixture server must handle every request");
    }
    let (status, proof) = result.expect("a matching snapshot must verify");
    assert!(status.verified);
    assert_eq!(proof["points_verified"]["memory"], 1);
    assert_eq!(proof["content_digests_verified"]["memory"], digest);
    assert_eq!(fixture.calls("qdrant-mounted"), "synthetic snapshot");
    assert!(
        fixture
            .calls("calls")
            .contains(&format!("<port>\n<{CONTAINER_ID}>\n<6333/tcp>"))
    );
    assert_eq!(
        fixture.calls("removals").lines().collect::<Vec<_>>(),
        [CONTAINER_ID]
    );
}

#[tokio::test]
async fn cancellation_removes_only_the_owned_container() {
    for ownership in ["owned", "nonce"] {
        let fixture = Fixture::new(ownership, None);
        fs::write(fixture.state.path().join("block"), []).unwrap();
        let cancel = CancelSignal::new();
        let stop = async {
            let marker = fixture.state.path().join("query-started");
            while !marker.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            cancel.cancel();
        };
        let manifest = falkor(&fixture, 1);
        let (result, signalled) = tokio::join!(
            fixture.verify_until("falkordb", &manifest, &cancel),
            tokio::time::timeout(WAIT, stop),
        );
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted, "{error}");
        signalled.expect("cancel must target an in-flight verification query");
        if ownership == "owned" {
            assert_eq!(
                fixture.calls("removals").lines().collect::<Vec<_>>(),
                [CONTAINER_ID]
            );
        } else {
            assert!(fixture.calls("removals").is_empty());
            assert!(error.to_string().contains("refusing to remove"), "{error}");
        }
    }
}

#[tokio::test]
async fn foreign_containers_are_never_removed() {
    for ownership in ["id", "name", "nonce", "label", "compose", "malformed"] {
        let fixture = Fixture::new(ownership, None);
        let error = fixture
            .verify("falkordb", &falkor(&fixture, 3))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("FalkorDB restore content verification failed"),
            "{error}"
        );
        assert!(
            error.to_string().contains("refusing to remove"),
            "{ownership}: {error}"
        );
        assert!(fixture.calls("calls").contains("<inspect>"), "{ownership}");
        assert!(fixture.calls("removals").is_empty(), "{ownership}");
    }
}

#[tokio::test]
async fn own_containers_are_removed_on_failure() {
    let fixture = Fixture::new("owned", None);
    let error = fixture
        .verify("falkordb", &falkor(&fixture, 3))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("FalkorDB restore content verification failed"),
        "{error}"
    );
    assert_eq!(
        fixture.calls("removals").lines().collect::<Vec<_>>(),
        [CONTAINER_ID]
    );
}

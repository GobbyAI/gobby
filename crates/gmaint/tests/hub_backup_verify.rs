//! Verifying a hub backup in disposable containers.

#![cfg(unix)]

use std::fs;
use std::io;
use std::net::Ipv4Addr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use flate2::{Compression, write::GzEncoder};
use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_maintenance::hub_backup::integrity::file_digest;
use gobby_maintenance::hub_backup::inventory::{archive_inventory, qdrant_points_digest};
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
use tokio::net::unix::pipe::OpenOptions as PipeOptions;

const WAIT: Duration = Duration::from_secs(5);
const CONTAINER_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const NETWORK_ID: &str = "456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123";
const IMAGE_ID: &str = "sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
const SOURCE_SECRET: &str = "fixture source password";
const SOURCE_DSN: &str = "postgresql://nonexistent.invalid/fixture";
const ROLE_HASH: &str = "md5aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const FAKE_DOCKER: &str = r#"#!/bin/sh
printf '<%s>\n' "$@" >> "$FIXTURE_ROOT/calls"
case "$1" in
network)
    case "$2" in
        create)
            shift 2
            for argument do
                case "$argument" in
                    io.gobby.run-id=*) printf '%s' "${argument#*=}" > "$FIXTURE_ROOT/network-nonce" ;;
                esac
                name=$argument
            done
            printf '%s' "$name" > "$FIXTURE_ROOT/network-name"
            printf '%s\n' "$FIXTURE_NETWORK"
            ;;
        inspect)
            [ "$3" = "$FIXTURE_NETWORK" ] || exit 97
            if [ -f "$FIXTURE_ROOT/network-removed" ]; then
                printf 'Error: No such network: %s\n' "$3" >&2
                exit 1
            fi
            name=$(/bin/cat "$FIXTURE_ROOT/network-name")
            nonce=$(/bin/cat "$FIXTURE_ROOT/network-nonce")
            if [ "$FIXTURE_OWNERSHIP" = network-nonce ]; then nonce=foreign; fi
            printf '[{"Id":"%s","Name":"%s","Driver":"bridge","Internal":false,"Labels":{"io.gobby.disposable":"true","io.gobby.run-id":"%s"}}]\n' "$3" "$name" "$nonce"
            ;;
        rm)
            printf '%s\n' "$3" >> "$FIXTURE_ROOT/network-removals"
            [ "$3" = "$FIXTURE_NETWORK" ] && [ "$FIXTURE_OWNERSHIP" != network-nonce ] || exit 98
            : > "$FIXTURE_ROOT/network-removed"
            ;;
        *) exit 99 ;;
    esac
    ;;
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
    if [ -n "$FIXTURE_PORT" ]; then
        [ -n "$QDRANT__SERVICE__API_KEY" ] || exit 96
        [ "$QDRANT__TELEMETRY_DISABLED" = true ] || exit 96
        (umask 077; printf '%s' "$QDRANT__SERVICE__API_KEY" > "$FIXTURE_ROOT/qdrant-key")
    fi
    if [ "$FIXTURE_OWNERSHIP" = invalid-id ]; then
        printf 'not-a-container-id\n'
        exit 0
    fi
    printf '%s\n' "$FIXTURE_ID"
    case "$FIXTURE_OWNERSHIP" in run-failed-*) exit 1 ;; esac
    ;;
cp) ;;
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
        nonce|run-failed-nonce) nonce=other-run ;;
        label) disposable=false ;;
        compose) compose=',"com.docker.compose.project":"existing-hub"' ;;
        malformed) printf 'not JSON\n'; exit 0 ;;
    esac
    settings=
    if [ -n "$FIXTURE_PORT" ]; then
        network=$(/bin/cat "$FIXTURE_ROOT/network-name")
        ip=127.0.0.1
        extra_port=
        extra_network=
        case "$FIXTURE_OWNERSHIP" in
            public-port) ip=0.0.0.0 ;;
            extra-port) extra_port=',"6334/tcp":[{"HostIp":"127.0.0.1","HostPort":"6344"}]' ;;
            extra-network) extra_network=',"foreign":{"NetworkID":"unexpected"}' ;;
        esac
        settings=$(printf ',"NetworkSettings":{"Ports":{"6333/tcp":[{"HostIp":"%s","HostPort":"%s"}]%s},"Networks":{"%s":{"NetworkID":"%s"}%s}}' \
            "$ip" "$FIXTURE_PORT" "$extra_port" "$network" "$FIXTURE_NETWORK" "$extra_network")
    fi
    printf '[{"Id":"%s","Name":"/%s","Config":{"Labels":{"io.gobby.disposable":"%s","io.gobby.run-id":"%s"%s}}%s}]\n' \
        "$id" "$name" "$disposable" "$nonce" "$compose" "$settings"
    ;;
rm)
    for target do :; done
    printf '%s\n' "$target" >> "$FIXTURE_ROOT/removals"
    [ "$target" = "$FIXTURE_ID" ] || exit 93
    case "$FIXTURE_OWNERSHIP" in
        owned|network-nonce|run-failed-owned|public-port|extra-port|extra-network) ;;
        *) exit 93 ;;
    esac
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
        *' psql '*)
            if [ -f "$FIXTURE_ROOT/replay-error" ]; then
                printf 'replay failed: fixture source password md5aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n' >&2
                exit 1
            fi
            ;;
        *' PING '*) printf 'PONG\n' ;;
        *' GRAPH.LIST '*) printf 'fixture\n' ;;
        *' RETURN count(n)'*)
            if [ -f "$FIXTURE_ROOT/block" ]; then
                printf x > "$FIXTURE_ROOT/query-started"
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
            ("FIXTURE_NETWORK".into(), NETWORK_ID.into()),
            ("FIXTURE_OWNERSHIP".into(), ownership.into()),
            (
                "FIXTURE_PORT".into(),
                port.map_or_else(String::new, |n| n.to_string()).into(),
            ),
            ("GOBBY_TEST_PROTECT".into(), "1".into()),
            ("GOBBY_TEST_ALLOW_DOCKER".into(), "1".into()),
            ("GOBBY_FALKORDB_PASSWORD".into(), SOURCE_SECRET.into()),
            ("PGPASSWORD".into(), SOURCE_SECRET.into()),
            ("GOBBY_DATABASE_URL".into(), SOURCE_DSN.into()),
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

fn volume(fixture: &Fixture, matching: bool) -> HubBackupManifest {
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let mut header = tar::Header::new_gnu();
    header.set_size(4);
    header.set_mode(0o600);
    header.set_cksum();
    archive
        .append_data(&mut header, "item", &b"data"[..])
        .unwrap();
    let bytes = archive.into_inner().unwrap().finish().unwrap();
    let archive = artifact(&fixture.backup, "volumes/fixture.tar.gz", &bytes);
    let digest = if matching {
        archive_inventory(&fixture.backup.join(&archive.path), "fixture volume")
            .unwrap()
            .sha256
    } else {
        "0".repeat(64)
    };
    manifest(
        "volumes",
        json!({"volumes": ["fixture"], "source_inventories": {
            "fixture": {"members": 1, "sha256": digest}
        }}),
        vec![archive],
    )
}

async fn qdrant_fixture(
    ownership: &str,
) -> (
    Fixture,
    u16,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<io::Result<()>>,
) {
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = server.local_addr().unwrap().port();
    let fixture = Fixture::new(ownership, Some(port));
    let key_file = fixture.state.path().join("qdrant-key");
    let requests = Arc::new(AtomicUsize::new(0));
    let request_count = requests.clone();
    let task = tokio::spawn(async move {
        loop {
            let (stream, _) = server.accept().await?;
            request_count.fetch_add(1, Ordering::Relaxed);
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
            let mut key = None;
            loop {
                line.clear();
                if socket.read_line(&mut line).await? == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().expect("fixture request length");
                    }
                    if name.eq_ignore_ascii_case("api-key") {
                        key = Some(value.trim().to_owned());
                    }
                }
            }
            let mut request_body = vec![0; content_length];
            socket.read_exact(&mut request_body).await?;
            let expected_key = fs::read_to_string(&key_file)?;
            if key.as_deref() != Some(expected_key.as_str()) {
                socket.get_mut().write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ).await?;
                continue;
            }
            let body = json!({"result": result, "status": "ok"});
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.to_string().len()
            );
            socket.get_mut().write_all(header.as_bytes()).await?;
        }
    });
    (fixture, port, requests, task)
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
        .verify("volumes", &volume(&fixture, false))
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
        let (fixture, _, _, server) = qdrant_fixture("owned").await;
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
    let (fixture, port, requests, server) = qdrant_fixture("owned").await;
    let digest = qdrant_points_digest(&[json!({"id": 1, "vector": [1]})]).unwrap();
    let result = fixture
        .verify("qdrant", &qdrant(&fixture, 1, &digest))
        .await;
    if result.is_ok() {
        assert!(requests.load(Ordering::Relaxed) > 0);
        let unauthorized = reqwest::Client::builder()
            .no_proxy()
            .timeout(WAIT)
            .build()
            .unwrap()
            .get(format!("http://127.0.0.1:{port}/readyz"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);
    }
    server.abort();
    if let Ok(finished) = server.await {
        finished.expect("fixture server must handle every request");
    }
    let (status, proof) = result.expect("a matching snapshot must verify");
    assert!(status.verified);
    assert_eq!(proof["points_verified"]["memory"], 1);
    assert_eq!(proof["content_digests_verified"]["memory"], digest);
    assert_eq!(fixture.calls("qdrant-mounted"), "synthetic snapshot");
    let calls = fixture.calls("calls");
    assert!(calls.contains(&format!("<container>\n<inspect>\n<{CONTAINER_ID}>")));
    let key = fixture.calls("qdrant-key");
    assert!(key.len() >= 32);
    assert!(!calls.contains(&key));
    assert!(!format!("{proof:?}").contains(&key));
    assert_eq!(
        fixture.calls("removals").lines().collect::<Vec<_>>(),
        [CONTAINER_ID]
    );
    assert!(!calls.contains("<--internal>"));
    assert!(fixture.state.path().join("network-removed").exists());
    assert_isolated(&calls, NETWORK_ID, Some("127.0.0.1::6333"));
}

#[tokio::test]
async fn matching_postgres_falkor_and_volume_archives_are_verified() {
    let postgres_fixture = Fixture::new("owned", None);
    let (status, proof) = postgres_fixture
        .verify("postgres", &postgres(&postgres_fixture, "matching"))
        .await
        .expect("the matching PostgreSQL roles, rows and schema must verify");
    assert!(status.verified);
    assert_eq!(proof["roles_checked"], 1);
    assert_isolated(&postgres_fixture.calls("calls"), "none", None);

    let falkor_fixture = Fixture::new("owned", None);
    let (status, proof) = falkor_fixture
        .verify("falkordb", &falkor(&falkor_fixture, 1))
        .await
        .expect("the matching FalkorDB graph must verify");
    assert!(status.verified);
    assert_eq!(proof["graphs_verified"], 1);
    assert_isolated(&falkor_fixture.calls("calls"), "none", None);

    let volume_fixture = Fixture::new("owned", None);
    let (status, proof) = volume_fixture
        .verify("volumes", &volume(&volume_fixture, true))
        .await
        .expect("the matching volume archive must verify");
    assert!(status.verified);
    assert_eq!(
        proof["source_inventories_verified"]["fixture"]["members"],
        1
    );
    assert!(volume_fixture.calls("calls").is_empty());
}

fn assert_isolated(calls: &str, network: &str, port: Option<&str>) {
    let lines: Vec<_> = calls.lines().collect();
    let arguments = |option: &str| {
        lines
            .windows(2)
            .filter(move |pair| pair[0] == option)
            .map(|pair| pair[1])
            .collect::<Vec<_>>()
    };
    assert_eq!(arguments("<--network>"), [format!("<{network}>")]);
    assert!(lines.contains(&format!("<{IMAGE_ID}>").as_str()));
    let labels = arguments("<--label>");
    assert!(labels.contains(&"<io.gobby.disposable=true>"));
    assert!(
        labels
            .iter()
            .any(|label| label.starts_with("<io.gobby.run-id="))
    );
    let expected_ports: Vec<_> = port.into_iter().map(|port| format!("<{port}>")).collect();
    assert_eq!(arguments("<--publish>"), expected_ports);
    assert!(!calls.contains("<-p>"));
    assert!(!calls.contains("<-P>"));
    assert!(!calls.contains("<--publish-all>"));
    assert!(!calls.contains("<--volume>"));
    // Container cleanup may use rm -v for image-declared anonymous volumes.
    let run_args = calls
        .split("<run>\n")
        .nth(1)
        .unwrap()
        .split("<container>\n")
        .next()
        .unwrap();
    assert!(!run_args.contains("<-v>"));
    for mount in arguments("<--mount>") {
        assert!(mount.starts_with("<type=bind,src="), "{mount}");
        assert!(mount.ends_with(",readonly>"), "{mount}");
    }
    assert!(!calls.contains(SOURCE_SECRET));
    assert!(!calls.contains(SOURCE_DSN));
}

#[tokio::test]
async fn an_invalid_launch_identity_is_never_removed_by_name() {
    let fixture = Fixture::new("invalid-id", None);
    let error = fixture
        .verify("falkordb", &falkor(&fixture, 1))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("may remain"), "{error}");
    assert!(fixture.calls("calls").contains("<run>"));
    assert!(!fixture.calls("calls").contains("<inspect>"));
    assert!(fixture.calls("removals").is_empty());
}

#[tokio::test]
async fn a_failed_launch_settles_only_a_confirmed_container() {
    for ownership in ["run-failed-owned", "run-failed-nonce"] {
        let fixture = Fixture::new(ownership, None);
        let error = fixture
            .verify("falkordb", &falkor(&fixture, 1))
            .await
            .unwrap_err();
        assert!(fixture.calls("calls").contains("<inspect>"), "{error}");
        if ownership == "run-failed-owned" {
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
async fn a_foreign_network_is_not_removed() {
    let (fixture, _, _, server) = qdrant_fixture("network-nonce").await;
    let digest = qdrant_points_digest(&[json!({"id": 1, "vector": [1]})]).unwrap();
    let result = fixture
        .verify("qdrant", &qdrant(&fixture, 1, &digest))
        .await;
    server.abort();
    if let Ok(finished) = server.await {
        finished.expect("fixture server must handle every request");
    }
    let error = result.unwrap_err();
    assert!(error.to_string().contains("refusing to remove"), "{error}");
    assert!(fixture.calls("network-removals").is_empty());
    let calls = fixture.calls("calls");
    assert!(
        calls.contains(&format!("<network>\n<inspect>\n<{NETWORK_ID}>")),
        "{calls}"
    );
}

#[tokio::test]
async fn qdrant_refuses_unexpected_bindings_before_http() {
    for ownership in ["public-port", "extra-port", "extra-network"] {
        let (fixture, _, requests, server) = qdrant_fixture(ownership).await;
        let digest = qdrant_points_digest(&[json!({"id": 1, "vector": [1]})]).unwrap();
        let result = fixture
            .verify("qdrant", &qdrant(&fixture, 1, &digest))
            .await;
        server.abort();
        if let Ok(finished) = server.await {
            finished.expect("fixture server must handle every request");
        }
        let error = result.unwrap_err();
        assert!(
            error.to_string().contains("scratch Qdrant binding"),
            "{ownership}: {error}"
        );
        assert_eq!(requests.load(Ordering::Relaxed), 0, "{ownership}");
        assert_eq!(
            fixture.calls("removals").lines().collect::<Vec<_>>(),
            [CONTAINER_ID]
        );
    }
}

#[tokio::test]
async fn corrupt_artifacts_are_refused_before_container_start() {
    let fixture = Fixture::new("owned", None);
    let manifest = falkor(&fixture, 1);
    fs::write(
        fixture.backup.join("falkordb/dump.rdb"),
        b"changed after backup",
    )
    .unwrap();
    let error = fixture.verify("falkordb", &manifest).await.unwrap_err();
    assert!(error.to_string().contains("digest"), "{error}");
    assert!(fixture.calls("calls").is_empty());
}

#[tokio::test]
async fn postgres_globals_and_replay_errors_do_not_disclose_credentials() {
    let fixture = Fixture::new("owned", None);
    let mut manifest = postgres(&fixture, "matching");
    manifest.artifacts[1] = artifact(
        &fixture.backup,
        "postgres/globals.sql",
        format!("ALTER ROLE app PASSWORD '{ROLE_HASH}';\n").as_bytes(),
    );
    let error = fixture.verify("postgres", &manifest).await.unwrap_err();
    assert!(
        error.to_string().to_ascii_lowercase().contains("password"),
        "{error}"
    );
    assert!(!error.to_string().contains(ROLE_HASH));
    assert!(!fixture.calls("calls").contains(ROLE_HASH));

    let fixture = Fixture::new("owned", None);
    fs::write(fixture.state.path().join("replay-error"), []).unwrap();
    let error = fixture
        .verify("postgres", &postgres(&fixture, "matching"))
        .await
        .unwrap_err();
    assert!(
        error.to_string().to_ascii_lowercase().contains("globals"),
        "{error}"
    );
    for token in [ROLE_HASH, SOURCE_SECRET, SOURCE_DSN] {
        assert!(!error.to_string().contains(token));
        assert!(!fixture.calls("calls").contains(token));
    }
    assert_eq!(
        fixture.calls("removals").lines().collect::<Vec<_>>(),
        [CONTAINER_ID]
    );
}

#[tokio::test]
async fn volume_archives_cannot_escape_scratch() {
    for link_target in [None, Some("../outside"), Some("inside")] {
        let fixture = Fixture::new("owned", None);
        let mut manifest = volume(&fixture, false);
        let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o600);
        if let Some(target) = link_target {
            if target == "inside" {
                let mut regular = tar::Header::new_gnu();
                regular.set_mode(0o600);
                regular.set_size(4);
                regular.set_cksum();
                archive
                    .append_data(&mut regular, target, &b"data"[..])
                    .unwrap();
            }
            header.set_path("link").unwrap();
            header.set_size(0);
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_link_name(target).unwrap();
        } else {
            header.as_mut_bytes()[..10].copy_from_slice(b"../outside");
            header.set_size(4);
        }
        header.set_cksum();
        let body: &[u8] = if link_target.is_some() { b"" } else { b"data" };
        archive.append(&header, body).unwrap();
        let bytes = archive.into_inner().unwrap().finish().unwrap();
        manifest.artifacts[0] = artifact(&fixture.backup, "volumes/fixture.tar.gz", &bytes);
        let entries_before = fs::read_dir(fixture.state.path()).unwrap().count();
        let error = fixture.verify("volumes", &manifest).await.unwrap_err();
        assert!(
            error.to_string().contains("unsafe") || error.to_string().contains("link"),
            "{error}"
        );
        assert!(!fixture.state.path().join("outside").exists());
        assert_eq!(
            fs::read_dir(fixture.state.path()).unwrap().count(),
            entries_before
        );
    }
}

#[tokio::test]
async fn cancellation_removes_only_the_owned_container() {
    for ownership in ["owned", "nonce"] {
        let fixture = Fixture::new(ownership, None);
        fs::write(fixture.state.path().join("block"), []).unwrap();
        let marker = fixture.state.path().join("query-started");
        let fifo = tokio::process::Command::new("mkfifo")
            .arg(&marker)
            .status()
            .await
            .unwrap();
        assert!(fifo.success());
        let mut notification = PipeOptions::new().open_receiver(&marker).unwrap();
        let _keep_open = PipeOptions::new().open_sender(&marker).unwrap();
        let cancel = CancelSignal::new();
        let stop = async {
            assert_eq!(notification.read_u8().await.unwrap(), b'x');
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

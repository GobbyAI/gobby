//! The hub backup's Qdrant, FalkorDB and volume captures.

#![cfg(unix)]

use std::fs;
use std::io;
use std::net::Ipv4Addr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_maintenance::hub_backup::{falkordb, qdrant, volumes};
use gobby_maintenance::services::docker_guard::Docker;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir_in};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(5);
const API_KEY: &str = "fixture-qdrant-key";
const REDIS_SECRET: &str = "fixture; redis secret !";
const IMAGE: &str = "sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
const SERVICE_LIMITS: volumes::ColdServiceLimits = volumes::ColdServiceLimits {
    stop_grace_seconds: 12,
    restart_health_seconds: 4,
};

fn tempdir() -> io::Result<TempDir> {
    // The backup opens every component without following links. macOS puts
    // the default temp directory through /var, which is an alias of /private/var.
    tempdir_in(std::env::temp_dir().canonicalize()?)
}

struct FakeDocker {
    root: TempDir,
    environment: ProviderEnvironment,
}

impl FakeDocker {
    fn new(script: &str) -> Self {
        let root = tempdir().unwrap();
        let docker = root.path().join("docker");
        fs::write(
            &docker,
            format!(
                "#!/bin/sh\nprintf '<%s>\\n' \"$@\" >> \"$FIXTURE_ROOT/docker-argv\"\n{script}"
            ),
        )
        .unwrap();
        fs::set_permissions(docker, fs::Permissions::from_mode(0o700)).unwrap();
        let environment = ProviderEnvironment::from([
            ("PATH".into(), root.path().as_os_str().into()),
            ("FIXTURE_ROOT".into(), root.path().as_os_str().into()),
            ("GOBBY_TEST_PROTECT".into(), "1".into()),
            ("GOBBY_TEST_ALLOW_DOCKER".into(), "1".into()),
        ]);
        Self { root, environment }
    }

    fn write_executable(&self, name: &str, script: &str) {
        let path = self.root.path().join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn calls(&self, file: &str) -> String {
        fs::read_to_string(self.root.path().join(file)).unwrap()
    }

    async fn capture_falkordb(
        &self,
        destination: &Path,
        save_limit: Duration,
    ) -> io::Result<(
        Vec<gobby_maintenance::hub_backup::manifest::ArtifactRecord>,
        serde_json::Map<String, Value>,
    )> {
        let docker =
            Docker::find(&self.environment).expect("fixture-only PATH resolves fake Docker");
        falkordb::capture(
            &docker,
            &self.environment,
            destination,
            "fixture-falkor",
            save_limit,
            &CancelSignal::new(),
        )
        .await
    }
}

fn falkor_fixture(ready: bool) -> FakeDocker {
    let fake = FakeDocker::new(
        r#"case "$1" in
exec)
    shift
    [ "$1" = fixture-falkor ] || exit 50
    shift
    export GOBBY_FALKORDB_PASSWORD='fixture; redis secret !'
    [ "$1" = sh ] || exit 51
    shift
    exec /bin/sh "$@"
    ;;
cp)
    [ "$2" = fixture-falkor:/var/lib/falkordb/data/dump.rdb ] || exit 52
    printf 'synthetic RDB' > "$3"
    ;;
*) exit 53 ;;
esac
"#,
    );
    fake.write_executable(
        "redis-cli",
        r#"#!/bin/sh
printf '<%s>\n' "$@" >> "$FIXTURE_ROOT/redis-argv"
[ "$REDISCLI_AUTH" = 'fixture; redis secret !' ] || exit 54
[ "$1" = --raw ] || [ "$1" = --json ] || exit 55
case "$2" in
TIME)
    if [ -f "$FIXTURE_ROOT/clock-behind" ]; then
        /bin/rm "$FIXTURE_ROOT/clock-behind"
        printf '20\n900000\n'
    else
        printf '21\n100000\n'
    fi
    ;;
LASTSAVE)
    if [ -f "$FIXTURE_ROOT/saved" ] && [ -f "$FIXTURE_ROOT/ready" ] && [ ! -f "$FIXTURE_ROOT/stale" ]; then
        printf '21\n'
    else
        printf '20\n'
    fi
    ;;
BGSAVE)
    : > "$FIXTURE_ROOT/saved"
    printf 'Background saving started\n'
    ;;
INFO)
    if [ "$#" -eq 2 ]; then
        if [ -f "$FIXTURE_ROOT/saved" ]; then
            saves=11
            dirty=0
            if [ -f "$FIXTURE_ROOT/write-after-save" ]; then dirty=1; fi
        else
            saves=10
            dirty=0
        fi
        printf 'run_id:fixture\r\nrdb_saves:%s\r\nrdb_changes_since_last_save:%s\r\nrdb_bgsave_in_progress:0\r\nrdb_last_bgsave_status:ok\r\n' "$saves" "$dirty"
        exit 0
    fi
    [ "$3" = persistence ] || exit 56
    if [ -f "$FIXTURE_ROOT/saved" ] && [ -f "$FIXTURE_ROOT/failed" ]; then
        printf 'rdb_bgsave_in_progress:0\r\nrdb_last_bgsave_status:err\r\n'
    elif [ ! -f "$FIXTURE_ROOT/saved" ] || [ -f "$FIXTURE_ROOT/ready" ]; then
        printf 'rdb_bgsave_in_progress:0\r\nrdb_last_bgsave_status:ok\r\n'
    else
        printf 'rdb_bgsave_in_progress:1\r\nrdb_last_bgsave_status:ok\r\n'
    fi
    ;;
GRAPH.LIST) printf 'fixture graph\n' ;;
GRAPH.QUERY|GRAPH.RO_QUERY)
    [ "$3" = 'fixture graph' ] || exit 57
    case "$4" in
    'MATCH (n) RETURN count(n)') column='count(n)'; count=3 ;;
    'MATCH ()-[r]->() RETURN count(r)') column='count(r)'; count=2 ;;
    *) exit 58 ;;
    esac
    if [ "$1" = --json ]; then
        printf '[["%s"],[[%s]],["Cached execution: 0","Query internal execution time: 0.046625 milliseconds"]]\n' "$column" "$count"
    else
        [ "$5" = --compact ] || exit 57
        printf '1\n%s\n3\n%s\nCached execution: 0\nQuery internal execution time: 0.067125 milliseconds\nGraph version: 1\n' "$column" "$count"
    fi
    ;;
DBSIZE) printf '1\n' ;;
*) exit 59 ;;
esac
"#,
    );
    if ready {
        fs::write(fake.root.path().join("ready"), []).unwrap();
    }
    fake
}

fn tar_bytes(payload: &[u8]) -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(payload.len() as u64);
    header.set_mode(0o600);
    header.set_cksum();
    archive
        .append_data(&mut header, "data.bin", payload)
        .unwrap();
    archive.into_inner().unwrap()
}

fn volume_fixture(archive_payload: &[u8]) -> FakeDocker {
    let fake = FakeDocker::new(
        r#"case "$1" in
run)
    if [ -f "$FIXTURE_ROOT/require-cold" ]; then
        [ -f "$FIXTURE_ROOT/services-stopped" ] || exit 68
    fi
    shift
    ;;
ps)
    if [ ! -f "$FIXTURE_ROOT/services-stopped" ]; then
        /bin/cat "$FIXTURE_ROOT/service-id"
    elif [ -f "$FIXTURE_ROOT/foreign-mount" ]; then
        printf '%064d\n' 2
    fi
    exit 0
    ;;
stop)
    grace=12
    if [ -f "$FIXTURE_ROOT/stop-grace" ]; then read -r grace < "$FIXTURE_ROOT/stop-grace"; fi
    [ "$#" = 4 ] && [ "$2" = -t ] && [ "$3" = "$grace" ] && [ "$4" = "$(/bin/cat "$FIXTURE_ROOT/service-id")" ] || exit 69
    : > "$FIXTURE_ROOT/services-stopped"
    exit 0
    ;;
start)
    [ "$#" = 2 ] && [ "$2" = "$(/bin/cat "$FIXTURE_ROOT/service-id")" ] || exit 69
    [ ! -f "$FIXTURE_ROOT/restart-fails" ] || exit 70
    /bin/rm "$FIXTURE_ROOT/services-stopped"
    exit 0
    ;;
volume)
    [ "$2" = inspect ] && [ "$5" = fixture_data ] || exit 66
    printf 'fixture_data\n'
    exit 0
    ;;
rm)
    [ "$2" = -f ] && [ "$3" = "$(/bin/cat "$FIXTURE_ROOT/started")" ] || exit 62
    /bin/rm "$FIXTURE_ROOT/running"
    exit 0
    ;;
inspect)
    for name do :; done
    if [ -f "$FIXTURE_ROOT/service-id" ] && [ "$name" = "$(/bin/cat "$FIXTURE_ROOT/service-id")" ]; then
        if [ -f "$FIXTURE_ROOT/services-stopped" ]; then
            code=0
            if [ -f "$FIXTURE_ROOT/unclean-stop" ]; then code=137; fi
            printf '{"Running":false,"ExitCode":%s,"Health":{"Status":"unhealthy"}}\n' "$code"
        else
            health=healthy
            if [ -f "$FIXTURE_ROOT/unhealthy" ]; then health=unhealthy; fi
            printf '{"Running":true,"ExitCode":0,"Health":{"Status":"%s"}}\n' "$health"
        fi
        exit 0
    fi
    [ "$name" = "$(/bin/cat "$FIXTURE_ROOT/started")" ] || exit 63
    if [ -f "$FIXTURE_ROOT/running" ]; then
        printf '%s\n' "$name"
        exit 0
    fi
    printf 'Error response from daemon: No such container: %s\n' "$name" >&2
    exit 1
    ;;
*) exit 60 ;;
esac
destination=''
archive=''
name=''
previous=''
for arg do
    if [ "$previous" = --name ]; then name=$arg; fi
    case "$arg" in
    type=bind,src=*,dst=/backup) destination=${arg#type=bind,src=}; destination=${destination%,dst=/backup} ;;
    /backup/*) archive=${arg#/backup/} ;;
    esac
    previous=$arg
done
[ -n "$destination" ] && [ -n "$archive" ] || exit 61
if [ -f "$FIXTURE_ROOT/tar-error" ]; then
    /bin/cat "$FIXTURE_ROOT/tar-error" >&2
    exit 17
fi
case "$archive" in
*.tar.gz)
    if [ -f "$FIXTURE_ROOT/hold" ]; then
        [ -n "$name" ] || exit 64
        : > "$FIXTURE_ROOT/running"
        printf '%s\n' "$name" > "$FIXTURE_ROOT/started"
        exec /bin/sleep 30
    fi
    /bin/cat "$FIXTURE_ROOT/archive.tar.gz" > "$destination/$archive"
    ;;
*)
    /bin/ls -ld "$destination/$archive" > "$FIXTURE_ROOT/inventory-mode" || exit 65
    /bin/ls -ld "$destination" > "$FIXTURE_ROOT/staging-mode" || exit 67
    /bin/cat "$FIXTURE_ROOT/inventory.tar" > "$destination/$archive"
    ;;
esac
"#,
    );
    fs::write(fake.root.path().join("inventory.tar"), tar_bytes(b"before")).unwrap();
    let file = fs::File::create(fake.root.path().join("archive.tar.gz")).unwrap();
    let mut compressed = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
    std::io::Write::write_all(&mut compressed, &tar_bytes(archive_payload)).unwrap();
    compressed.finish().unwrap();
    fake
}

#[derive(Debug)]
struct Request {
    line: String,
    key: Option<String>,
    body: Vec<u8>,
}

type Server = JoinHandle<io::Result<Vec<Request>>>;

async fn qdrant_fixture(responses: Vec<(String, Vec<u8>)>) -> (String, Server) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        let mut stalled = Vec::new();
        for (status, response) in responses {
            let (socket, _) = listener.accept().await?;
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await?;
            let mut request = Request {
                line: line.trim_end().to_string(),
                key: None,
                body: Vec::new(),
            };
            loop {
                line.clear();
                if socket.read_line(&mut line).await? == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.trim_end().split_once(':') {
                    if name.eq_ignore_ascii_case("api-key") {
                        request.key = Some(value.trim().into());
                    }
                    if name.eq_ignore_ascii_case("content-length") {
                        let size = value.trim().parse().expect("fixture request length");
                        request.body.resize(size, 0);
                    }
                }
            }
            socket.read_exact(&mut request.body).await?;
            requests.push(request);
            if status == "stall" {
                socket
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhi")
                    .await?;
                stalled.push(socket);
                continue;
            }
            let socket = socket.get_mut();
            if status == "chunked" {
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
                    .await?;
                socket.write_all(&response).await?;
                continue;
            }
            if status == "paced" {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response.len()
                );
                socket.write_all(header.as_bytes()).await?;
                for (index, chunk) in response.chunks(response.len().div_ceil(4)).enumerate() {
                    if index > 0 {
                        tokio::time::sleep(Duration::from_millis(450)).await;
                    }
                    if socket.write_all(chunk).await.is_err() {
                        break;
                    }
                }
                continue;
            }
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            );
            socket.write_all(header.as_bytes()).await?;
            socket.write_all(&response).await?;
        }
        Ok(requests)
    });
    (url, server)
}

fn qdrant_json(result: Value) -> (String, Vec<u8>) {
    (
        "200 OK".into(),
        serde_json::to_vec(&json!({ "result": result })).unwrap(),
    )
}

fn snapshot_prefix(name: &str) -> Vec<(String, Vec<u8>)> {
    vec![
        qdrant_json(json!({ "collections": [{ "name": "memory" }] })),
        qdrant_json(json!({ "count": 0 })),
        qdrant_json(json!({ "points": [], "next_page_offset": null })),
        qdrant_json(json!({ "count": 0 })),
        qdrant_json(json!({ "name": name })),
    ]
}

#[tokio::test]
async fn foreign_snapshots_stay() {
    let root = tempdir().unwrap();
    let mut responses = snapshot_prefix("only-this-run.snapshot");
    responses[1] = qdrant_json(json!({ "count": 2 }));
    responses[2] = qdrant_json(json!({
        "points": [{"id": 1, "payload": {"label": "first"}, "vector": [0.5, 1.0]}],
        "next_page_offset": 2
    }));
    responses.insert(
        3,
        qdrant_json(json!({
            "points": [{"id": 2, "payload": {"label": "second"}, "vector": [1.0, 0.5]}],
            "next_page_offset": null
        })),
    );
    responses[4] = qdrant_json(json!({ "count": 2 }));
    responses.push(("200 OK".into(), b"synthetic snapshot".to_vec()));
    responses.push(qdrant_json(json!(true)));
    let (url, server) = qdrant_fixture(responses).await;
    let (artifacts, details) = tokio::time::timeout(
        WAIT,
        qdrant::capture(&url, Some(API_KEY), root.path(), None, &CancelSignal::new()),
    )
    .await
    .expect("snapshot capture exceeded fixture deadline")
    .expect("capture must save and remove its snapshot");
    let requests = tokio::time::timeout(WAIT, server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let expected = [
        "GET /collections HTTP/1.1",
        "POST /collections/memory/points/count HTTP/1.1",
        "POST /collections/memory/points/scroll HTTP/1.1",
        "POST /collections/memory/points/scroll HTTP/1.1",
        "POST /collections/memory/points/count HTTP/1.1",
        "POST /collections/memory/snapshots?wait=true HTTP/1.1",
        "GET /collections/memory/snapshots/only-this-run.snapshot HTTP/1.1",
        "DELETE /collections/memory/snapshots/only-this-run.snapshot?wait=true HTTP/1.1",
    ];
    assert_eq!(
        requests.iter().map(|r| r.line.as_str()).collect::<Vec<_>>(),
        expected
    );
    assert!(requests.iter().all(|r| r.key.as_deref() == Some(API_KEY)));
    let count: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(count["exact"], true);
    let second_page: Value = serde_json::from_slice(&requests[3].body).unwrap();
    assert_eq!(second_page["offset"], 2);
    assert_eq!(details["collections"]["memory"]["points"], 2);
    assert_eq!(
        details["collections"]["memory"]["content_sha256"],
        "a2fb31941979b5a553c9f71aaf212be94f3e77f6157f65b670f4e7d0ef2319c4"
    );
    assert_eq!(artifacts[0].path, "qdrant/memory.snapshot");
    assert_eq!(
        fs::read(root.path().join("qdrant/memory.snapshot")).unwrap(),
        b"synthetic snapshot"
    );
    let artifact = root.path().join(&artifacts[0].path);
    let (sha256, _) = gobby_maintenance::hub_backup::integrity::file_digest(&artifact).unwrap();
    assert_eq!(artifacts[0].sha256, sha256);
    let mode = fs::metadata(artifact).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[tokio::test]
async fn paged_qdrant_digest_matches_python_in_both_orders() {
    let first = json!({"id": 1, "payload": {"label": "first"}, "vector": [0.5, 1.0]});
    let second = json!({"id": 2, "payload": {"label": "second"}, "vector": [1.0, 0.5]});
    let expected = "a2fb31941979b5a553c9f71aaf212be94f3e77f6157f65b670f4e7d0ef2319c4";
    let in_memory = gobby_maintenance::hub_backup::inventory::qdrant_points_digest(&[
        first.clone(),
        second.clone(),
    ])
    .unwrap();
    assert_eq!(in_memory, expected);
    let fixtures = [
        vec![qdrant_json(
            json!({"points": [first.clone(), second.clone()], "next_page_offset": null}),
        )],
        vec![
            qdrant_json(json!({"points": [second], "next_page_offset": 2})),
            qdrant_json(json!({"points": [first], "next_page_offset": null})),
        ],
    ];
    for pages in fixtures {
        let root = tempdir().unwrap();
        let count = qdrant_json(json!({"count": 2}));
        let mut responses = vec![
            qdrant_json(json!({ "collections": [{ "name": "memory" }] })),
            count.clone(),
        ];
        responses.extend(pages);
        responses.extend([
            count,
            qdrant_json(json!({"name": "ours.snapshot"})),
            ("200 OK".into(), b"fixture".to_vec()),
            qdrant_json(json!(true)),
        ]);
        let (url, server) = qdrant_fixture(responses).await;
        let (_, details) = tokio::time::timeout(
            WAIT,
            qdrant::capture(&url, None, root.path(), None, &CancelSignal::new()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(details["collections"]["memory"]["content_sha256"], expected);
        let requests = tokio::time::timeout(WAIT, server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.line.contains("/points/count"))
                .count(),
            2
        );
    }
}

#[tokio::test]
async fn qdrant_oversized_page_fails_before_snapshot_creation() {
    let root = tempdir().unwrap();
    let options = qdrant::CaptureOptions {
        max_json_bytes: 128,
        ..Default::default()
    };
    let (url, server) = qdrant_fixture(vec![
        qdrant_json(json!({"collections": [{"name": "memory"}]})),
        qdrant_json(json!({"count": 1})),
        qdrant_json(json!({
            "points": [{"id": 1, "payload": "a".repeat(256), "vector": [1]}],
            "next_page_offset": null
        })),
    ])
    .await;
    let error = tokio::time::timeout(
        WAIT,
        qdrant::capture(
            &url,
            None,
            root.path(),
            Some(&options),
            &CancelSignal::new(),
        ),
    )
    .await
    .unwrap()
    .expect_err("an oversized page must fail before taking the snapshot");
    assert!(error.to_string().contains("128 byte limit"), "{error}");
    let requests = tokio::time::timeout(WAIT, server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(requests.len(), 3);
    assert!(!root.path().join("qdrant").exists());
}

#[tokio::test]
async fn qdrant_scroll_refuses_nonadvancing_offsets() {
    for offset in [2, 3] {
        let root = tempdir().unwrap();
        let (url, server) = qdrant_fixture(vec![
            qdrant_json(json!({"collections": [{"name": "memory"}]})),
            qdrant_json(json!({"count": 5})),
            qdrant_json(json!({"points": [{"id": 1}], "next_page_offset": 3})),
            qdrant_json(json!({"points": [{"id": 3}], "next_page_offset": offset})),
        ])
        .await;
        let error = tokio::time::timeout(
            WAIT,
            qdrant::capture(&url, None, root.path(), None, &CancelSignal::new()),
        )
        .await
        .unwrap()
        .expect_err("the cursor must move strictly forward");
        assert!(error.to_string().contains("did not advance"), "{error}");
        let requests = tokio::time::timeout(WAIT, server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(requests.len(), 4);
    }
}

#[tokio::test]
async fn qdrant_refuses_a_count_changed_after_scroll() {
    let root = tempdir().unwrap();
    let (url, server) = qdrant_fixture(vec![
        qdrant_json(json!({"collections": [{"name": "memory"}]})),
        qdrant_json(json!({"count": 1})),
        qdrant_json(json!({"points": [{"id": 1}], "next_page_offset": null})),
        qdrant_json(json!({"count": 2})),
    ])
    .await;
    let error = tokio::time::timeout(
        WAIT,
        qdrant::capture(&url, None, root.path(), None, &CancelSignal::new()),
    )
    .await
    .unwrap()
    .expect_err("the backup needs two agreeing exact counts");
    assert!(error.to_string().contains("count changed"), "{error}");
    let requests = tokio::time::timeout(WAIT, server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(requests.len(), 4);
}

#[tokio::test]
async fn qdrant_rejects_collection_names_with_path_components() {
    let root = tempdir().unwrap();
    let (url, server) = qdrant_fixture(vec![qdrant_json(json!({
        "collections": [{ "name": "../outside" }]
    }))])
    .await;
    let error = tokio::time::timeout(
        WAIT,
        qdrant::capture(&url, None, root.path(), None, &CancelSignal::new()),
    )
    .await
    .unwrap()
    .expect_err("the collection name must be a plain path component");
    assert!(error.to_string().contains("collection name"));
    assert_eq!(server.await.unwrap().unwrap().len(), 1);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

async fn failed_transfer(status: &str, response: Vec<u8>, expected: &str) -> io::Error {
    let root = tempdir().unwrap();
    let mut responses = snapshot_prefix("ours.snapshot");
    responses.push((status.into(), response));
    responses.push(qdrant_json(json!(true)));
    let (url, server) = qdrant_fixture(responses).await;
    let options = qdrant::CaptureOptions {
        request_timeout: Duration::from_secs(1),
        max_snapshot_bytes: if status == "stall" { 100 } else { 5 },
        ..Default::default()
    };
    let error = tokio::time::timeout(
        WAIT,
        qdrant::capture(
            &url,
            None,
            root.path(),
            Some(&options),
            &CancelSignal::new(),
        ),
    )
    .await
    .unwrap()
    .expect_err("a truncated or oversized transfer cannot become an artifact");
    assert!(error.to_string().contains(expected), "{error}");
    let requests = tokio::time::timeout(WAIT, server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        requests[6].line,
        "DELETE /collections/memory/snapshots/ours.snapshot?wait=true HTTP/1.1"
    );
    assert!(!root.path().join("qdrant/memory.snapshot").exists());
    if let Ok(entries) = fs::read_dir(root.path().join("qdrant")) {
        assert_eq!(entries.count(), 0);
    }
    error
}

#[tokio::test]
async fn qdrant_oversized_snapshot_cleans_up_both_copies() {
    let error = failed_transfer(
        "chunked",
        b"2\r\nhi\r\n6\r\nsecond\r\n0\r\n\r\n".to_vec(),
        "byte limit",
    )
    .await;
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn qdrant_snapshot_timeout_cleans_up_both_copies() {
    let error = failed_transfer("stall", Vec::new(), "timed out").await;
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
}

#[tokio::test]
async fn qdrant_snapshot_can_stream_past_the_read_timeout() {
    let root = tempdir().unwrap();
    let mut responses = snapshot_prefix("ours.snapshot");
    let expected = b"steady payload";
    responses.push(("paced".into(), expected.to_vec()));
    responses.push(qdrant_json(json!(true)));
    let (url, server) = qdrant_fixture(responses).await;
    let options = qdrant::CaptureOptions {
        request_timeout: Duration::from_secs(1),
        ..Default::default()
    };
    let (artifacts, _) = tokio::time::timeout(
        WAIT,
        qdrant::capture(
            &url,
            None,
            root.path(),
            Some(&options),
            &CancelSignal::new(),
        ),
    )
    .await
    .unwrap()
    .expect("steady snapshot traffic should outlive the per-read limit");
    assert_eq!(artifacts[0].size_bytes, expected.len() as u64);
    assert_eq!(
        fs::read(root.path().join(&artifacts[0].path)).unwrap(),
        expected
    );
    let requests = tokio::time::timeout(WAIT, server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        requests[6].line,
        "DELETE /collections/memory/snapshots/ours.snapshot?wait=true HTTP/1.1"
    );
}

#[tokio::test]
async fn qdrant_json_keeps_its_total_timeout() {
    let root = tempdir().unwrap();
    let (_, body) = qdrant_json(json!({"collections": [{"name": "memory"}]}));
    let (url, server) = qdrant_fixture(vec![("paced".into(), body)]).await;
    let options = qdrant::CaptureOptions {
        request_timeout: Duration::from_secs(1),
        ..Default::default()
    };
    let error = tokio::time::timeout(
        WAIT,
        qdrant::capture(
            &url,
            None,
            root.path(),
            Some(&options),
            &CancelSignal::new(),
        ),
    )
    .await
    .unwrap()
    .expect_err("the collection listing has a total deadline even while receiving data");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
    let requests = tokio::time::timeout(WAIT, server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(requests.len(), 1);
    assert!(!root.path().join("qdrant").exists());
}

#[tokio::test]
async fn qdrant_preserves_existing_file_and_link_target() {
    for is_link in [false, true] {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("qdrant")).unwrap();
        let destination = root.path().join("qdrant/memory.snapshot");
        let preserved = if is_link {
            let target = root.path().join("target");
            std::os::unix::fs::symlink(&target, &destination).unwrap();
            target
        } else {
            destination.clone()
        };
        fs::write(&preserved, b"keep").unwrap();
        let mut responses = snapshot_prefix("ours.snapshot");
        responses.extend([
            ("200 OK".into(), b"synthetic snapshot".to_vec()),
            qdrant_json(json!(true)),
        ]);
        let (url, server) = qdrant_fixture(responses).await;
        let result = tokio::time::timeout(
            WAIT,
            qdrant::capture(&url, None, root.path(), None, &CancelSignal::new()),
        )
        .await
        .unwrap();
        server.abort();
        assert!(
            result
                .expect_err("existing destination must be refused")
                .to_string()
                .contains("destination")
        );
        assert_eq!(fs::read(preserved).unwrap(), b"keep");
        assert_eq!(
            fs::symlink_metadata(destination).unwrap().is_symlink(),
            is_link
        );
    }
}

#[tokio::test]
async fn qdrant_rejects_snapshot_names_with_path_components() {
    let root = tempdir().unwrap();
    let (url, server) = qdrant_fixture(snapshot_prefix("../foreign.snapshot")).await;
    let error = tokio::time::timeout(
        WAIT,
        qdrant::capture(&url, Some(API_KEY), root.path(), None, &CancelSignal::new()),
    )
    .await
    .unwrap()
    .expect_err("a snapshot name with a path component must be refused");
    assert!(error.to_string().contains("snapshot name"), "{error}");
    let requests = tokio::time::timeout(WAIT, server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(requests.len(), 5);
    assert!(!error.to_string().contains(API_KEY));
    assert!(!root.path().join("qdrant/memory.snapshot").exists());
}

#[tokio::test]
async fn qdrant_refuses_redirect_and_reports_failed_snapshot_cleanup() {
    let root = tempdir().unwrap();
    let unrelated = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let status = format!(
        "302 Found\r\nLocation: http://{}/sink",
        unrelated.local_addr().unwrap()
    );
    let mut responses = snapshot_prefix("ours.snapshot");
    responses.push((status, Vec::new()));
    responses.push((
        "500 Internal Server Error".into(),
        API_KEY.as_bytes().to_vec(),
    ));
    let (url, server) = qdrant_fixture(responses).await;
    let error = tokio::time::timeout(
        WAIT,
        qdrant::capture(&url, Some(API_KEY), root.path(), None, &CancelSignal::new()),
    )
    .await
    .unwrap()
    .expect_err("snapshot download cannot follow a redirect");
    assert!(error.to_string().contains("ours.snapshot"), "{error}");
    let requests = tokio::time::timeout(WAIT, server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(requests.len(), 7);
    assert_eq!(
        requests[6].line,
        "DELETE /collections/memory/snapshots/ours.snapshot?wait=true HTTP/1.1"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), unrelated.accept())
            .await
            .is_err()
    );
    assert!(!error.to_string().contains(API_KEY));
    assert!(!root.path().join("qdrant/memory.snapshot").exists());
}

#[tokio::test]
async fn a_stuck_save_times_out() {
    let root = tempdir().unwrap();
    let fake = falkor_fixture(false);
    let error = tokio::time::timeout(
        WAIT,
        fake.capture_falkordb(root.path(), Duration::from_secs(2)),
    )
    .await
    .unwrap()
    .expect_err("a stuck BGSAVE must fail at its own limit");
    assert!(error.to_string().contains("BGSAVE"), "{error}");
    let calls = fake.calls("redis-argv");
    assert!(calls.contains("<BGSAVE>"));
    assert!(calls.contains("<persistence>"));
    assert!(!fake.calls("docker-argv").contains("<cp>"));
    assert!(!root.path().join("falkordb/dump.rdb").exists());
}

#[tokio::test]
async fn falkor_requires_both_fresh_timestamp_and_success_status() {
    for (fixture, diagnostic) in [("stale", "timed out"), ("failed", "status")] {
        let root = tempdir().unwrap();
        let fake = falkor_fixture(true);
        fs::write(fake.root.path().join(fixture), []).unwrap();
        let error = tokio::time::timeout(
            WAIT,
            fake.capture_falkordb(root.path(), Duration::from_secs(2)),
        )
        .await
        .unwrap()
        .expect_err("both freshness and successful completion are required");
        assert!(error.to_string().contains(diagnostic), "{error}");
        let calls = fake.calls("redis-argv");
        assert!(calls.contains("<BGSAVE>"));
        assert!(calls.matches("<LASTSAVE>").count() >= 2);
        assert!(!fake.calls("docker-argv").contains("<cp>"));
    }
}

#[tokio::test]
async fn store_passwords_stay_out_of_arguments() {
    let root = tempdir().unwrap();
    let fake = falkor_fixture(true);
    fs::write(fake.root.path().join("clock-behind"), []).unwrap();
    let (artifacts, details) = tokio::time::timeout(WAIT, fake.capture_falkordb(root.path(), WAIT))
        .await
        .unwrap()
        .expect("redis-cli receives its secret in the container environment");
    let host = fake.calls("docker-argv");
    let container = fake.calls("redis-argv");
    assert!(host.contains("<cp>"));
    assert!(container.contains("<fixture graph>\n<MATCH (n) RETURN count(n)>"));
    let until_save = container.split("<BGSAVE>").next().unwrap();
    assert_eq!(until_save.matches("<TIME>").count(), 2);
    assert!(!host.contains(REDIS_SECRET));
    assert!(!container.contains(REDIS_SECRET));
    assert!(!container.contains("<-a>"));
    assert!(!container.contains("<--pass>"));
    assert_eq!(artifacts[0].path, "falkordb/dump.rdb");
    assert_eq!(
        json!(details),
        json!({ "graphs": ["fixture graph"], "graph_inventory": {
            "fixture graph": { "nodes": 3, "edges": 2 }
        }, "dbsize": 1 })
    );
}

#[tokio::test]
async fn falkor_capture_rejects_writes_after_save() {
    let root = tempdir().unwrap();
    let fake = falkor_fixture(true);
    fs::write(fake.root.path().join("write-after-save"), []).unwrap();

    let result = tokio::time::timeout(WAIT, fake.capture_falkordb(root.path(), WAIT))
        .await
        .unwrap();

    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("changed during backup")
    );
}

#[tokio::test]
async fn redis_error_reply_never_copies_or_echoes_credentials() {
    let root = tempdir().unwrap();
    let fake = falkor_fixture(true);
    fake.write_executable(
        "redis-cli",
        r#"#!/bin/sh
[ "$REDISCLI_AUTH" = 'fixture; redis secret !' ] || exit 54
printf '%s\n' "$REDISCLI_AUTH" >&2
case "$2" in
INFO) printf 'run_id:fixture\r\nrdb_saves:10\r\nrdb_bgsave_in_progress:0\r\nrdb_last_bgsave_status:ok\r\n' ;;
LASTSAVE) printf '20\n' ;;
TIME) printf '21\n100000\n' ;;
BGSAVE) printf 'ERR Background save already in progress %s\n' "$REDISCLI_AUTH" ;;
*) exit 58 ;;
esac
"#,
    );
    let error = tokio::time::timeout(WAIT, fake.capture_falkordb(root.path(), WAIT))
        .await
        .unwrap()
        .expect_err("an error reply must fail even when redis-cli exits zero");
    let error = error.to_string();
    assert!(error.contains("BGSAVE"));
    assert!(!error.contains(REDIS_SECRET));
    assert!(!fake.calls("docker-argv").contains(REDIS_SECRET));
    assert!(!root.path().join("falkordb/dump.rdb").exists());
}

#[tokio::test]
async fn store_records_match_python() {
    let root = tempdir().unwrap();
    let fake = volume_fixture(b"before");
    let docker = Docker::find(&fake.environment).unwrap();
    let (artifacts, details) = tokio::time::timeout(
        WAIT,
        volumes::capture(
            &docker,
            &fake.environment,
            root.path(),
            &["fixture_data"],
            IMAGE,
            &CancelSignal::new(),
        ),
    )
    .await
    .unwrap()
    .expect("matching source and archive must produce Python-compatible records");
    assert_eq!(artifacts.len(), 1);
    assert_eq!(artifacts[0].name, "volume-fixture_data");
    assert_eq!(artifacts[0].path, "volumes/fixture_data.tar.gz");
    assert_eq!(details["volumes"], json!(["fixture_data"]));
    let inventory = &details["source_inventories"]["fixture_data"];
    assert_eq!(inventory["members"], 1);
    assert_eq!(
        inventory["sha256"],
        "dcb55a11eb553e3aa4192c0630fef70a4c79443834d2b7e4ba28e8e7558ee5b5"
    );
    let independent = gobby_maintenance::hub_backup::inventory::archive_inventory(
        &root.path().join(&artifacts[0].path),
        "synthetic volume",
    )
    .unwrap();
    assert_eq!(inventory["sha256"], independent.sha256);
    let argv = fake.calls("docker-argv");
    assert_eq!(argv.matches("<--pull>\n<never>").count(), 2);
    assert_eq!(argv.matches("<--network>\n<none>").count(), 2);
    assert_eq!(argv.matches("<--cap-drop>\n<ALL>").count(), 2);
    let tar_calls = argv.split("<run>\n").skip(1).collect::<Vec<_>>();
    assert_eq!(tar_calls.len(), 2);
    for (call, mode, target) in [
        (tar_calls[0], "cf", "/backup/inventory.tar"),
        (tar_calls[1], "czf", "/backup/archive.tar.gz"),
    ] {
        assert!(call.contains(&format!("<{mode}>\n<{target}>")), "{call}");
        assert!(
            call.contains("<--cap-drop>\n<ALL>\n<--cap-add>\n<DAC_READ_SEARCH>"),
            "{call}"
        );
        assert_eq!(call.matches("<--cap-add>\n").count(), 1, "{call}");
        assert!(call.contains("<--security-opt>\n<no-new-privileges>"));
        assert!(call.contains("<--read-only>"));
    }
    assert!(!argv.contains("docker.sock"));
    assert_eq!(argv.matches(&format!("<{IMAGE}>")).count(), 2);
    assert_eq!(
        argv.matches("<type=volume,src=fixture_data,dst=/source,readonly,volume-nocopy>")
            .count(),
        2
    );
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    assert!(fake.calls("inventory-mode").starts_with("-rw-------"));
    assert!(fake.calls("staging-mode").starts_with("drwx------"));
    assert_eq!(
        fs::read_dir(root.path().join("volumes")).unwrap().count(),
        1
    );
}

#[tokio::test]
async fn volume_archive_error_reports_exit_and_fixed_reason() {
    for (stderr, reason) in [
        ("Permission denied", "permission denied"),
        ("No space left on device", "no space left on device"),
        ("No such file or directory", "missing path"),
        ("unexpected failure", "other error"),
    ] {
        let root = tempdir().unwrap();
        let fake = volume_fixture(b"before");
        fs::write(
            fake.root.path().join("tar-error"),
            format!("tar: ./private-witness-name: {stderr}\n"),
        )
        .unwrap();
        let docker = Docker::find(&fake.environment).unwrap();
        let error = tokio::time::timeout(
            WAIT,
            volumes::capture(
                &docker,
                &fake.environment,
                root.path(),
                &["fixture_data"],
                IMAGE,
                &CancelSignal::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Docker volume archive command failed (exit 17: {reason})")
        );
    }
}

#[tokio::test]
async fn changed_volume_fails_the_source_comparison() {
    let root = tempdir().unwrap();
    let fake = volume_fixture(b"after");
    let docker = Docker::find(&fake.environment).unwrap();
    let error = tokio::time::timeout(
        WAIT,
        volumes::capture(
            &docker,
            &fake.environment,
            root.path(),
            &["fixture_data"],
            IMAGE,
            &CancelSignal::new(),
        ),
    )
    .await
    .unwrap()
    .expect_err("a different complete archive must fail comparison");
    assert!(error.to_string().contains("inventory"));
    assert_eq!(fake.calls("docker-argv").matches("<run>").count(), 2);
    assert!(!root.path().join("volumes/fixture_data.tar.gz").exists());
}

#[tokio::test]
async fn cold_volume_capture_restarts_services_even_on_failure()
-> Result<(), Box<dyn std::error::Error>> {
    let service = "a".repeat(64);
    for (fault, payload) in [
        ("", b"before".as_slice()),
        ("archive-fails", b"after".as_slice()),
        ("foreign-mount", b"before".as_slice()),
        ("restart-fails", b"before".as_slice()),
        ("restart-fails", b"after".as_slice()),
    ] {
        let root = tempdir()?;
        let fake = volume_fixture(payload);
        fs::write(fake.root.path().join("service-id"), format!("{service}\n"))?;
        fs::write(fake.root.path().join("require-cold"), [])?;
        if !fault.is_empty() {
            fs::write(fake.root.path().join(fault), [])?;
        }
        let docker = Docker::find(&fake.environment).ok_or("fake Docker was not found")?;
        let result = tokio::time::timeout(
            WAIT,
            volumes::capture_cold(
                &docker,
                &fake.environment,
                root.path(),
                &["fixture_data"],
                IMAGE,
                volumes::VolumeServices {
                    home: fake.root.path(),
                    containers: &[service.as_str()],
                    limits: SERVICE_LIMITS,
                },
                &CancelSignal::new(),
            ),
        )
        .await?;
        assert_eq!(result.is_ok(), fault.is_empty(), "{result:?}");
        if let Err(error) = result {
            let error = error.to_string();
            if fault == "foreign-mount" {
                assert!(error.contains("running container"), "{error}");
            } else {
                assert_eq!(error.contains("inventory"), payload == b"after", "{error}");
            }
            if fault == "restart-fails" {
                assert!(error.contains("restart"), "{error}");
            }
        }
        let calls = fake.calls("docker-argv");
        let stop = calls.find("<stop>").ok_or("service was never stopped")?;
        let start = calls.find("<start>").ok_or("service was never restarted")?;
        let mount_check = calls[stop..]
            .find("<ps>")
            .map(|index| index + stop)
            .ok_or("running mounts were never checked after stop")?;
        if fault == "foreign-mount" {
            assert!(!calls.contains("<run>"), "{calls}");
            assert!(mount_check < start, "{calls}");
        } else {
            let archive = calls.find("<run>").ok_or("volume was never read")?;
            assert!(
                stop < mount_check && mount_check < archive && archive < start,
                "{calls}"
            );
        }
        assert_eq!(
            fake.root.path().join("services-stopped").exists(),
            fault == "restart-fails"
        );
    }
    Ok(())
}

#[tokio::test]
async fn cold_capture_uses_the_requested_stop_grace_and_health_deadline()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempdir()?;
    let fake = volume_fixture(b"before");
    let service = "a".repeat(64);
    fs::write(fake.root.path().join("service-id"), format!("{service}\n"))?;
    fs::write(fake.root.path().join("require-cold"), [])?;
    fs::write(fake.root.path().join("stop-grace"), b"27\n")?;
    fs::write(fake.root.path().join("unhealthy"), [])?;
    let docker = Docker::find(&fake.environment).ok_or("fake Docker was not found")?;
    let error = tokio::time::timeout(
        WAIT,
        volumes::capture_cold(
            &docker,
            &fake.environment,
            root.path(),
            &["fixture_data"],
            IMAGE,
            volumes::VolumeServices {
                home: fake.root.path(),
                containers: &[service.as_str()],
                limits: volumes::ColdServiceLimits {
                    stop_grace_seconds: 27,
                    restart_health_seconds: 1,
                },
            },
            &CancelSignal::new(),
        ),
    )
    .await?
    .expect_err("an unhealthy service must exhaust the requested health deadline");
    assert!(
        error
            .to_string()
            .contains("managed containers did not become healthy"),
        "{error}"
    );
    let calls = fake.calls("docker-argv");
    assert!(calls.contains("<stop>\n<-t>\n<27>\n"), "{calls}");
    assert!(!fake.root.path().join("services-stopped").exists());
    Ok(())
}

#[tokio::test]
async fn cold_volume_capture_refuses_an_unclean_stop() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempdir()?;
    let fake = volume_fixture(b"before");
    let service = "a".repeat(64);
    fs::write(fake.root.path().join("service-id"), format!("{service}\n"))?;
    fs::write(fake.root.path().join("require-cold"), [])?;
    fs::write(fake.root.path().join("unclean-stop"), [])?;
    let docker = Docker::find(&fake.environment).ok_or("fake Docker was not found")?;
    let error = tokio::time::timeout(
        WAIT,
        volumes::capture_cold(
            &docker,
            &fake.environment,
            root.path(),
            &["fixture_data"],
            IMAGE,
            volumes::VolumeServices {
                home: fake.root.path(),
                containers: &[service.as_str()],
                limits: SERVICE_LIMITS,
            },
            &CancelSignal::new(),
        ),
    )
    .await?
    .expect_err("a killed service is not a cold backup source")
    .to_string();
    assert!(
        error.contains("unclean stop") && error.contains(&service),
        "{error}"
    );
    let calls = fake.calls("docker-argv");
    let stop = calls.find("<stop>").ok_or("service was never stopped")?;
    let start = calls.find("<start>").ok_or("service was never restarted")?;
    assert!(stop < start, "{calls}");
    assert!(
        !calls.contains("<ps>") && !calls.contains("<run>"),
        "{calls}"
    );
    assert!(!fake.root.path().join("services-stopped").exists());
    Ok(())
}

#[tokio::test]
async fn cold_capture_keeps_a_previously_killed_service_stopped()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempdir()?;
    let fake = volume_fixture(b"before");
    let service = "a".repeat(64);
    fs::write(fake.root.path().join("service-id"), format!("{service}\n"))?;
    fs::write(fake.root.path().join("require-cold"), [])?;
    fs::write(fake.root.path().join("services-stopped"), [])?;
    fs::write(fake.root.path().join("unclean-stop"), [])?;
    let docker = Docker::find(&fake.environment).ok_or("fake Docker was not found")?;
    let (artifacts, _) = tokio::time::timeout(
        WAIT,
        volumes::capture_cold(
            &docker,
            &fake.environment,
            root.path(),
            &["fixture_data"],
            IMAGE,
            volumes::VolumeServices {
                home: fake.root.path(),
                containers: &[service.as_str()],
                limits: SERVICE_LIMITS,
            },
            &CancelSignal::new(),
        ),
    )
    .await??;
    assert_eq!(artifacts.len(), 1);
    let calls = fake.calls("docker-argv");
    assert!(calls.contains("<ps>") && calls.contains("<run>"), "{calls}");
    assert!(
        !calls.contains("<stop>") && !calls.contains("<start>"),
        "{calls}"
    );
    assert!(fake.root.path().join("services-stopped").exists());
    Ok(())
}

#[tokio::test]
async fn cold_capture_refuses_zero_service_limits() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempdir()?;
    let fake = volume_fixture(b"before");
    let service = "a".repeat(64);
    fs::write(fake.root.path().join("service-id"), format!("{service}\n"))?;
    let docker = Docker::find(&fake.environment).ok_or("fake Docker was not found")?;
    for limits in [
        volumes::ColdServiceLimits {
            stop_grace_seconds: 0,
            ..SERVICE_LIMITS
        },
        volumes::ColdServiceLimits {
            restart_health_seconds: 0,
            ..SERVICE_LIMITS
        },
    ] {
        let error = volumes::capture_cold(
            &docker,
            &fake.environment,
            root.path(),
            &["fixture_data"],
            IMAGE,
            volumes::VolumeServices {
                home: fake.root.path(),
                containers: &[service.as_str()],
                limits,
            },
            &CancelSignal::new(),
        )
        .await
        .expect_err("zero cannot be a service time limit");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("positive"), "{error}");
    }
    assert!(!fake.root.path().join("docker-argv").exists());
    Ok(())
}

#[tokio::test]
async fn cancel_during_cold_volume_tar_still_restarts_services()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempdir()?;
    let service = "a".repeat(64);
    let fake = volume_fixture(b"before");
    fs::write(fake.root.path().join("service-id"), format!("{service}\n"))?;
    fs::write(fake.root.path().join("require-cold"), [])?;
    fs::write(fake.root.path().join("hold"), [])?;
    let docker = Docker::find(&fake.environment).ok_or("fake Docker was not found")?;
    let cancel = CancelSignal::new();
    let services = [service.as_str()];
    let interrupt = async {
        let running = fake.root.path().join("running");
        let reached = tokio::time::timeout(WAIT, async {
            let mut checks = tokio::time::interval(Duration::from_millis(10));
            while !running.is_file() {
                checks.tick().await;
            }
        })
        .await;
        cancel.cancel();
        reached
    };
    let (result, reached) = tokio::join!(
        volumes::capture_cold(
            &docker,
            &fake.environment,
            root.path(),
            &["fixture_data"],
            IMAGE,
            volumes::VolumeServices {
                home: fake.root.path(),
                containers: &services,
                limits: SERVICE_LIMITS,
            },
            &cancel,
        ),
        interrupt,
    );
    reached?;
    assert!(
        result
            .expect_err("archive must stop")
            .to_string()
            .contains("interrupt")
    );
    assert!(!fake.root.path().join("services-stopped").exists());
    assert!(!fake.root.path().join("running").exists());
    assert!(fake.calls("docker-argv").contains("<start>"));
    Ok(())
}

#[tokio::test]
async fn volume_cancel_removes_its_container_and_staging() {
    let root = tempdir().unwrap();
    let fake = volume_fixture(b"before");
    fs::write(fake.root.path().join("hold"), []).unwrap();
    let docker = Docker::find(&fake.environment).unwrap();
    let cancel = CancelSignal::new();
    let request_cancel = async {
        let mut readiness = tokio::time::interval(Duration::from_millis(10));
        loop {
            readiness.tick().await;
            if fake.root.path().join("started").exists() {
                cancel.cancel();
                break;
            }
        }
    };
    let capture = volumes::capture(
        &docker,
        &fake.environment,
        root.path(),
        &["fixture_data"],
        IMAGE,
        &cancel,
    );
    let result = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::pin!(capture);
        tokio::select! {
            result = &mut capture => result,
            () = request_cancel => capture.await,
        }
    })
    .await
    .unwrap();
    let error = result
        .expect_err("cancellation must fail capture")
        .to_string();
    assert!(error.contains("interrupt"), "{error}");
    assert!(!error.contains("could not"), "{error}");
    let name = fake.calls("started");
    let argv = fake.calls("docker-argv");
    assert_eq!(argv.matches("<rm>\n<-f>").count(), 1);
    assert!(argv.contains(&format!("<rm>\n<-f>\n<{}>", name.trim_end())));
    assert!(argv.contains("<inspect>"));
    assert!(!fake.root.path().join("running").exists());
    assert!(!root.path().join("volumes/fixture_data.tar.gz").exists());
    if let Ok(entries) = fs::read_dir(root.path().join("volumes")) {
        assert_eq!(entries.count(), 0);
    }
    assert!(fs::read_dir(root.path()).unwrap().count() <= 1);
}

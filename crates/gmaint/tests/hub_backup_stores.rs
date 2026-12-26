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
use tempfile::{TempDir, tempdir};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(5);
const API_KEY: &str = "fixture-qdrant-key";
const REDIS_SECRET: &str = "fixture; redis secret !";
const IMAGE: &str = "sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";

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
[ "$1" = --raw ] || exit 55
case "$2" in
LASTSAVE)
    if [ -f "$FIXTURE_ROOT/saved" ] && [ -f "$FIXTURE_ROOT/ready" ]; then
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
    [ "$3" = persistence ] || exit 56
    if [ ! -f "$FIXTURE_ROOT/saved" ] || [ -f "$FIXTURE_ROOT/ready" ]; then
        printf 'rdb_bgsave_in_progress:0\r\nrdb_last_bgsave_status:ok\r\n'
    else
        printf 'rdb_bgsave_in_progress:1\r\nrdb_last_bgsave_status:ok\r\n'
    fi
    ;;
GRAPH.LIST) printf 'fixture graph\n' ;;
GRAPH.QUERY)
    [ "$3" = 'fixture graph' ] && [ "$5" = --compact ] || exit 57
    case "$4" in
    'MATCH (n) RETURN count(n)') printf 'count(n)\n3\n' ;;
    'MATCH ()-[r]->() RETURN count(r)') printf 'count(r)\n2\n' ;;
    *) exit 58 ;;
    esac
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
run) shift ;;
*) exit 60 ;;
esac
destination=''
archive=''
for arg do
    case "$arg" in
    type=bind,src=*,dst=/backup) destination=${arg#type=bind,src=}; destination=${destination%,dst=/backup} ;;
    /backup/*) archive=${arg#/backup/} ;;
    esac
done
[ -n "$destination" ] && [ -n "$archive" ] || exit 61
case "$archive" in
*.tar.gz) /bin/cat "$FIXTURE_ROOT/archive.tar.gz" > "$destination/$archive" ;;
*) /bin/cat "$FIXTURE_ROOT/inventory.tar" > "$destination/$archive" ;;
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
            let socket = socket.get_mut();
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
        qdrant_json(json!({ "name": name })),
    ]
}

#[tokio::test]
async fn foreign_snapshots_stay() {
    let root = tempdir().unwrap();
    let mut responses = snapshot_prefix("only-this-run.snapshot");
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
    assert_eq!(details["collections"]["memory"]["points"], 0);
    assert_eq!(
        details["collections"]["memory"]["content_sha256"],
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(artifacts[0].path, "qdrant/memory.snapshot");
    assert_eq!(
        fs::read(root.path().join("qdrant/memory.snapshot")).unwrap(),
        b"synthetic snapshot"
    );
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
    let requests = tokio::time::timeout(WAIT, server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(requests.len(), 4);
    assert!(error.to_string().contains("snapshot name"));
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
    let requests = tokio::time::timeout(WAIT, server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(requests.len(), 6);
    assert_eq!(
        requests[5].line,
        "DELETE /collections/memory/snapshots/ours.snapshot?wait=true HTTP/1.1"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), unrelated.accept())
            .await
            .is_err()
    );
    assert!(error.to_string().contains("ours.snapshot"));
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
    let calls = fake.calls("redis-argv");
    assert!(calls.contains("<BGSAVE>"));
    assert!(calls.contains("<persistence>"));
    assert!(error.to_string().contains("BGSAVE"));
    assert!(!fake.calls("docker-argv").contains("<cp>"));
    assert!(!root.path().join("falkordb/dump.rdb").exists());
}

#[tokio::test]
async fn store_passwords_stay_out_of_arguments() {
    let root = tempdir().unwrap();
    let fake = falkor_fixture(true);
    let (artifacts, details) = tokio::time::timeout(WAIT, fake.capture_falkordb(root.path(), WAIT))
        .await
        .unwrap()
        .expect("redis-cli receives its secret in the container environment");
    let host = fake.calls("docker-argv");
    let container = fake.calls("redis-argv");
    assert!(host.contains("<cp>"));
    assert!(container.contains("<GRAPH.QUERY>\n<fixture graph>"));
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
async fn redis_error_reply_never_copies_or_echoes_credentials() {
    let root = tempdir().unwrap();
    let fake = falkor_fixture(true);
    fake.write_executable(
        "redis-cli",
        r#"#!/bin/sh
[ "$REDISCLI_AUTH" = 'fixture; redis secret !' ] || exit 54
printf '%s\n' "$REDISCLI_AUTH" >&2
case "$2" in
INFO) printf 'rdb_bgsave_in_progress:0\r\nrdb_last_bgsave_status:ok\r\n' ;;
LASTSAVE) printf '20\n' ;;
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
    assert_eq!(argv.matches(&format!("<{IMAGE}>")).count(), 2);
    assert_eq!(
        argv.matches("<type=volume,src=fixture_data,dst=/source,readonly>")
            .count(),
        2
    );
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    assert_eq!(
        fs::read_dir(root.path().join("volumes")).unwrap().count(),
        1
    );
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

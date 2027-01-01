use std::fs;

use crate::config_verb::{text, OperatorProgram};
use crate::sessions_verbs::cli_golden::CliGolden;

const OFFLINE: &str = "http://127.0.0.1:0";
#[cfg(unix)]
const NODE_BACKUP: &str = "{\"fixture\":\"node-only backup bytes\"}\n";

#[cfg(unix)]
async fn run_node_restore(program: &OperatorProgram) -> std::process::Output {
    let mut command = program.command(
        OFFLINE,
        None,
        &["memory", "restore", "--input", "node.jsonl"],
    );
    command.kill_on_drop(true);
    tokio::time::timeout(std::time::Duration::from_secs(10), command.output())
        .await
        .expect("node restore completes within the test budget")
        .expect("run node restore")
}

#[cfg(unix)]
fn node_restore_fixture(program: &OperatorProgram, origin: &str) -> String {
    let key = gobby_core::api_key_format::encode(&[33; 32]);
    let pin = program.home().join("hub.pem");
    fs::write(
        program.home().join("bootstrap.yaml"),
        format!(
            "datastore_mode: remote\nhub_daemon_url: {origin}\nhub_cert: {}\n\
             api_key: {key}\napi_key_id: 55a00000-0000-4000-8000-000000000001\n",
            pin.display()
        ),
    )
    .expect("write node bootstrap");
    fs::write(program.cwd().join("node.jsonl"), NODE_BACKUP).expect("write node backup");
    program.install_gdaemon("printf 'local restore was called\\n' >&2\nexit 7");
    key
}

#[cfg(unix)]
fn pinned_test_hub(program: &OperatorProgram) -> tokio_rustls::TlsAcceptor {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    use std::sync::Arc;
    use tokio_rustls::rustls::{
        crypto::ring::default_provider, pki_types::PrivatePkcs8KeyDer, ServerConfig,
    };

    let ca_key = KeyPair::generate().expect("test CA key");
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca.self_signed(&ca_key).expect("test CA");
    fs::write(program.home().join("hub.pem"), ca.pem()).expect("pin the test CA");
    let key = KeyPair::generate().expect("test hub key");
    let cert = CertificateParams::new(vec!["127.0.0.1".into()])
        .expect("test hub name")
        .signed_by(&key, &ca, &ca_key)
        .expect("test hub certificate");
    let config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .expect("test protocol versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .expect("test TLS configuration");
    tokio_rustls::TlsAcceptor::from(Arc::new(config))
}

#[cfg(unix)]
async fn read_node_upload(
    listener: &tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
    key: &str,
) -> tokio_rustls::server::TlsStream<tokio::net::TcpStream> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    let (socket, _) = listener.accept().await.expect("accept node connection");
    let mut stream = BufReader::new(tls.accept(socket).await.expect("negotiate test TLS"));
    let mut request = String::new();
    loop {
        let before = request.len();
        assert_ne!(
            stream.read_line(&mut request).await.expect("read header"),
            0
        );
        if &request[before..] == "\r\n" {
            break;
        }
    }
    let mut headers = request.lines();
    assert_eq!(
        headers.next(),
        Some("POST /api/memories/backup/restore HTTP/1.1")
    );
    let mut length = None;
    let mut authorized = false;
    for (name, value) in headers.filter_map(|line| line.split_once(':')) {
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse::<usize>().ok();
        }
        if name.eq_ignore_ascii_case("authorization") {
            authorized = value.trim() == format!("Bearer {key}");
        }
    }
    assert!(authorized, "upload uses the enrolled node credential");
    assert_eq!(length, Some(NODE_BACKUP.len()));
    let mut body = [0; NODE_BACKUP.len()];
    stream
        .read_exact(&mut body)
        .await
        .expect("read backup bytes");
    assert_eq!(body.as_slice(), NODE_BACKUP.as_bytes());
    stream.into_inner()
}

#[cfg(unix)]
#[tokio::test]
async fn node_restore_uploads_file_bytes_to_the_selected_pinned_hub() {
    use tokio::io::AsyncWriteExt;

    let program = OperatorProgram::new();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind fake hub");
    let origin = format!("https://{}", listener.local_addr().unwrap());
    let key = node_restore_fixture(&program, &origin);
    let default = program.home().join("bootstrap.yaml");
    fs::rename(&default, program.home().join("selected bootstrap.yaml"))
        .expect("move the node bootstrap to the selected path");
    fs::write(&default, "datastore_mode: local\n").expect("write a local default bootstrap");
    let tls = pinned_test_hub(&program);
    let hub = tokio::spawn(async move {
        let mut stream = read_node_upload(&listener, tls, &key).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"restored\":2}")
            .await
            .expect("send restore count");
    });
    let mut command = program.command(
        OFFLINE,
        None,
        &[
            "--config",
            "selected bootstrap.yaml",
            "memory",
            "restore",
            "--input",
            "node.jsonl",
        ],
    );
    command.kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), command.output())
        .await
        .expect("selected node restore completes within the test budget")
        .expect("run selected node restore");
    assert!(output.status.success(), "{}", text(&output.stderr));
    hub.await.expect("hub received the expected request");
    assert!(text(&output.stdout).starts_with("Restored 2 memories from "));
}

#[cfg(unix)]
#[tokio::test]
async fn node_restore_only_prints_safe_validation_details() {
    use tokio::io::AsyncWriteExt;

    const SAFE: &str = "invalid memory backup record on line 2: duplicate memory ID";
    const UNSAFE: &str = "invalid memory backup record on line 2: private memory text";
    for (detail, expected) in [
        (SAFE, SAFE),
        (UNSAFE, "Hub rejected invalid memory backup records"),
    ] {
        let program = OperatorProgram::new();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let origin = format!("https://{}", listener.local_addr().unwrap());
        let key = node_restore_fixture(&program, &origin);
        let tls = pinned_test_hub(&program);
        let body = serde_json::json!({"detail": detail}).to_string();
        let response = format!(
            "HTTP/1.1 422 Unprocessable Entity\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let hub = tokio::spawn(async move {
            read_node_upload(&listener, tls, &key)
                .await
                .write_all(response.as_bytes())
                .await
                .unwrap();
        });
        let output = run_node_restore(&program).await;
        hub.await.unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(text(&output.stderr), format!("Error: {expected}\n"));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn node_restore_reports_unknown_outcome_after_the_hub_loses_the_reply() {
    let program = OperatorProgram::new();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind fake hub");
    let origin = format!("https://{}", listener.local_addr().unwrap());
    let key = node_restore_fixture(&program, &origin);
    let tls = pinned_test_hub(&program);
    let hub = tokio::spawn(async move {
        drop(read_node_upload(&listener, tls, &key).await);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(700), listener.accept())
                .await
                .is_err(),
            "node must not retry a restore when the reply is lost"
        );
    });
    let output = run_node_restore(&program).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("outcome is unknown"));
    assert!(text(&output.stderr).contains("gobby memory list --project <project>"));
    assert!(text(&output.stderr).contains("Do not retry"));
    hub.await.expect("hub received only one upload");
}

#[cfg(unix)]
#[tokio::test]
async fn node_restore_reports_a_hub_connection_failure() {
    let program = OperatorProgram::new();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("reserve unused hub port");
    let origin = format!("https://{}", listener.local_addr().unwrap());
    drop(listener);
    let key = node_restore_fixture(&program, &origin);
    pinned_test_hub(&program);
    let output = run_node_restore(&program).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr).contains("could not reach the hub"));
    assert!(!text(&output.stderr).contains(&key));
}

#[cfg(unix)]
#[tokio::test]
async fn node_restore_refuses_plain_http_before_connecting() {
    let program = OperatorProgram::new();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind HTTP fake hub");
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let key = node_restore_fixture(&program, &origin);
    let output = run_node_restore(&program).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("HTTPS"));
    assert!(!text(&output.stderr).contains(&key));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn node_restore_preserves_missing_file_behavior_without_contacting_the_hub() {
    let program = OperatorProgram::new();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind unused hub");
    node_restore_fixture(
        &program,
        &format!("http://{}", listener.local_addr().unwrap()),
    );
    fs::remove_file(program.cwd().join("node.jsonl")).expect("remove fixture backup");

    let explicit = run_node_restore(&program).await;
    assert_eq!(explicit.status.code(), Some(1));
    assert!(text(&explicit.stderr).contains("Memory backup not found:"));

    let implicit = program.run(OFFLINE, None, &["memory", "restore"]).await;
    assert!(implicit.status.success(), "{}", text(&implicit.stderr));
    assert!(text(&implicit.stdout).starts_with("No memory backup found at "));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn restore_unknown_option_matches_the_recording_offline() {
    let golden = CliGolden::load("cli_v4_memory_restore_unknown_option").expect("restore golden");
    let args: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();
    let output = OperatorProgram::new().run(OFFLINE, None, &args).await;

    assert_eq!(
        output.status.code(),
        Some(golden.response.exit),
        "exit status"
    );
    assert_eq!(text(&output.stdout), golden.response.stdout, "stdout");
    assert_eq!(text(&output.stderr), golden.response.stderr, "stderr");
}

#[tokio::test]
async fn restore_reports_the_resolved_explicit_missing_path_offline() {
    let golden = CliGolden::load("cli_v4_memory_restore_missing_file").expect("restore golden");
    let program = OperatorProgram::new();
    let output = program
        .run(
            OFFLINE,
            None,
            &["memory", "restore", "--input", "synthetic-missing.jsonl"],
        )
        .await;
    let cwd = program.cwd().canonicalize().expect("resolve fixture cwd");
    let stderr = text(&output.stderr).replace(cwd.to_str().expect("UTF-8 cwd"), "@root:cwd@");

    assert_eq!(
        output.status.code(),
        Some(golden.response.exit),
        "exit status"
    );
    assert_eq!(text(&output.stdout), golden.response.stdout, "stdout");
    assert_eq!(stderr, golden.response.stderr, "stderr");
}

#[tokio::test]
async fn restore_missing_default_is_a_quiet_noop_offline() {
    let program = OperatorProgram::new();
    let output = program.run(OFFLINE, None, &["memory", "restore"]).await;
    let default_path = program.home().join("backups").join("memories.jsonl");
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        format!("No memory backup found at {}\n", default_path.display())
    );
    assert!(output.stderr.is_empty());

    let quiet = program
        .run(OFFLINE, None, &["memory", "restore", "-q"])
        .await;
    assert!(quiet.status.success(), "{}", text(&quiet.stderr));
    assert!(quiet.stdout.is_empty());
    assert!(quiet.stderr.is_empty());
}

#[tokio::test]
async fn restore_default_uses_the_project_marker_above_a_nested_code_index_root() {
    let program = OperatorProgram::new();
    let project = "190a0000-0000-4000-8000-000000000001";
    let project_marker = program.cwd().join(".gobby");
    let nested = program.cwd().join("nested");
    let index_marker = nested.join(".gobby");
    fs::create_dir_all(&index_marker).expect("create nested code index marker directory");
    fs::create_dir_all(&project_marker).expect("create project marker directory");
    fs::write(
        project_marker.join("project.json"),
        format!(r#"{{"id":"{project}"}}"#),
    )
    .expect("write the project marker");
    fs::write(
        index_marker.join("gcode.json"),
        r#"{"id":"190a0000-0000-4000-8000-000000000002"}"#,
    )
    .expect("write the nested code index marker");

    let output = program
        .command(OFFLINE, None, &["memory", "restore"])
        .current_dir(nested)
        .output()
        .await
        .expect("run restore from the nested root");
    let expected = program
        .home()
        .join("backups")
        .join(project)
        .join("memories.jsonl");
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        format!("No memory backup found at {}\n", expected.display())
    );
}

#[tokio::test]
async fn restore_refuses_a_non_utf8_project_marker() {
    let program = OperatorProgram::new();
    let marker = program.cwd().join(".gobby");
    fs::create_dir_all(&marker).expect("create project marker directory");
    fs::write(marker.join("project.json"), [0xff]).expect("write the non-UTF-8 marker");

    let output = program.run(OFFLINE, None, &["memory", "restore"]).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr).contains("project.json is not valid UTF-8"));
}

#[cfg(unix)]
#[tokio::test]
async fn restore_passes_the_caller_file_to_the_offline_one_shot() {
    let program = OperatorProgram::new();
    let path = program.cwd().join("synthetic-restore.jsonl");
    std::fs::write(&path, "{\"fixture\":true}\n").expect("write synthetic input");
    let resolved = path.canonicalize().expect("resolve synthetic input");
    program.install_gdaemon(
        r#"set -eu
[ "$#" = 3 ]
[ "$1" = memory-restore ]
[ "$2" = --input ]
case "$3" in
    /*/synthetic-restore.jsonl) ;;
    *) exit 9 ;;
esac
[ -f "$3" ]
printf '1\n'"#,
    );
    let output = program
        .run(
            OFFLINE,
            None,
            &["memory", "restore", "--input", "synthetic-restore.jsonl"],
        )
        .await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        format!("Restored 1 memories from {}\n", resolved.display())
    );
    assert!(output.stderr.is_empty());
}

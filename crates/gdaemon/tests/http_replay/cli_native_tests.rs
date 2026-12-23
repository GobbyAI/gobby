//! Native CLI provenance and live observation contract.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

#[cfg(unix)]
use super::cli_native::observe_native_cli;
use super::cli_native::{NativeCliTarget, NativeRun, carries, launch_native_cli};
use super::cli_observe::observe_cli;
use super::corpus::{Case, parse_case};
use super::corpus_pilot::V3_KEY_ORDER;
use super::differential::Observation;
use super::normalize::Window;
use super::{
    DriverError, PROBE_RUN_DATABASE_URL, Replay, Transports, classify, no_waivers, open_window,
    v3_case,
};

#[cfg(unix)]
const NATIVE_MODE: &str = "GOBBY_TEST_S5_NATIVE_CLI";
#[cfg(unix)]
const BINARY_ENV: &str = "GOBBY_TEST_GCLIENT_BIN";
const LOOPBACK_TARGET: &str = "http://127.0.0.1:39121";
const FIXTURE_KEY: &str = "s5-synthetic-fixture-key-sentinel";
const HELP: &str = "usage: gclient send-keys [REF] TEXT [--enter]";
const FILE: &str = "s5-native-effect.txt";
#[cfg(unix)]
const TABLE: &str = "s5_native_effect";

struct TestTarget {
    binary: PathBuf,
    endpoint: String,
    database: String,
    fixture_key: &'static str,
}

impl TestTarget {
    fn native(&self) -> NativeCliTarget {
        NativeCliTarget::new(
            self.binary.clone(),
            &self.endpoint,
            &self.database,
            self.fixture_key,
        )
    }
}

struct Run {
    observation: Observation,
    witness: Option<PathBuf>,
    sealed_home: Option<PathBuf>,
}

// With no target this is the recorded self-response, which has no native launch witness. With
// one it is the native observer's launch, whose witnessed observation must pass its check.
fn run_native(
    case: &Case,
    window: &Window,
    target: Option<&TestTarget>,
) -> Result<Run, DriverError> {
    let Some(target) = target else {
        return Ok(Run {
            observation: observe_cli(case, window, &Transports::recorded())?,
            witness: None,
            sealed_home: None,
        });
    };
    let native = target.native();
    let launched = launch_native_cli(case, window, &native)?;
    let witness = launched.witness().map(|w| w.binary().to_owned());
    let sealed_home = launched.witness().map(|w| w.sealed_home().to_owned());
    Ok(Run {
        observation: launched.into_native(case, &native)?,
        witness,
        sealed_home,
    })
}

#[cfg(unix)]
fn native_binary() -> Option<PathBuf> {
    if std::env::var_os(NATIVE_MODE).as_deref() != Some("1".as_ref()) {
        return None;
    }
    let binary = PathBuf::from(std::env::var_os(BINARY_ENV).expect(
        "required native CLI run needs GOBBY_TEST_GCLIENT_BIN from cargo build --locked -p gobby-client --bin gclient",
    ));
    assert!(
        binary.is_absolute(),
        "the candidate gclient path must be absolute"
    );
    Some(
        binary
            .canonicalize()
            .expect("candidate gclient artifact exists"),
    )
}

fn cli_case(argv: &[&str], response: Value, db: Value, side_effects: Value) -> Case {
    let (mut value, _) = v3_case("cli_schema_help.json");
    value["name"] = json!("s5_native_cli_fixture");
    value["ledger_key"] = json!(format!("CLI gobby {}", argv[0]));
    value["invocation"]["argv"] = json!(argv);
    value["invocation"]["sandbox"] = json!("live");
    value["response"] = response;
    value["db_delta"] = db;
    value["side_effects"] = side_effects;
    let value: Map<String, Value> = V3_KEY_ORDER
        .iter()
        .filter_map(|key| value.get(*key).map(|v| (key.to_string(), v.clone())))
        .collect();
    parse_case(&Value::Object(value)).expect("valid synthetic CLI case")
}

fn output(stdout: &str) -> Value {
    json!({"exit": 0, "stdout": stdout, "stderr": ""})
}

fn file_slot(recorded: Value) -> Value {
    json!({
        "channel": "cli_files_write",
        "match": {"root": "cwd", "glob": FILE},
        "normalizers": {},
        "recorded": recorded,
    })
}

fn row_slot(added: Value) -> Value {
    json!({
        "table": TABLE,
        "key": ["id"],
        "columns": ["id", "name"],
        "normalizers": {},
        "order": "set",
        "recorded": {"added": added, "removed": [], "changed": []},
    })
}

#[cfg(unix)]
fn fixture_key_is_private(run: &Run, target: &TestTarget) {
    let observation = &run.observation;
    for value in [
        &observation.response["stdout"],
        &observation.response["stderr"],
    ] {
        assert!(
            !value
                .as_str()
                .unwrap_or_default()
                .contains(target.fixture_key)
        );
    }
    assert!(!format!("{observation:?}").contains(target.fixture_key));
    let evidence = json!({
        "response": observation.response,
        "db_delta": observation.db_delta,
        "side_effects": observation.side_effects,
    })
    .to_string();
    assert!(!evidence.contains(target.fixture_key));
}

#[cfg(unix)]
fn assert_sealed_launch(run: &Run, target: &TestTarget) {
    assert_eq!(run.witness.as_deref(), Some(target.binary.as_path()));
    let home = run
        .sealed_home
        .as_deref()
        .expect("native launch retains private home metadata");
    assert!(
        !home.exists(),
        "the sealed home must be removed before returning"
    );
    assert!(!home.join("bootstrap.yaml").exists());
    fixture_key_is_private(run, target);
}

// Native classification of an observation no native child produced: the witness check must
// refuse it before classification.
fn classify_candidate(
    case: &Case,
    run: &Run,
    window: &Window,
    target: &TestTarget,
) -> Result<Replay, DriverError> {
    assert!(run.witness.is_none(), "only unwitnessed runs reach here");
    let observation =
        NativeRun::unwitnessed(run.observation.clone()).into_native(case, &target.native())?;
    classify(case, &no_waivers(), &observation, window)
}

#[test]
fn native_cli_requires_a_run_witness() {
    let case = cli_case(
        &["help", "send-keys"],
        output(HELP),
        json!([row_slot(json!([{"id": 2, "name": "fixture"}]))]),
        json!([file_slot(json!([{"change": "created", "path": FILE}]))]),
    );
    let window = open_window();
    let recorded = run_native(&case, &window, None).expect("recorded self-replay");
    assert!(recorded.witness.is_none());
    assert!(
        matches!(
            classify(&case, &no_waivers(), &recorded.observation, &window),
            Ok(Replay::Match)
        ),
        "the self-response is deliberately a perfect fixture match",
    );
    let dir = tempfile::tempdir().expect("artifact directory");
    let target = make_target(
        &dir.path().join("unbuilt-gclient"),
        LOOPBACK_TARGET,
        PROBE_RUN_DATABASE_URL,
    );
    let native = classify_candidate(&case, &recorded, &window, &target);
    assert!(
        matches!(&native, Err(DriverError::Shape(detail)) if detail.contains("witness")),
        "recorded self-response cannot be a native match: {native:?}"
    );
}

#[test]
#[cfg(unix)]
fn native_cli_runs_checkout_gclient() {
    let Some(binary) = native_binary() else {
        return;
    };
    let database =
        crate::fixture_database::empty_database().expect("native CLI requires the isolated hub");
    let target = TestTarget {
        binary,
        endpoint: LOOPBACK_TARGET.into(),
        database: database.url().into(),
        fixture_key: FIXTURE_KEY,
    };
    let case = cli_case(&["help", "send-keys"], output(""), json!([]), json!([]));
    let window = open_window();
    let run = run_native(&case, &window, Some(&target)).expect("launch candidate gclient");
    assert_eq!(run.observation.response["exit"], 0);
    let observed =
        observe_native_cli(&case, &window, &target.native()).expect("observe candidate gclient");
    assert_eq!(observed.response, run.observation.response);
    assert!(
        run.observation.response["stdout"]
            .as_str()
            .is_some_and(|s| s.starts_with(HELP))
    );
    assert_sealed_launch(&run, &target);
}

#[test]
fn native_cli_does_not_fallback_when_artifact_is_missing() {
    let dir = tempfile::tempdir().expect("artifact directory");
    let target = TestTarget {
        binary: dir.path().join("missing-gclient"),
        endpoint: LOOPBACK_TARGET.into(),
        database: PROBE_RUN_DATABASE_URL.into(),
        fixture_key: FIXTURE_KEY,
    };
    let case = cli_case(&["help", "send-keys"], output(""), json!([]), json!([]));
    let result = run_native(&case, &open_window(), Some(&target));
    #[cfg(unix)]
    assert!(
        matches!(
            result,
            Err(DriverError::MissingCli { path, .. }) if path == target.binary
        ),
        "a missing checkout artifact must be a typed failure before a fallback launches"
    );
    #[cfg(not(unix))]
    {
        let Err(error) = result else {
            panic!("an unsupported native launch must never use the recording");
        };
        assert!(matches!(error, DriverError::UnsupportedSealedCli));
        assert_eq!(error.to_string(), "sealed live CLI replay requires Unix");
        assert_eq!(format!("{error:?}"), "UnsupportedSealedCli");
    }
}

fn make_target(binary: &Path, endpoint: &str, database: &str) -> TestTarget {
    TestTarget {
        binary: binary.to_owned(),
        endpoint: endpoint.into(),
        database: database.into(),
        fixture_key: FIXTURE_KEY,
    }
}

#[test]
#[cfg(unix)]
fn native_cli_rejects_foreign_endpoint_and_authority_overrides() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("probe directory");
    let binary = dir.path().join("launch-probe");
    let marker = binary.with_extension("started");
    // The negative probe only records a process start. It cannot connect to any endpoint.
    std::fs::write(&binary, "#!/bin/sh\n: > \"${0}.started\"\n").expect("probe script");
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700))
        .expect("executable probe");
    let window = open_window();
    let help = cli_case(&["help", "send-keys"], output(""), json!([]), json!([]));
    let mut failures = Vec::new();
    let mut check = |label, case: &Case, target: &TestTarget, required_text: &str| {
        let result = run_native(case, &window, Some(target));
        let refused = match result {
            Err(DriverError::Shape(detail)) => {
                detail.contains(required_text) && !detail.contains(FIXTURE_KEY)
            }
            _ => false,
        };
        let started = marker.exists();
        if started {
            std::fs::remove_file(&marker).expect("reset launch probe");
        }
        if !refused || started {
            failures.push((label, refused, started));
        }
    };
    for (label, url) in [
        ("60887", "http://127.0.0.1:60887"),
        ("60888", "http://127.0.0.1:60888"),
        ("60889", "http://127.0.0.1:60889"),
        ("off-loopback", "http://192.0.2.7:39121"),
    ] {
        let target = make_target(&binary, url, PROBE_RUN_DATABASE_URL);
        let reason = if label == "off-loopback" {
            "loopback host"
        } else {
            "operator daemon"
        };
        check(label, &help, &target, reason);
    }
    let target = make_target(
        &binary,
        LOOPBACK_TARGET,
        "postgresql://127.0.0.1:60892/outside-fixture",
    );
    check(
        "non-run database",
        &help,
        &target,
        "per-run harness database",
    );
    let target = make_target(&binary, LOOPBACK_TARGET, PROBE_RUN_DATABASE_URL);
    for (label, args, option) in [
        (
            "URL separated",
            &["--daemon-url", "http://127.0.0.1:60887"][..],
            "--daemon-url",
        ),
        (
            "URL equals",
            &["--daemon-url=http://127.0.0.1:60887"][..],
            "--daemon-url",
        ),
        (
            "token separated",
            &["--token-file", "override.token"][..],
            "--token-file",
        ),
        (
            "token equals",
            &["--token-file=override.token"][..],
            "--token-file",
        ),
    ] {
        let mut argv = vec!["help", "send-keys"];
        argv.extend_from_slice(args);
        let case = cli_case(&argv, output(""), json!([]), json!([]));
        check(label, &case, &target, option);
    }
    assert!(
        failures.is_empty(),
        "refusal or pre-spawn check failed: {failures:?}"
    );
}

#[cfg(unix)]
fn setup_effect_table(database: &str) {
    postgres::Client::connect(database, postgres::NoTls)
        .expect("connect to isolated run database")
        .batch_execute("CREATE TABLE s5_native_effect (id integer PRIMARY KEY, name text NOT NULL)")
        .expect("create fixture effect table");
}

#[test]
#[cfg(unix)]
fn native_cli_does_not_echo_expected_file_or_row_changes() {
    let Some(binary) = native_binary() else {
        return;
    };
    let db =
        crate::fixture_database::empty_database().expect("native CLI requires the isolated hub");
    setup_effect_table(db.url());
    let target = make_target(&binary, LOOPBACK_TARGET, db.url());
    let window = open_window();
    let bare = cli_case(&["help", "send-keys"], output(""), json!([]), json!([]));
    let baseline = run_native(&bare, &window, Some(&target)).expect("unmodified help observation");
    assert_eq!(baseline.observation.response["exit"], 0);
    let stdout = baseline.observation.response["stdout"]
        .as_str()
        .expect("help stdout");
    assert!(stdout.starts_with(HELP));

    for (row, file, expected_pointer) in [
        (
            json!([]),
            json!([{"path": FILE, "change": "created"}]),
            "side_effects",
        ),
        (json!([{"id": 2, "name": "ghost"}]), json!([]), "db_delta"),
    ] {
        let case = cli_case(
            &["help", "send-keys"],
            output(stdout),
            json!([row_slot(row)]),
            json!([file_slot(file)]),
        );
        let run = run_native(&case, &window, Some(&target)).expect("observe real help output");
        assert_eq!(run.observation.response, baseline.observation.response);
        assert_eq!(
            run.observation.db_delta,
            vec![json!({"added": [], "removed": [], "changed": []})]
        );
        assert_eq!(run.observation.side_effects, vec![json!([])]);
        let verdict = classify(&case, &no_waivers(), &run.observation, &window);
        assert!(
            matches!(&verdict, Ok(Replay::Diff {pointer}) if pointer.contains(expected_pointer)),
            "{verdict:?}"
        );
        assert_sealed_launch(&run, &target);
    }
}

#[test]
#[cfg(unix)]
fn native_cli_declared_channel_without_live_collector_fails_closed() {
    let Some(binary) = native_binary() else {
        return;
    };
    let db =
        crate::fixture_database::empty_database().expect("native CLI requires the isolated hub");
    let target = make_target(&binary, LOOPBACK_TARGET, db.url());
    let case = cli_case(
        &["help", "send-keys"],
        output(""),
        json!([]),
        json!([{
            "channel": "stub_calls", "match": {"stubs": ["probe"]},
            "normalizers": {}, "recorded": [{"tool": "probe"}],
        }]),
    );
    assert!(matches!(
        run_native(&case, &open_window(), Some(&target)),
        Err(DriverError::Shape(ref detail)) if detail.contains("no live capture") && detail.contains("stub_calls")
    ));
}
#[cfg(unix)]
type FixtureSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

#[cfg(unix)]
async fn receive_fixture_message(socket: &mut FixtureSocket) -> Value {
    use futures_util::StreamExt as _;

    let frame = socket
        .next()
        .await
        .expect("one fixture frame")
        .expect("read fixture frame");
    let payload = frame.into_text().expect("fixture JSON text frame");
    serde_json::from_str(&payload).expect("fixture JSON message")
}

#[cfg(unix)]
fn apply_fixture_effects(cwd: PathBuf, temp_parent: &Path, port: u16, database: &str) {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    assert_eq!(cwd.canonicalize().expect("armed cwd exists"), cwd);
    let root = cwd.parent().expect("sealed sandbox root");
    assert_eq!(cwd.file_name().and_then(|name| name.to_str()), Some("cwd"));
    assert_eq!(root.parent(), Some(temp_parent));
    assert!(
        root.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| { name.starts_with("gobby-cli-sandbox-") })
    );
    let bootstrap = root.join("home/bootstrap.yaml");
    let metadata = bootstrap
        .symlink_metadata()
        .expect("sealed bootstrap exists at launch");
    assert!(metadata.is_file());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    let configured = gobby_core::bootstrap::read_hub_database_bootstrap_file(&bootstrap)
        .ok()
        .flatten()
        .expect("sealed bootstrap readable");
    assert_eq!(configured.daemon_port, port, "sandbox belongs to this peer");
    assert!(
        configured.database_url.as_deref() == Some(database),
        "sandbox belongs to this run DB"
    );
    assert!(
        configured.api_key.as_deref() == Some(FIXTURE_KEY),
        "fixture key staged at launch"
    );

    // The armed directory is the only request-derived input. The destination and SQL are fixed.
    let mut file = std::fs::File::create_new(cwd.join(FILE)).expect("create one fixture file");
    file.write_all(b"fixture\n").expect("write fixture content");
    let inserted = postgres::Client::connect(database, postgres::NoTls)
        .expect("connect fixture DB")
        .execute(
            "INSERT INTO s5_native_effect (id, name) VALUES (2, 'fixture')",
            &[],
        )
        .expect("insert fixture row");
    assert_eq!(inserted, 1);
}

#[cfg(unix)]
async fn fixture_peer(listener: tokio::net::TcpListener, database: String) -> usize {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::{
        Message,
        handshake::server::{Request, Response},
    };

    let port = listener
        .local_addr()
        .expect("fixture listener address")
        .port();
    let (stream, _) = listener
        .accept()
        .await
        .expect("accept one gclient connection");
    let want_bearer = format!("Bearer {FIXTURE_KEY}");
    #[expect(
        clippy::result_large_err,
        reason = "tungstenite fixes the handshake callback error type"
    )]
    let mut socket =
        tokio_tungstenite::accept_hdr_async(stream, |request: &Request, response: Response| {
            assert_eq!(request.uri().path(), "/ws");
            assert!(
                request
                    .headers()
                    .get("authorization")
                    .is_some_and(|value| value == want_bearer.as_str()),
                "gclient must send the staged fixture key"
            );
            Ok(response)
        })
        .await
        .expect("fixture WebSocket upgrade");
    // A connecting gclient subscribes to its gated events and waits for the confirmation. A numeric
    // pane reference needs no workspace snapshot, so its one request follows.
    let subscribe = receive_fixture_message(&mut socket).await;
    assert_eq!(subscribe["type"], "subscribe");
    let confirmed = json!({
        "type": "subscribe_success",
        "request_id": subscribe["request_id"],
        "events": subscribe["events"],
    });
    socket
        .send(Message::Text(confirmed.to_string().into()))
        .await
        .expect("fixture subscribe confirmation");

    let request = receive_fixture_message(&mut socket).await;
    assert_eq!(request["type"], "workspace_op");
    assert_eq!(request["op"], "tab.rename");
    let cwd = PathBuf::from(
        request["title"]
            .as_str()
            .expect("title contains the expanded cwd"),
    );
    let temp_parent = std::env::temp_dir()
        .canonicalize()
        .expect("canonical test temp parent");
    tokio::task::spawn_blocking(move || apply_fixture_effects(cwd, &temp_parent, port, &database))
        .await
        .expect("validated fixture effects");
    let reply = json!({
        "type": "workspace_op",
        "request_id": request["request_id"],
        "op": "tab.rename",
        "result": null,
    });
    socket
        .send(Message::Text(reply.to_string().into()))
        .await
        .expect("fixture reply");
    while let Some(frame) = socket.next().await {
        match frame {
            Ok(message) if message.is_text() || message.is_binary() => {
                panic!("gclient sent an unexpected second request");
            }
            Ok(message) if message.is_close() => break,
            Err(_) => break,
            _ => {}
        }
    }
    1
}

#[cfg(unix)]
fn run_connected(binary: &Path, false_argv: bool) -> Result<Replay, DriverError> {
    let db =
        crate::fixture_database::empty_database().expect("native CLI requires the isolated hub");
    setup_effect_table(db.url());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fixture runtime");
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fixture peer");
        let endpoint = format!("http://{}", listener.local_addr().expect("fixture address"));
        let target = make_target(binary, &endpoint, db.url());
        let mut effects = vec![file_slot(json!([{"change": "created", "path": FILE}]))];
        if false_argv {
            effects.push(json!({
                "channel": "external_argv", "match": {"tools": ["launchctl"]},
                "normalizers": {}, "recorded": [{"tool": "launchctl", "argv": ["list"]}],
            }));
        }
        let case = cli_case(
            &["title", "0:0:0", "@root:cwd@"],
            // gclient prints the op's JSON result, which the fixture peer replies as null.
            output("null\n"),
            json!([row_slot(json!([{"id": 2, "name": "fixture"}]))]),
            json!(effects),
        );
        let window = open_window();
        let database = db.url().to_owned();
        let peer = tokio::spawn(async move {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                fixture_peer(listener, database),
            )
            .await
        });
        let (run, case, target, window) = tokio::task::spawn_blocking(move || {
            let run =
                run_native(&case, &window, Some(&target)).expect("launch gclient title fixture");
            (run, case, target, window)
        })
        .await
        .expect("sealed gclient completed");
        assert_eq!(
            run.observation.response["exit"], 0,
            "gclient title requires staged fixture authority"
        );
        assert_eq!(
            peer.await
                .expect("fixture peer ran")
                .expect("one request completed"),
            1
        );
        assert_eq!(
            run.observation.db_delta[0]["added"],
            json!([{"id": 2, "name": "fixture"}])
        );
        assert_eq!(
            run.observation.side_effects[0],
            json!([{"change": "created", "path": FILE}])
        );
        if false_argv {
            assert_eq!(run.observation.side_effects[1], json!([]));
        }
        assert_sealed_launch(&run, &target);
        classify(&case, &no_waivers(), &run.observation, &window)
    })
}

#[test]
#[cfg(unix)]
fn native_cli_observes_both_effects_after_one_real_request() {
    let Some(binary) = native_binary() else {
        return;
    };
    let verdict = run_connected(&binary, false);
    assert!(matches!(verdict, Ok(Replay::Match)), "{verdict:?}");
}

#[test]
#[cfg(unix)]
fn native_external_argv_is_observed_from_the_child_stub_log() {
    let Some(binary) = native_binary() else {
        return;
    };
    let verdict = run_connected(&binary, true);
    assert!(
        matches!(&verdict, Ok(Replay::Diff {pointer}) if pointer.contains("side_effects")),
        "{verdict:?}"
    );
}

#[test]
fn native_target_debug_shows_neither_its_key_nor_its_database_credentials() {
    let target = NativeCliTarget::new(
        PathBuf::from("gclient"),
        LOOPBACK_TARGET,
        PROBE_RUN_DATABASE_URL,
        FIXTURE_KEY,
    );
    let shown = format!("{target:?}");
    assert!(!shown.contains(FIXTURE_KEY), "{shown}");
    assert!(!shown.contains("gobby_test:gobby_test"), "{shown}");
    assert!(!shown.contains("gobby_harness_"), "{shown}");
}

#[test]
fn an_observation_carries_a_key_that_json_would_escape_in_any_decoded_string() {
    let key = "s5\"quoted\\key";
    let observation = |response: Value, db_delta: Value, side_effects: Value| Observation {
        response,
        db_delta: vec![db_delta],
        side_effects: vec![side_effects],
    };
    let clean = observation(json!({"stdout": "ok"}), json!({"added": []}), json!([]));
    assert!(!carries(&clean, key));
    for leaked in [
        observation(
            json!({"stdout": format!("token {key}")}),
            json!({}),
            json!([]),
        ),
        observation(
            json!({}),
            json!({"added": [Map::from_iter([(key.to_owned(), json!(1))])]}),
            json!([]),
        ),
        observation(json!({}), json!({}), json!([{"argv": ["x", key]}])),
    ] {
        assert!(carries(&leaked, key), "{leaked:?}");
    }
}

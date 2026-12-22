use super::*;
use crate::config::FalkorConfig;
use crate::degradation::ServiceState;
use anyhow::anyhow;
use serde_json::json;
use std::io::{ErrorKind, Read};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

struct FakeGraphClient;

fn test_config() -> FalkorConfig {
    FalkorConfig {
        host: "127.0.0.1".to_string(),
        port: 1,
        password: None,
    }
}

#[test]
fn with_graph_degradation_contract() {
    let default = vec!["default".to_string()];
    let missing = with_graph::<Vec<String>>(None, "consumer_graph", default.clone(), |_| {
        unreachable!("missing config should not construct a client")
    })
    .expect("missing config should degrade");
    assert_eq!(missing, (default.clone(), ServiceState::NotConfigured));

    let unreachable = with_graph_client(
        Some(&test_config()),
        "consumer_graph",
        default.clone(),
        |_config, _graph_name| Err(anyhow!("connection refused")),
        |_client: &mut FakeGraphClient| Ok(vec!["value".to_string()]),
    )
    .expect("connection failure should degrade");
    assert!(matches!(
        unreachable,
        (value, ServiceState::Unreachable { ref message })
            if value == default && message.contains("connection refused")
    ));

    let available = with_graph_client(
        Some(&test_config()),
        "consumer_graph",
        default.clone(),
        |_config, _graph_name| Ok(FakeGraphClient),
        |_client| Ok(vec!["value".to_string()]),
    )
    .expect("successful closure should return available state");
    assert_eq!(
        available,
        (vec!["value".to_string()], ServiceState::Available)
    );

    let propagated = with_graph_client(
        Some(&test_config()),
        "consumer_graph",
        default,
        |_config, _graph_name| Ok(FakeGraphClient),
        |_client| Err::<Vec<String>, _>(anyhow!("query failed")),
    );
    assert_eq!(
        propagated
            .expect_err("closure error should propagate")
            .to_string(),
        "query failed"
    );
}

#[test]
fn escapes_graph_tokens() {
    assert_eq!(escape_label("Node`Label"), "`Node``Label`");
    assert_eq!(escape_rel_type("REL`OUT"), "`REL``OUT`");
    assert_eq!(escape_property("line`start"), "`line``start`");
    assert_eq!(
        escape_string("module\\path'symbol"),
        "'module\\\\path\\'symbol'"
    );
}

#[test]
fn no_domain_labels_in_adapter() {
    let source = include_str!("../falkor.rs");
    let forbidden = [
        ["Code", "Symbol"].concat(),
        ["CA", "LLS"].concat(),
        ["IM", "PORTS"].concat(),
        ["Wiki", "Doc"].concat(),
        ["LINKS", "_TO"].concat(),
    ];

    for token in forbidden {
        assert!(!source.contains(&token), "{token} leaked into adapter");
    }
}

#[test]
fn graph_unavailable_is_not_empty_success() {
    let unavailable = with_graph_client(
        Some(&test_config()),
        "consumer_graph",
        Vec::<Row>::new(),
        |_config, _graph_name| Err(anyhow!("dial tcp failed")),
        |_client: &mut FakeGraphClient| Ok(vec![Row::new()]),
    )
    .expect("connection failure should degrade");

    assert!(matches!(
        unavailable,
        (rows, ServiceState::Unreachable { .. }) if rows.is_empty()
    ));

    let empty_success = with_graph_client(
        Some(&test_config()),
        "consumer_graph",
        vec![Row::new()],
        |_config, _graph_name| Ok(FakeGraphClient),
        |_client| Ok(Vec::<Row>::new()),
    )
    .expect("successful empty query should be available");

    assert_eq!(empty_success, (Vec::<Row>::new(), ServiceState::Available));
}

#[test]
fn graph_name_is_consumer_supplied() {
    let mut selected_graph = None;
    let result = with_graph_client(
        Some(&test_config()),
        "consumer_graph",
        (),
        |_config, graph_name| {
            selected_graph = Some(graph_name.to_string());
            Ok(FakeGraphClient)
        },
        |_client| Ok(()),
    )
    .expect("graph selection should succeed");

    assert_eq!(result, ((), ServiceState::Available));
    assert_eq!(selected_graph.as_deref(), Some("consumer_graph"));

    let source = include_str!("../falkor.rs");
    let code_graph_name = ["gobby", "_code"].concat();
    assert!(
        !source.contains(&code_graph_name),
        "adapter must not hardcode a consumer graph name"
    );
}

#[test]
fn compact_response_parses_scalar_rows() {
    let rows = parse_compact_response(RedisValue::Array(vec![
        header(&["name", "count", "ratio", "flag", "missing"]),
        RedisValue::Array(vec![RedisValue::Array(vec![
            typed(2, bulk("alpha")),
            typed(3, RedisValue::Int(42)),
            typed(5, bulk("1.5")),
            typed(4, bulk("true")),
        ])]),
        stats(),
    ]))
    .expect("scalar compact response should parse");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("name"), Some(&json!("alpha")));
    assert_eq!(rows[0].get("count"), Some(&json!(42)));
    assert_eq!(rows[0].get("ratio"), Some(&json!(1.5)));
    assert_eq!(rows[0].get("flag"), Some(&json!(true)));
    assert_eq!(rows[0].get("missing"), Some(&Value::Null));
}

#[test]
fn compact_response_parses_empty_stat_only_writes() {
    let stat_only = parse_compact_response(RedisValue::Array(vec![stats()]))
        .expect("stat-only response should parse");
    assert!(stat_only.is_empty());

    let header_only = parse_compact_response(RedisValue::Array(vec![header(&["value"]), stats()]))
        .expect("header+stats response should parse");
    assert!(header_only.is_empty());
}

#[test]
fn compact_response_parses_arrays_and_maps() {
    let nested = typed(
        10,
        RedisValue::Array(vec![
            bulk("name"),
            typed(2, bulk("inner")),
            bulk("values"),
            typed(
                6,
                RedisValue::Array(vec![
                    typed(3, RedisValue::Int(7)),
                    typed(1, RedisValue::Nil),
                ]),
            ),
        ]),
    );
    let rows = parse_compact_response(RedisValue::Array(vec![
        header(&["payload"]),
        RedisValue::Array(vec![RedisValue::Array(vec![nested])]),
        stats(),
    ]))
    .expect("nested compact response should parse");

    assert_eq!(
        rows[0].get("payload"),
        Some(&json!({
            "name": "inner",
            "values": [7, null]
        }))
    );
}

#[test]
fn compact_response_returns_server_errors() {
    let response =
        redis::parse_redis_value(b"-ERR syntax error near RETURN\r\n").expect("RESP error");
    let error = parse_compact_response(response).expect_err("server error should fail");

    assert!(error.to_string().contains("syntax error near RETURN"));
}

#[test]
fn compact_response_decodes_float_vectors() {
    let rows = parse_compact_response(RedisValue::Array(vec![
        header(&["embedding"]),
        RedisValue::Array(vec![RedisValue::Array(vec![typed(
            12,
            RedisValue::Array(vec![
                RedisValue::BulkString(b"0.12345679104328156".to_vec()),
                RedisValue::Double(-0.25),
                RedisValue::BulkString(b"inf".to_vec()),
            ]),
        )])]),
        stats(),
    ]))
    .expect("parse compact vector reply");
    assert_eq!(
        rows[0]["embedding"],
        serde_json::json!([f64::from(0.123_456_79_f32), -0.25, null])
    );
}

#[test]
fn compact_response_returns_diagnostics_for_unsupported_markers() {
    let rows = parse_compact_response(RedisValue::Array(vec![
        header(&["node"]),
        RedisValue::Array(vec![RedisValue::Array(vec![typed(
            8,
            RedisValue::Array(vec![]),
        )])]),
        stats(),
    ]))
    .expect("unsupported markers should parse as diagnostics");

    let diagnostic = rows[0]
        .get("node")
        .and_then(Value::as_str)
        .expect("node marker should return diagnostic string");
    assert!(diagnostic.contains("unsupported FalkorDB graph value marker 8 (node)"));
}

#[test]
fn nonresponsive_socket_setup_is_bounded_and_dropped() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind test listener");
    let port = listener.local_addr().expect("listener address").port();
    let (accepted_tx, accepted_rx) = mpsc::channel();
    let (closed_tx, closed_rx) = mpsc::channel();

    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept test connection");
        let _ = accepted_tx.send(());
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set listener read timeout");
        let mut buf = [0_u8; 1024];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => {
                    let _ = closed_tx.send(true);
                    break;
                }
                Ok(_) => continue,
                Err(error)
                    if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
                {
                    let _ = closed_tx.send(false);
                    break;
                }
                Err(_) => {
                    let _ = closed_tx.send(true);
                    break;
                }
            }
        }
    });

    let config = FalkorConfig {
        host: "127.0.0.1".to_string(),
        port,
        password: None,
    };
    let started = Instant::now();
    let result = GraphClient::from_config_with_timeouts(
        &config,
        "timeout_test",
        Duration::from_millis(150),
        Duration::from_millis(150),
    );

    assert!(result.is_err(), "nonresponsive socket should fail");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "nonresponsive socket should be bounded"
    );
    accepted_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("test server should accept the client connection");
    assert!(
        closed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("client socket should close after timeout"),
        "client connection should close after timeout"
    );
    handle.join().expect("listener thread should join");
}

fn bulk(value: &str) -> RedisValue {
    RedisValue::BulkString(value.as_bytes().to_vec())
}

fn typed(marker: i64, value: RedisValue) -> RedisValue {
    RedisValue::Array(vec![RedisValue::Int(marker), value])
}

fn header(names: &[&str]) -> RedisValue {
    RedisValue::Array(
        names
            .iter()
            .map(|name| RedisValue::Array(vec![RedisValue::Int(0), bulk(name)]))
            .collect(),
    )
}

fn stats() -> RedisValue {
    RedisValue::Array(vec![bulk(
        "Query internal execution time: 0.1 milliseconds",
    )])
}

#[test]
fn live_graph_read_is_env_gated() {
    let Some((config, graph_name)) =
        live_falkor_fixture().expect("the live fixture resolves the isolated store")
    else {
        eprintln!("skipping live FalkorDB read test: GOBBY_TEST_FALKOR_PASSWORD is unset");
        return;
    };

    // With the password set, an unreachable isolated store is a failure, not a skip.
    let mut client = GraphClient::from_config(&config, &graph_name)
        .expect("connect to the isolated FalkorDB store");
    let rows = client
        .query("RETURN 1 AS value", None)
        .expect("read through GraphClient");
    client
        .delete_graph()
        .expect("delete the live test's own graph");

    assert_eq!(
        rows.first()
            .and_then(|row| row.get("value"))
            .and_then(|value| value.as_i64()),
        Some(1)
    );
}

#[test]
fn live_fixture_refuses_live_port() {
    let lookup = |name: &str| match name {
        "GOBBY_TEST_FALKOR_PORT" => Some("16379".to_string()),
        "GOBBY_TEST_FALKOR_PASSWORD" => Some("fixture-only".to_string()),
        _ => None,
    };
    let result = live_falkor_fixture_from(&lookup);
    let refused = matches!(&result, Err(error) if error.to_string().contains("16379"));
    // Describe the outcome without the password the config carries.
    let outcome = match &result {
        Ok(Some((config, graph))) => format!("Ok(Some({}:{} {graph}))", config.host, config.port),
        Ok(None) => "Ok(None)".to_string(),
        Err(error) => format!("Err({error:#})"),
    };
    assert!(
        refused,
        "the live fixture must refuse the live store port 16379, got {outcome}"
    );
}

fn live_falkor_fixture() -> anyhow::Result<Option<(FalkorConfig, String)>> {
    live_falkor_fixture_from(&|name| std::env::var(name).ok())
}

/// The live test's store and a graph unique to this run, resolved from `lookup` (an environment
/// reader) through the isolated-store helper: `Ok(None)` skips, a live address is an error.
fn live_falkor_fixture_from(
    lookup: &dyn Fn(&str) -> Option<String>,
) -> anyhow::Result<Option<(FalkorConfig, String)>> {
    let Some(store) = gobby_test_support::falkor_store::isolated_falkor_from(lookup)? else {
        return Ok(None);
    };
    Ok(Some((
        FalkorConfig {
            host: store.host,
            port: store.port,
            password: Some(store.password),
        },
        gobby_test_support::falkor_store::unique_graph_name("gobby_core_live_test"),
    )))
}

/// Live tests against the isolated store; they run in the `falkor-store` nextest group.
mod falkor_store {
    use super::*;
    use crate::falkor::suspension::{
        SAVED_KEY, SnapshotSuspension, SuspensionStore, before_restore_exec, heal,
    };

    const SCHEDULE: &str = "3600 1 300 100";

    /// An observer connection of the test's own, independent of the code under test.
    fn raw_connection(config: &FalkorConfig) -> Connection {
        let info = ConnectionInfo {
            addr: ConnectionAddr::Tcp(config.host.clone(), config.port),
            redis: RedisConnectionInfo {
                password: config.password.clone(),
                ..RedisConnectionInfo::default()
            },
        };
        Client::open(info)
            .and_then(|client| client.get_connection_with_timeout(Duration::from_secs(5)))
            .expect("connect the observer to the isolated FalkorDB store")
    }

    fn config_get_save(conn: &mut Connection) -> String {
        let reply: Vec<String> = redis::cmd("CONFIG")
            .arg("GET")
            .arg("save")
            .query(conn)
            .expect("CONFIG GET save");
        reply.get(1).cloned().unwrap_or_default()
    }

    fn config_set_save(conn: &mut Connection, value: &str) -> redis::RedisResult<()> {
        redis::cmd("CONFIG")
            .arg("SET")
            .arg("save")
            .arg(value)
            .query(conn)
    }

    fn exists(conn: &mut Connection, key: &str) -> bool {
        redis::cmd("EXISTS")
            .arg(key)
            .query::<i64>(conn)
            .expect("EXISTS")
            == 1
    }

    /// Restores the `save` value the test found, and drops a saved key the test created.
    struct RestoreStore {
        conn: Connection,
        found_save: String,
        saved_key_existed: bool,
    }

    impl Drop for RestoreStore {
        fn drop(&mut self) {
            if let Err(error) = config_set_save(&mut self.conn, &self.found_save) {
                eprintln!("could not restore the isolated store's save schedule: {error}");
            }
            if !self.saved_key_existed {
                let _: redis::RedisResult<i64> =
                    redis::cmd("DEL").arg(SAVED_KEY).query(&mut self.conn);
            }
        }
    }

    fn pending_restore() -> anyhow::Result<(FalkorConfig, String, GraphClient, RestoreStore)> {
        let (config, graph_name) = live_falkor_fixture()?
            .expect("isolated FalkorDB is required for the live restore interleaving");
        let mut conn = raw_connection(&config);
        let found_save = config_get_save(&mut conn);
        let saved_key_existed = exists(&mut conn, SAVED_KEY);
        assert!(
            !saved_key_existed,
            "the isolated store already has a pending restore"
        );
        let mut restore = RestoreStore {
            conn,
            found_save,
            saved_key_existed,
        };
        let mut healer = GraphClient::from_config(&config, &graph_name)?;
        config_set_save(&mut restore.conn, "")?;
        assert!(healer.set_nx(SAVED_KEY, SCHEDULE)?);
        Ok((config, graph_name, healer, restore))
    }

    // These tests share the live store's saved key and CONFIG save schedule.
    #[test]
    #[serial_test::serial(falkor_snapshot_suspension)]
    fn rejected_config_restore_keeps_the_saved_key_on_the_store() -> anyhow::Result<()> {
        let (_, _, mut healer, mut restore) = pending_restore()?;
        const REJECTED_SCHEDULE: &str = "invalid schedule";
        let _: () = redis::cmd("SET")
            .arg(SAVED_KEY)
            .arg(REJECTED_SCHEDULE)
            .query(&mut restore.conn)?;

        heal(&mut healer).expect_err("the store rejects the saved schedule");

        assert_eq!(config_get_save(&mut restore.conn), "");
        let saved: Option<String> = redis::cmd("GET").arg(SAVED_KEY).query(&mut restore.conn)?;
        assert_eq!(
            saved.as_deref(),
            Some(REJECTED_SCHEDULE),
            "an EXEC command error must leave the saved schedule on the store"
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial(falkor_snapshot_suspension)]
    fn healer_aborts_when_a_second_connection_publishes_a_holder() -> anyhow::Result<()> {
        let (config, _, mut healer, mut restore) = pending_restore()?;
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let published = std::rc::Rc::clone(&holder);
        before_restore_exec(move || {
            *published.borrow_mut() =
                Some(SnapshotSuspension::acquire(&config, None).expect("publish a second holder"));
        });

        heal(&mut healer)?;

        assert!(
            holder.borrow().is_some(),
            "the second connection published a live holder"
        );
        assert_eq!(
            config_get_save(&mut restore.conn),
            "",
            "a holder published after WATCH must keep snapshots suspended"
        );
        let saved: Option<String> = redis::cmd("GET").arg(SAVED_KEY).query(&mut restore.conn)?;
        assert_eq!(saved.as_deref(), Some(SCHEDULE));
        Ok(())
    }

    #[test]
    #[serial_test::serial(falkor_snapshot_suspension)]
    fn competing_healer_aborts_cleanly_after_the_first_healer_restores() -> anyhow::Result<()> {
        let (config, graph_name, mut second, mut restore) = pending_restore()?;
        let mut first = GraphClient::from_config(&config, &graph_name)?;
        const AFTER_FIRST: &str = "7200 2";
        before_restore_exec(move || {
            heal(&mut first).expect("the first healer restores the schedule");
            assert_eq!(
                first.config_get_save().expect("read restored schedule"),
                SCHEDULE
            );
            // Any CONFIG SET by the losing healer would overwrite this schedule.
            first
                .config_set_save(AFTER_FIRST)
                .expect("change the schedule after the first restore");
        });

        heal(&mut second)?;

        assert_eq!(
            config_get_save(&mut restore.conn),
            AFTER_FIRST,
            "the losing healer must abort without resetting the schedule again"
        );
        assert!(!exists(&mut restore.conn, SAVED_KEY));
        Ok(())
    }

    #[test]
    #[serial_test::serial(falkor_snapshot_suspension)]
    fn suspension_round_trip() {
        let Some((config, _graph_name)) =
            live_falkor_fixture().expect("the live fixture resolves the isolated store")
        else {
            eprintln!("skipping live suspension test: GOBBY_TEST_FALKOR_PASSWORD is unset");
            return;
        };
        let mut conn = raw_connection(&config);
        let found_save = config_get_save(&mut conn);
        let saved_key_existed = exists(&mut conn, SAVED_KEY);
        let mut restore = RestoreStore {
            conn,
            found_save,
            saved_key_existed,
        };
        config_set_save(&mut restore.conn, SCHEDULE).expect("CONFIG SET save");

        let suspension =
            SnapshotSuspension::acquire(&config, None).expect("acquire on the live store");
        let holder = suspension.holder_key().to_string();

        assert_eq!(
            config_get_save(&mut restore.conn),
            "",
            "while held, the store's save schedule is off"
        );
        assert!(
            exists(&mut restore.conn, &holder),
            "the holder key exists while held"
        );

        drop(suspension);

        assert_eq!(
            config_get_save(&mut restore.conn),
            SCHEDULE,
            "the last release restores the schedule"
        );
        assert!(
            !exists(&mut restore.conn, &holder),
            "release deletes the holder key"
        );
    }

    #[test]
    #[serial_test::serial(falkor_snapshot_suspension)]
    fn bounded_snapshot_schedule_mutation_aborts_after_cleanup_deletes_holder() -> anyhow::Result<()>
    {
        use crate::falkor::suspension::{
            BEFORE_HOLDER_EXEC, SnapshotWaitDeferred, mutate_while_held,
        };
        use std::time::{Duration, Instant};

        let Some((config, graph_name)) = live_falkor_fixture()? else {
            eprintln!(
                "skipping bounded snapshot interleaving: GOBBY_TEST_FALKOR_PASSWORD is unset"
            );
            return Ok(());
        };
        let mut conn = raw_connection(&config);
        let found_save = config_get_save(&mut conn);
        let saved_key_existed = exists(&mut conn, SAVED_KEY);
        assert!(
            !saved_key_existed,
            "the isolated store has no pending restore"
        );
        let mut restore = RestoreStore {
            conn,
            found_save,
            saved_key_existed,
        };
        config_set_save(&mut restore.conn, SCHEDULE)?;

        let now = Instant::now();
        let work = now + Duration::from_secs(5);
        let suspension =
            SnapshotSuspension::acquire_bounded(&config, work, now + Duration::from_secs(10))?;
        let holder = suspension.holder_key().to_owned();
        assert_eq!(
            config_get_save(&mut restore.conn),
            "",
            "CONFIG SET executes under MULTI"
        );

        let mut writer = GraphClient::from_config(&config, &graph_name)?;
        let mut cleanup = GraphClient::from_config(&config, &graph_name)?;
        let released = holder.clone();
        BEFORE_HOLDER_EXEC.with(|hook| {
            hook.replace(Some(Box::new(move || {
                cleanup
                    .delete_holder(&released)
                    .expect("delete the watched holder");
                heal(&mut cleanup).expect("restore before the pending EXEC");
            })));
        });
        let result = mutate_while_held(
            writer.redis(),
            &holder,
            work,
            redis::pipe()
                .atomic()
                .cmd("CONFIG")
                .arg("SET")
                .arg("save")
                .arg(""),
        );
        let error = result.expect_err("EXEC must abort after the watched holder is deleted");
        assert!(
            SnapshotWaitDeferred::is_in(&error),
            "aborted EXEC is a deferral"
        );
        assert_eq!(
            error.to_string(),
            "snapshot suspension holder changed before EXEC",
            "the deferral came from the store aborting EXEC"
        );
        assert!(
            !exists(&mut restore.conn, &holder),
            "late work leaves the holder absent"
        );
        assert_eq!(
            config_get_save(&mut restore.conn),
            SCHEDULE,
            "late work leaves saves restored"
        );
        eprintln!("observed snapshot suspension abort: {error}");
        Ok(())
    }
}

#[test]
fn existing_index_errors_are_recognized_case_insensitively() {
    for message in [
        "Index already exists",
        "node property is already indexed",
        "ERR index already exists for label",
    ] {
        let error = anyhow::anyhow!(message);
        assert!(is_existing_index_error(&error), "{message}");
    }
}

#[test]
fn unrelated_index_errors_are_not_suppressed() {
    let error = anyhow::anyhow!("syntax error near CREATE INDEX");

    assert!(!is_existing_index_error(&error));
}

#[test]
fn handshake_retries_transient_io_then_succeeds() {
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let result = with_graph_client(
        Some(&test_config()),
        "consumer_graph",
        Vec::<String>::new(),
        |_config, _graph_name| {
            let n = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n < 2 {
                Err(anyhow::Error::from(std::io::Error::from(
                    ErrorKind::WouldBlock,
                )))
            } else {
                Ok(FakeGraphClient)
            }
        },
        |_client| Ok(vec!["ok".to_string()]),
    )
    .expect("transient handshake should retry");

    assert_eq!(result, (vec!["ok".to_string()], ServiceState::Available));
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
}

#[test]
fn handshake_does_not_retry_non_transient_errors() {
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let started = Instant::now();
    let result = with_graph_client(
        Some(&test_config()),
        "consumer_graph",
        Vec::<String>::new(),
        |_config, _graph_name| {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(anyhow!("NOAUTH: Authentication required"))
        },
        |_client: &mut FakeGraphClient| Ok(vec!["value".to_string()]),
    )
    .expect("non-transient failure should degrade");

    assert!(matches!(
        result,
        (_, ServiceState::Unreachable { ref message }) if message.contains("NOAUTH")
    ));
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(started.elapsed() < Duration::from_millis(80));
}

#[test]
fn graph_query_cmd_includes_timeout_below_socket_budget() {
    let packed = graph_query_cmd(
        "g",
        "RETURN 1",
        query_timeout_from_socket(Duration::from_secs(30)),
    )
    .get_packed_command();
    let text = String::from_utf8_lossy(&packed);
    assert!(text.contains("GRAPH.QUERY"), "{text}");
    assert!(text.contains("timeout"), "{text}");
    assert!(text.contains("29000"), "{text}");
}

#[test]
fn query_timeout_floors_subsecond_socket_budget() {
    assert_eq!(
        query_timeout_from_socket(Duration::from_millis(150)),
        Duration::from_millis(1)
    );
}

#[test]
fn bounded_query_caps_the_server_timeout_and_rejects_an_expired_budget() -> anyhow::Result<()> {
    let configured = Duration::from_secs(30);
    let late_budget = Duration::from_millis(375);
    let timeout = bounded_query_timeout(configured, late_budget)?;
    assert!(timeout > Duration::ZERO && timeout <= late_budget);
    assert_eq!(
        bounded_query_timeout(Duration::from_secs(1), Duration::from_secs(5))?,
        Duration::from_secs(1),
    );
    assert!(bounded_query_timeout(configured, Duration::ZERO).is_err());
    assert!(bounded_query_timeout(configured, Duration::from_nanos(1)).is_err());
    Ok(())
}

#[test]
fn transient_io_classification() {
    let blocked = anyhow::Error::from(std::io::Error::from(ErrorKind::WouldBlock));
    assert!(is_transient_graph_io(&blocked));
    let display = anyhow!("Resource temporarily unavailable (os error 35)");
    assert!(is_transient_graph_io(&display));
    let syntax = anyhow!("syntax error near RETURN");
    assert!(!is_transient_graph_io(&syntax));
}

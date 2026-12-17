//! Plan 1.2.1 through the pool: the environment a stdio server is launched with, against
//! Python's stdio transport (`src/gobby/mcp_proxy/transports/stdio.py`), its `${VAR}` rules
//! (`utils/env.py::expand_env_variables`) and the MCP SDK's inherited variables.
//!
//! Every assertion is value-free: a failure names what differed, never a variable's value or
//! the server's reply.

use std::collections::BTreeMap;

use gobby_daemon::mcp_client::{
    McpError, McpErrorCode, McpOp, McpReply, McpRequest, Pool, PoolConfig, ServerSpec, Transport,
};
use serde_json::{Value, json};

const FIXTURE: &str = env!("CARGO_BIN_EXE_gdaemon-mcp-fixture");

fn spec(id: &str, command: &str, env: &[(&str, &str)]) -> ServerSpec {
    ServerSpec {
        id: id.to_owned(),
        transport: Transport::Stdio,
        command: Some(command.to_owned()),
        args: Vec::new(),
        env: env
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect(),
        runtime_hook: None,
        url: None,
        headers: BTreeMap::new(),
        connect_timeout_ms: 30_000,
    }
}

fn getenv(server: &ServerSpec, name: &str) -> McpRequest {
    McpRequest {
        call_id: format!("getenv-{name}"),
        op: McpOp::CallTool,
        server: server.clone(),
        tool: Some("getenv".to_owned()),
        arguments: json!({ "name": name }).as_object().cloned(),
        uri: None,
        timeout_ms: 60_000,
    }
}

/// The value the launched server sees for `name`, or `None`. Fails without printing it.
async fn seen(pool: &Pool, server: &ServerSpec, name: &str) -> Option<String> {
    let McpReply::Ok { result, .. } = pool.request(getenv(server, name)).await else {
        panic!("a getenv call failed");
    };
    let text = result["content"][0]["text"]
        .as_str()
        .expect("getenv answers text");
    let value: Value = serde_json::from_str(text).expect("getenv answers JSON");
    value["value"].as_str().map(str::to_owned)
}

/// The spec env is expanded, the SDK's inherited variables come from the daemon with the spec
/// env over them, and no other daemon variable reaches the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pool_launches_with_the_prepared_environment() {
    let dir = tempfile::tempdir().expect("a record directory");
    let home = dir.path().join("spec-home").display().to_string();
    let server = spec(
        "prepared-env",
        FIXTURE,
        &[
            ("GDAEMON_MCP_FIXTURE_DIR", &dir.path().display().to_string()),
            ("PROBE", "${GDAEMON_MCP_STDIO_TEST_UNSET:-expanded}"),
            ("HOME", &home),
        ],
    );
    let daemon_path = std::env::var("PATH").ok();
    assert!(daemon_path.is_some(), "the test process has a PATH");
    assert!(
        std::env::var_os("CARGO_MANIFEST_DIR").is_some(),
        "the test process has a variable the server must not see"
    );

    let pool = Pool::new(PoolConfig::default());
    let probe = seen(&pool, &server, "PROBE").await;
    let path = seen(&pool, &server, "PATH").await;
    let spec_home = seen(&pool, &server, "HOME").await;
    let manifest = seen(&pool, &server, "CARGO_MANIFEST_DIR").await;
    pool.shutdown().await;

    assert!(
        probe.as_deref() == Some("expanded"),
        "a spec env ${{VAR:-default}} expands to its default"
    );
    assert!(path == daemon_path, "the server inherits the daemon's PATH");
    assert!(
        spec_home.as_deref() == Some(home.as_str()),
        "the spec env wins over an inherited variable"
    );
    assert!(manifest.is_none(), "no other daemon variable is inherited");
}

/// The command is never expanded: a placeholder whose default names the fixture stays
/// literal, so the launch fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_command_is_never_expanded() {
    let command = format!("${{GDAEMON_MCP_STDIO_TEST_UNSET:-{FIXTURE}}}");
    let server = spec("literal-command", &command, &[]);
    let pool = Pool::new(PoolConfig {
        connect_retry_delays: Vec::new(),
        ..PoolConfig::default()
    });
    let reply = pool.request(getenv(&server, "PATH")).await;
    pool.shutdown().await;
    assert!(
        matches!(
            reply,
            McpReply::Err(McpError {
                code: McpErrorCode::ConnectFailed,
                ..
            })
        ),
        "a placeholder command is launched literally and fails to connect"
    );
}

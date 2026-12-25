//! A Compare-routed Memory mutation through the bound compatibility endpoint: Python applies
//! the one authoritative effect, the production completion observes it, and the native read
//! projects it afterwards.
#![cfg(unix)]

use std::io::{ErrorKind, Read};
use std::sync::Mutex;

use axum::body::Bytes;
use axum::routing::post;
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::compare::{CompareLog, Outcome, Record};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::InternalCaller;
use gobby_daemon::lifecycle::worker_exchange::ExchangeDriver;
use gobby_daemon::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use gobby_daemon::mcp::compare::CompareBackend;
use gobby_daemon::mcp::compat_client::{COMPAT_CALL_PATH, CONNECT_TIMEOUT, CompatClient};
use gobby_daemon::mcp::preflight::WorkerHandle;
use gobby_daemon::mcp::{serve_completion, serve_proxy};
use tokio::sync::mpsc;

use super::*;
use crate::mcp_compare_tools::piped_log;

const SOURCE: &str = "4b000000-0000-4000-8000-0000000000a1";
const TARGET: &str = "4b000000-0000-4000-8000-0000000000a2";
const CROSSREFS: &str = "SELECT count(*) FROM memory_crossrefs";

/// One worker phase: its name, the final tool, and the crossref rows the store held then.
type Phases = Arc<Mutex<Vec<(String, Value, i64)>>>;

/// The Python worker: the before phase allows the call in the dispatch scope, and each
/// after phase reads the authoritative store before answering that it ran.
struct PythonWorker {
    store: Arc<Pool>,
    phases: Phases,
}

impl WorkerChannel for PythonWorker {
    async fn exchange(&mut self, bytes: &[u8], _limit: usize) -> Result<Vec<u8>, ChannelError> {
        let frame: Value = serde_json::from_slice(bytes).map_err(|_| ChannelError)?;
        let request = &frame["body"]["params"]["request"];
        let phase = request["phase"].as_str().unwrap_or("before").to_owned();
        let seen = crossref_rows(&self.store).await.map_err(|_| ChannelError)?;
        let (tool, result) = if phase == "after" {
            (
                request["final"]["tool_name"].clone(),
                json!({"after_ran": true, "after_error": null, "tracked": true, "refused": null}),
            )
        } else {
            (
                request["tool_name"].clone(),
                json!({
                    "decision": "allow", "outcome_class": "allowed", "ticket": "memory-ticket",
                    "server_name": request["server_name"], "tool_name": request["tool_name"],
                    "arguments": request["arguments"], "effective_session_id": DISPATCH_SESSION,
                    "project_id": DISPATCH_PROJECT, "dispatch_project_id": DISPATCH_PROJECT,
                }),
            )
        };
        self.phases
            .lock()
            .expect("the phase log")
            .push((phase, tool, seen));
        serde_json::to_vec(&json!({
            "protocol_version": 1, "operation_id": frame["operation_id"],
            "generation": frame["generation"], "result": result,
        }))
        .map_err(|_| ChannelError)
    }
}

async fn crossref_rows(store: &Pool) -> anyhow::Result<i64> {
    Ok(store.get().await?.query_one(CROSSREFS, &[]).await?.get(0))
}

/// Python's Memory tools on the compatibility endpoint, each answered in its dispatched
/// envelope in the dispatch scope: `rebuild_crossrefs` writes the one crossref it finds, and
/// a search finds nothing.
async fn python_tool(store: Arc<Pool>, calls: Arc<AtomicUsize>, bytes: Bytes) -> Response<Body> {
    let request: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    calls.fetch_add(1, Ordering::Relaxed);
    let result = if request["tool_name"] == SEARCH_TOOL {
        // Python drops a true `success` before it builds the envelope
        // (mcp_proxy/tools/internal.py:80-91).
        json!({"results": []})
    } else {
        let inserted = match store.get().await {
            Ok(connection) => connection
                .execute(
                    "INSERT INTO memory_crossrefs (source_id, target_id, similarity)
                     VALUES ($1::text::uuid, $2::text::uuid, 0.875)",
                    &[&SOURCE, &TARGET],
                )
                .await
                .is_ok(),
            Err(_) => false,
        };
        json!({"success": inserted, "memories_processed": 2, "crossrefs_created": 1})
    };
    let envelope = json!({
        "compat": 1, "dispatched": true, "outcome_class": "executed", "result_type": "dict",
        "server_name": request["server_name"], "tool_name": request["tool_name"],
        "arguments": request["arguments"], "effective_session_id": DISPATCH_SESSION,
        "project_id": DISPATCH_PROJECT,
        "result": result,
    });
    Response::builder()
        .header("content-type", "application/json")
        .body(Body::from(envelope.to_string()))
        .expect("the endpoint envelope")
}

fn payload(reply: &Value) -> anyhow::Result<Value> {
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no JSON text payload: {reply}"))?;
    Ok(serde_json::from_str(text)?)
}

fn gateway_call(tool: &str, arguments: Value) -> Value {
    json!({
        "tool": "call_tool",
        "arguments": {
            "server_name": MEMORY_SERVER, "tool_name": tool,
            "arguments": arguments, "session_id": DISPATCH_REF,
        },
    })
}

/// `rebuild_crossrefs` routed to Compare runs once, in Python, through the compatibility
/// endpoint: no native shadow and no whole relay. The production completion sees Python's
/// committed crossref in its after phase, the client gets Python's answer, the write leaves
/// no comparison record, and the Native `get_related_memories` then projects that crossref.
/// A read routed to Compare runs once in each leg and leaves one record.
#[tokio::test]
async fn compared_crossref_rebuild_projects_after_python_completes() {
    let run = tokio::task::spawn_blocking(ready_database)
        .await
        .expect("join database fixture")
        .expect("set isolated test hub URL");
    let store = Arc::new(
        Pool::build(
            run.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-memory-compare-effect-test".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )
        .expect("build migrated Memory pool"),
    );
    channel_database(async |database| {
        let connection = store.get().await?;
        connection
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $1)",
                &[&DISPATCH_PROJECT],
            )
            .await?;
        for id in [SOURCE, TARGET] {
            connection
                .execute(
                    "INSERT INTO memories (id, project_id, is_global, memory_type, content,
                         source_type, tags, rationale, created_at, updated_at)
                     VALUES ($1::text::uuid, $2::text::uuid, false, 'fact', $1, 'user',
                         '[]'::jsonb, 'Compare effect fixture.',
                         '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00')",
                    &[&id, &DISPATCH_PROJECT],
                )
                .await?;
        }
        drop(connection);

        let pool = database.pool()?;
        let memory = {
            let mut handles = ContextHandles::new(None, ConfigEpoch::unpublished());
            handles.serve_pool = Some(Arc::clone(&store));
            Arc::new(Mem2Tools::new(handles.context(Extensions::new())))
        };
        let invoked = Arc::new(AtomicUsize::new(0));
        let registry = ToolRegistry::new(vec![Box::new(AllMemoryTools(
            Arc::clone(&memory),
            Arc::clone(&invoked),
        ))])?;
        let table = BackendTable::new(
            [
                (
                    ToolKey::new(MEMORY_SERVER, "rebuild_crossrefs"),
                    Backend::Compare,
                ),
                (
                    ToolKey::new(MEMORY_SERVER, "get_related_memories"),
                    Backend::Native,
                ),
                (ToolKey::new(MEMORY_SERVER, SEARCH_TOOL), Backend::Compare),
            ],
            Some(Arc::new(SearchPolicy)),
        )
        .expect("explicit test-only Memory routes");

        let endpoint_calls = Arc::new(AtomicUsize::new(0));
        let relayed = Arc::new(AtomicUsize::new(0));
        let python = {
            let (store, calls) = (Arc::clone(&store), Arc::clone(&endpoint_calls));
            Router::new()
                .route(
                    COMPAT_CALL_PATH,
                    post(move |bytes: Bytes| python_tool(store, calls, bytes)),
                )
                .fallback(relay_stub)
                .with_state(Arc::clone(&relayed))
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let python_address = listener.local_addr()?;
        let python_task = tokio::spawn(async move { axum::serve(listener, python).await });

        let secret = Arc::new(
            AuthState::new("memory-compare-secret".into(), None, Default::default())
                .expect("the endpoint secret"),
        );
        let client = CompatClient::new(
            InternalCaller::new(FrontDoorState::new(
                python_address,
                BackendState::Down,
                secret,
            )),
            16 * 1024 * 1024,
            2,
        )
        .with_deadlines(Duration::ZERO, CONNECT_TIMEOUT);
        let phases: Phases = Arc::default();
        let (retire, _retired) = mpsc::unbounded_channel();
        let (_worker, exchange) = ExchangeDriver::spawn(
            PythonWorker {
                store: Arc::clone(&store),
                phases: Arc::clone(&phases),
            },
            WorkerSession::new(1).expect("a nonzero generation"),
            retire,
        );
        let (_publish, current) = watch::channel(Some(exchange));
        let home = tempfile::tempdir()?;
        let log_reader = piped_log(home.path());
        let log = Arc::new(CompareLog::open(home.path())?);
        let tools = NativeTools::new(
            registry,
            table,
            Arc::new(DispatchSession(Arc::clone(&pool))),
        )
        .with_proxy(serve_proxy(WorkerHandle::new(current.clone()), client))
        .with_compare(CompareBackend::new(Arc::clone(&log)))
        .with_post_dispatch(serve_completion(
            WorkerHandle::new(current),
            Arc::clone(&store),
        ));

        let (_backend, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
        let mut handles = ContextHandles::new(Some(receiver), ConfigEpoch::unpublished());
        handles.serve_pool = Some(pool);
        let mut extensions = Extensions::new();
        extensions.insert(Arc::new(SessionProbe) as Arc<dyn InternalCall>);
        extensions.insert(tools);
        let context = handles
            .install(extensions, GatewayMount::Native, no_node_name())
            .await;
        let door = Door {
            families: GatewayMount::Native.families(FAMILIES),
            context: Some(Arc::new(context)),
            presents: Presents::ReplayKey,
        };
        let (address, door_task) = session_door(&door, python_address, home.path()).await;
        let host = address.to_string();

        let rebuild = gateway_call("rebuild_crossrefs", json!({"project_id": DISPATCH_PROJECT}));
        let rebuild = session_call_as(address, &host, &rebuild)
            .await
            .map_err(|error| anyhow::anyhow!("rebuild_crossrefs: {error:?}"))?;
        assert_eq!(rebuild["result"]["isError"], false, "{rebuild}");
        assert_eq!(
            payload(&rebuild)?,
            json!({"memories_processed": 2, "crossrefs_created": 1}),
            "the client gets Python's answer"
        );
        assert_eq!(
            (
                endpoint_calls.load(Ordering::Relaxed),
                relayed.load(Ordering::Relaxed),
                invoked.load(Ordering::Relaxed),
            ),
            (1, 0, 0),
            "one endpoint execution, no whole relay, no native shadow"
        );
        assert_eq!(
            phases.lock().expect("the phase log").clone(),
            [
                ("before".to_owned(), json!("rebuild_crossrefs"), 0),
                ("after".to_owned(), json!("rebuild_crossrefs"), 1),
            ],
            "the completion's after phase runs once, after Python's committed effect"
        );
        assert_eq!(crossref_rows(&store).await?, 1);

        let related = gateway_call("get_related_memories", json!({"memory_id": SOURCE}));
        let related = session_call_as(address, &host, &related)
            .await
            .map_err(|error| anyhow::anyhow!("get_related_memories: {error:?}"))?;
        assert_eq!(related["result"]["isError"], false, "{related}");
        let projected = payload(&related)?;
        assert_eq!(projected["count"], 1, "{projected}");
        assert_eq!(projected["related"][0]["id"], TARGET, "{projected}");
        assert_eq!(projected["related"][0]["similarity"], 0.875, "{projected}");
        assert_eq!(
            (
                endpoint_calls.load(Ordering::Relaxed),
                relayed.load(Ordering::Relaxed),
                invoked.load(Ordering::Relaxed),
            ),
            (1, 0, 1)
        );
        assert_eq!(crossref_rows(&store).await?, 1, "the read adds no effect");
        let mut chunk = [0; 4096];
        let unread = log_reader.get_ref().read(&mut chunk);
        assert!(
            matches!(&unread, Err(error) if error.kind() == ErrorKind::WouldBlock),
            "a write leaves no comparison: {unread:?}"
        );

        let search = gateway_call(SEARCH_TOOL, json!({"query": "corpus"}));
        let search = session_call_as(address, &host, &search)
            .await
            .map_err(|error| anyhow::anyhow!("{SEARCH_TOOL}: {error:?}"))?;
        assert_eq!(payload(&search)?["results"], json!([]), "Python answers");
        // Python's reply does not wait for the native read, whose record is written last.
        let logged = tokio::time::timeout(CONNECT_TIMEOUT, async {
            let mut logged = Vec::new();
            while !logged.ends_with(b"\n") {
                let mut ready = log_reader.readable().await?;
                if let Ok(count) = ready.try_io(|log| log.get_ref().read(&mut chunk)) {
                    logged.extend_from_slice(&chunk[..count?]);
                }
            }
            anyhow::Ok(logged)
        })
        .await??;
        // Two records on separate lines would not parse as one.
        let record: Record = serde_json::from_slice(&logged)?;
        assert_eq!(record.outcome, Outcome::Match, "{record:?}");
        assert_eq!(
            (
                endpoint_calls.load(Ordering::Relaxed),
                relayed.load(Ordering::Relaxed),
                invoked.load(Ordering::Relaxed),
            ),
            (2, 0, 2),
            "one endpoint execution and one native shadow"
        );

        door_task.abort();
        python_task.abort();
        Ok(())
    })
    .await
    .expect("isolated Memory Compare effect fixture");
}

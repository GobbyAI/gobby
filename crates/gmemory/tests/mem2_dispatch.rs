//! MEM-2 tool registration and default routing contracts.

use std::{path::PathBuf, sync::Arc, time::Duration};

use axum::http::Request;
use gobby_core::{
    bootstrap::RouteBackend,
    config::FalkorConfig,
    falkor::GraphClient,
    family::{
        ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
        PublishRefused, config_channel,
    },
    mcp::{LauncherScope, ToolCaller, ToolContext, ToolError},
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    project::GLOBAL_PROJECT_ID,
    route_family::RouteFamily,
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_memory::{
    MEMORY, MemoryFamily,
    mcp::{descriptors::descriptors, mem2_tools::Mem2Tools},
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};

const TOOL_CONTRACT: &str = include_str!("fixtures/mem2/tools.json");
const RECLUSTER_RECORDING: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/v3/memory_mcp_recluster_knowledge_graph_entities_ok.json"
));
const DENSIFY_RECORDING: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/v3/memory_mcp_densify_knowledge_graph_cooccurrence_ok.json"
));
const REBUILD_RECORDING: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/v3/memory_mcp_rebuild_knowledge_graph_ok.json"
));
const DISPATCH: &str = "ab300000-0000-4000-8000-000000000001";
const EXPLICIT: &str = "ab300000-0000-4000-8000-000000000002";
const TOKEN: &str = "ab300000-0000-4000-8000-000000000003";
const SESSION: &str = "ab300000-0000-4000-8000-0000000000aa";
const TOOLS: [&str; 7] = [
    "get_related_memories",
    "search_knowledge_graph",
    "recluster_knowledge_graph_entities",
    "densify_knowledge_graph_cooccurrence",
    "rebuild_crossrefs",
    "rebuild_knowledge_graph",
    "reindex_embeddings",
];

fn contract() -> Value {
    serde_json::from_str(TOOL_CONTRACT).expect("valid MEM-2 tool contract")
}

#[test]
fn tool_descriptors_match_python() {
    let contract = contract();
    let expected = contract["schemas"].as_array().expect("tool schemas");
    let descriptors = descriptors();
    assert_eq!(expected.len(), 7);

    for tool in expected {
        let name = tool["name"].as_str().expect("tool name");
        let descriptor = descriptors
            .iter()
            .find(|descriptor| descriptor.name == name)
            .unwrap_or_else(|| panic!("missing descriptor for {name}"));
        assert_eq!(descriptor.input_schema, tool["inputSchema"], "{name}");
    }
}

#[test]
fn unbound_memory_family_claims_no_route() {
    let contract = contract();
    let routes = contract["http_routes"]
        .as_array()
        .expect("HTTP route cases");
    assert_eq!(routes.len(), 11);
    assert!(matches!(
        <MemoryFamily as RouteFamily<()>>::default_backend(&MEMORY),
        RouteBackend::Native
    ));

    for route in routes {
        let method = route[0].as_str().expect("HTTP method");
        let path = route[1].as_str().expect("HTTP path");
        let (parts, ()) = Request::builder()
            .method(method)
            .uri(path)
            .body(())
            .expect("valid fixture route")
            .into_parts();
        assert!(
            !<MemoryFamily as RouteFamily<()>>::claims(&MEMORY, &parts),
            "unbound Memory claimed {method} {path}"
        );
    }
}

struct NoPublisher;

impl FramePublisher for NoPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Ok(())
    }
}

fn family(pool: Option<Arc<Pool>>, values: Value) -> FamilyContext {
    let mut extensions = Extensions::new();
    extensions.insert(gobby_memory::graph::MaintenanceCoordination::default());
    let (config_publisher, config) = config_channel(ConfigEpoch {
        revision: 0,
        active_values: Arc::new(values.as_object().expect("fixture settings").clone()),
    });
    FamilyContext::new(ContextParts {
        publisher: Arc::new(NoPublisher),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: pool,
        config,
        home: PathBuf::new(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

/// Every verified caller class. The token-confined classes name a project other than the
/// dispatch project, which must not select scope.
fn callers() -> Vec<ToolCaller> {
    vec![
        ToolCaller::ApiKey {
            user_id: "fixture-user".into(),
        },
        ToolCaller::Browser {
            user_id: "fixture-user".into(),
        },
        ToolCaller::Session {
            session_id: SESSION.into(),
            user_id: None,
            project_id: TOKEN.into(),
        },
        ToolCaller::Agent {
            session_id: SESSION.into(),
            user_id: None,
            project_id: TOKEN.into(),
            agent_run_id: None,
        },
        ToolCaller::DaemonOwned {
            launcher: LauncherScope::unbound(),
        },
    ]
}

fn dispatched(caller: Option<ToolCaller>) -> ToolContext {
    ToolContext {
        session_id: Some(SESSION.into()),
        project_id: Some(DISPATCH.into()),
        caller,
        ..ToolContext::default()
    }
}

#[tokio::test]
async fn absent_caller_is_refused_before_dispatch() {
    let memory = Mem2Tools::new(family(None, json!({})));
    for tool in TOOLS {
        let result = memory
            .invoke(
                tool,
                &dispatched(None),
                json!({"memory_id": "x", "query": "x"}),
            )
            .await;
        assert!(
            matches!(&result, Err(ToolError::Failed { code, .. }) if code == "CALLER_REQUIRED"),
            "{tool}: {result:?}"
        );
    }
    let caller = callers().remove(0);
    assert!(matches!(
        memory
            .invoke("memory_stats", &dispatched(Some(caller)), json!({}))
            .await,
        Err(ToolError::UnknownTool { .. })
    ));
}

struct Graph {
    context: FamilyContext,
    graph: GraphClient,
    _database: RunDatabase,
}

impl Drop for Graph {
    fn drop(&mut self) {
        if self.graph.delete_graph().is_err() {
            eprintln!("could not delete private dispatch graph during cleanup");
        }
    }
}

async fn graph_fixture() -> Graph {
    let database = tokio::task::spawn_blocking(|| {
        let url = database_url_for_tests().expect("set isolated test hub URL");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("connect to isolated test hub");
        let identity = schema_identity();
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut connection = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut connection, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("clone isolated dispatch database")
    })
    .await
    .expect("join database fixture");
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-memory-dispatch-test".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )
        .expect("build isolated pool")
        .with_fence(WriteFence::new("memory-dispatch-fixture", 1)),
    );
    {
        let connection = pool.get().await.expect("fixture database connection");
        for project in [DISPATCH, EXPLICIT, TOKEN] {
            connection
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $1)",
                    &[&project],
                )
                .await
                .expect("seed fixture project");
        }
        // The graph rebuild loads its extraction templates before reading memories; a
        // migrated database holds none until the bundled prompts sync.
        connection.batch_execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ('memory-dispatch-fixture', 1, 'fixture');
             INSERT INTO prompts (id, name, content, variables, scope) VALUES
             (gen_random_uuid(), 'memory/extract_entities', '{{ content }}', '{}', 'global'),
             (gen_random_uuid(), 'memory/extract_relations', '{{ content }} {{ entities }}', '{}', 'global'),
             (gen_random_uuid(), 'memory/delete_relations', '{{ existing_relations }} {{ new_relations }}', '{}', 'global');"
        ).await.expect("seed graph rebuild templates");
    }
    let host = std::env::var("GOBBY_TEST_FALKOR_HOST").expect("set isolated graph host");
    let port: u16 = std::env::var("GOBBY_TEST_FALKOR_PORT")
        .expect("set isolated graph port")
        .parse()
        .expect("valid isolated graph port");
    assert_eq!((host.as_str(), port), ("127.0.0.1", 26379));
    let password =
        std::env::var("GOBBY_TEST_FALKOR_PASSWORD").expect("set isolated graph credential");
    let name = format!(
        "mem2_dispatch_{}",
        database.name().expect("isolated database name")
    );
    let mut graph = GraphClient::from_config(
        &FalkorConfig {
            host: host.clone(),
            port,
            password: Some(password.clone()),
        },
        &name,
    )
    .expect("connect private graph");
    // The tools read an existing, empty graph.
    graph
        .query("CREATE (:DispatchFixture)", None)
        .expect("create private graph");
    graph
        .query("MATCH (n:DispatchFixture) DELETE n", None)
        .expect("empty private graph");
    let context = family(
        Some(pool),
        json!({
            "databases.falkordb.host": host,
            "databases.falkordb.port": port,
            "databases.falkordb.password": password,
            "databases.falkordb.graph_name": name,
            "databases.falkordb.graph_search": true,
        }),
    );
    Graph {
        context,
        graph,
        _database: database,
    }
}

/// Recluster and densify take an explicit non-null `project_id`, otherwise the dispatch
/// project (tools/memory.py:536-538,580-583), for every verified caller class, and never the
/// project a token names. Only declared arguments reach the maintenance entry point.
#[tokio::test]
async fn selectors_follow_python_dispatch_projects() {
    let graph = graph_fixture().await;
    let memory = Mem2Tools::new(graph.context.clone());
    let cases = [
        (json!({}), DISPATCH),
        (json!({"project_id": null}), DISPATCH),
        (json!({"project_id": EXPLICIT}), EXPLICIT),
    ];
    for caller in callers() {
        let context = dispatched(Some(caller.clone()));
        for tool in [
            "recluster_knowledge_graph_entities",
            "densify_knowledge_graph_cooccurrence",
        ] {
            for (arguments, expected) in &cases {
                let result = memory
                    .invoke(tool, &context, arguments.clone())
                    .await
                    .unwrap_or_else(|error| panic!("{tool} {caller:?}: {error:?}"));
                assert_eq!(result["success"], true, "{tool} {caller:?}: {result}");
                assert_eq!(
                    result["project_id"], *expected,
                    "{tool} {caller:?} {arguments}: {result}"
                );
            }
        }
        let undeclared = memory
            .invoke(
                "densify_knowledge_graph_cooccurrence",
                &context,
                json!({"project_id": EXPLICIT, "weighted": true}),
            )
            .await
            .expect("densify with an undeclared key");
        assert_eq!(undeclared["weighted"], false, "{caller:?}: {undeclared}");
    }
}

/// The scope an entity carries in the graph can be stale. PostgreSQL decides whether an entity
/// with memories is visible, and deleted memories back nothing. The caller's own entity without a
/// memory stays, as Python returns it. A global entity needs a memory that PostgreSQL confirms as
/// global.
#[tokio::test]
async fn graph_search_lets_postgres_decide_the_scope() {
    const OWN: &str = "ab300000-0000-4000-8000-00000000020a";
    const MOVED: &str = "ab300000-0000-4000-8000-00000000020b";
    const GLOBAL: &str = "ab300000-0000-4000-8000-00000000020c";
    const WITHDRAWN: &str = "ab300000-0000-4000-8000-00000000020d";
    const DELETED: &str = "ab300000-0000-4000-8000-00000000020e";
    /// A memory whose row is gone.
    const MISSING: &str = "ab300000-0000-4000-8000-00000000020f";
    let mut graph = graph_fixture().await;
    let pool = graph.context.serve_pool().expect("fixture pool");
    let connection = pool.get().await.expect("fixture database connection");
    for (id, project, global) in [
        (OWN, DISPATCH, false),
        (MOVED, EXPLICIT, false),
        (GLOBAL, EXPLICIT, true),
        (WITHDRAWN, EXPLICIT, false),
        (DELETED, DISPATCH, false),
    ] {
        connection
            .execute(
                "INSERT INTO memories (id, project_id, is_global, content)
                 VALUES ($1::text::uuid, $2::text::uuid, $3, $1)",
                &[&id, &project, &global],
            )
            .await
            .expect("seed scoped memory");
    }
    let hidden = connection
        .execute(
            "UPDATE memories SET last_dreamed_at = now(), deleted_at = now(),
                 dream_action = 'delete' WHERE id = $1::text::uuid",
            &[&DELETED],
        )
        .await
        .expect("soft-delete a memory");
    assert_eq!(hidden, 1);
    // Seeded as the graph writers store them: a global entity carries the fixed global project,
    // a memory node its own project. The claims of the two stale entities and of their memory
    // nodes contradict the memory's row.
    for (key, global, memory) in [
        ("own", false, Some(OWN)),
        ("stale-own", false, Some(MOVED)),
        ("deleted-own", false, Some(DELETED)),
        ("missing-own", false, Some(MISSING)),
        ("shared", true, Some(GLOBAL)),
        ("stale-shared", true, Some(WITHDRAWN)),
        ("code-only", false, None),
        ("unbacked-shared", true, None),
    ] {
        let (project, owner) = if global {
            (GLOBAL_PROJECT_ID, EXPLICIT)
        } else {
            (DISPATCH, DISPATCH)
        };
        let mut cypher = format!(
            "CREATE (e:_Entity {{entity_key: '{key}', name: 'Ledger {key}',
                entity_type: 'concept', project_id: '{project}', is_global: {global}}})"
        );
        if let Some(memory) = memory {
            cypher.push_str(&format!(
                " CREATE (e)-[:MENTIONED_IN]->(:Memory {{memory_id: '{memory}',
                    project_id: '{owner}', is_global: {global}}})"
            ));
        }
        graph
            .graph
            .query(&cypher, None)
            .expect("seed scoped entity");
    }

    let memory = Mem2Tools::new(graph.context.clone());
    let owned = dispatched(Some(callers().remove(0)));
    let unscoped = ToolContext {
        project_id: None,
        ..dispatched(Some(callers().remove(0)))
    };
    let mut found = Vec::new();
    for context in [&owned, &unscoped] {
        let reply = memory
            .invoke(
                "search_knowledge_graph",
                context,
                json!({"query": "Ledger"}),
            )
            .await
            .expect("search the scoped graph");
        assert_eq!(reply["success"], true, "{reply}");
        let mut keys: Vec<String> = reply["results"]
            .as_array()
            .expect("graph results")
            .iter()
            .map(|row| row["entity_key"].as_str().expect("entity key").to_owned())
            .collect();
        keys.sort();
        found.push(keys);
    }
    assert_eq!(
        json!(found),
        json!([["code-only", "own", "shared"], ["shared"]]),
        "the caller's project, then no project"
    );
}

/// The graph-only Python recordings replay natively on the private graph: each case project is
/// the dispatch project and its seed holds nothing else (tests/contracts/v3/memory_mcp_*_ok.json).
#[tokio::test]
async fn graph_only_tools_replay_python_recordings() {
    let graph = graph_fixture().await;
    let memory = Mem2Tools::new(graph.context.clone());
    let pool = graph.context.serve_pool().expect("fixture pool");
    let connection = pool.get().await.expect("fixture database connection");
    for (tool, recording) in [
        ("recluster_knowledge_graph_entities", RECLUSTER_RECORDING),
        ("densify_knowledge_graph_cooccurrence", DENSIFY_RECORDING),
        ("rebuild_knowledge_graph", REBUILD_RECORDING),
    ] {
        let recording: Value = serde_json::from_str(recording).expect("valid recording");
        let arguments = recording["invocation"]["arguments"].clone();
        let expected = &recording["response"]["result"];
        let project = expected["project_id"]
            .as_str()
            .or_else(|| arguments["project_id"].as_str())
            .expect("recorded case project");
        connection
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $1)",
                &[&project],
            )
            .await
            .expect("seed case project");
        let context = ToolContext {
            project_id: Some(project.into()),
            ..dispatched(Some(callers().remove(2)))
        };
        let mut result = memory
            .invoke(tool, &context, arguments)
            .await
            .unwrap_or_else(|error| panic!("{tool}: {error:?}"));
        assert_eq!(result["success"], true, "{tool}: {result}");
        result
            .as_object_mut()
            .expect("result object")
            .remove("success");
        assert_eq!(&result, expected, "{tool}");
    }
}

/// The graph rebuild tool marks pending exactly the memories Python's rebuild reads: active
/// memories in `is_global, updated_at DESC` order with `id` settling ties, the project's own
/// memories sliced `[:limit]`, or every project's under `LIMIT` (rebuild.py:224-228).
#[tokio::test]
async fn graph_rebuild_selects_python_memories_under_its_signed_limit() {
    const OWN: &str = "ab300000-0000-4000-8000-00000000010a";
    const OWN_TIE_FIRST: &str = "ab300000-0000-4000-8000-00000000010b";
    const OWN_TIE_SECOND: &str = "ab300000-0000-4000-8000-00000000010d";
    const OWN_GLOBAL: &str = "ab300000-0000-4000-8000-00000000010c";
    const OWN_DELETED: &str = "ab300000-0000-4000-8000-00000000010e";
    const FOREIGN: &str = "ab300000-0000-4000-8000-00000000010f";
    const FOREIGN_GLOBAL: &str = "ab300000-0000-4000-8000-000000000110";
    let graph = graph_fixture().await;
    let memory = Mem2Tools::new(graph.context.clone());
    let pool = graph.context.serve_pool().expect("fixture pool");
    let connection = pool.get().await.expect("fixture database connection");
    for (id, project, global, hours, deleted) in [
        (OWN, DISPATCH, false, 5, false),
        (OWN_TIE_FIRST, DISPATCH, false, 4, false),
        (OWN_TIE_SECOND, DISPATCH, false, 4, false),
        (OWN_GLOBAL, DISPATCH, true, 9, false),
        (OWN_DELETED, DISPATCH, false, 10, true),
        (FOREIGN, EXPLICIT, false, 7, false),
        (FOREIGN_GLOBAL, EXPLICIT, true, 8, false),
    ] {
        connection
            .execute(
                "INSERT INTO memories (id, project_id, is_global, content, updated_at, deleted_at)
                 VALUES ($1::text::uuid, $2::text::uuid, $3, $1,
                         timestamptz '2026-01-01' + make_interval(hours => $4),
                         CASE WHEN $5 THEN timestamptz '2026-02-01' END)",
                &[&id, &project, &global, &hours, &deleted],
            )
            .await
            .expect("seed rebuild memory");
    }
    let context = dispatched(Some(callers().remove(0)));
    let cases: [(Option<&str>, i64, &[&str]); 8] = [
        (Some(DISPATCH), 2, &[OWN, OWN_TIE_FIRST]),
        (
            Some(DISPATCH),
            4,
            &[OWN, OWN_TIE_FIRST, OWN_TIE_SECOND, OWN_GLOBAL],
        ),
        (Some(DISPATCH), -1, &[OWN, OWN_TIE_FIRST, OWN_TIE_SECOND]),
        (Some(DISPATCH), -9, &[]),
        (Some(DISPATCH), 0, &[]),
        (None, 3, &[FOREIGN, OWN, OWN_TIE_FIRST]),
        (
            None,
            5,
            &[FOREIGN, OWN, OWN_TIE_FIRST, OWN_TIE_SECOND, OWN_GLOBAL],
        ),
        (None, -1, &[]),
    ];
    for (project, limit, expected) in cases {
        // A sentinel attempt count marks every memory the rebuild leaves alone.
        connection
            .execute(
                "UPDATE memories SET graph_status = 'completed', graph_processed = true, graph_attempts = 7",
                &[],
            )
            .await
            .expect("reset rebuild sentinel");
        let arguments = match project {
            Some(project) => json!({"project_id": project, "limit": limit}),
            None => json!({"limit": limit}),
        };
        let result = memory
            .invoke("rebuild_knowledge_graph", &context, arguments.clone())
            .await
            .unwrap_or_else(|error| panic!("{arguments}: {error:?}"));
        let selected: Vec<String> = connection
            .query(
                "SELECT id::text FROM memories WHERE graph_attempts <> 7 ORDER BY id",
                &[],
            )
            .await
            .expect("read rebuild selection")
            .iter()
            .map(|row| row.get(0))
            .collect();
        let mut expected: Vec<String> = expected.iter().map(|id| (*id).to_owned()).collect();
        expected.sort();
        assert_eq!(selected, expected, "{arguments}: {result}");
    }
}

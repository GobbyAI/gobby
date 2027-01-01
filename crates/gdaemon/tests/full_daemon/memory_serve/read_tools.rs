//! Served memory reads. The worker resolves callers and records each tool it executes.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::routing::post as axum_post;
use axum::{Json, Router, http::StatusCode};
use gobby_core::config::FalkorConfig;
use gobby_core::falkor::GraphClient;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_runtime::config_write::{ConfigWrite, commit};
use gobby_runtime::secrets::SecretStore;
use gobby_runtime::validation::candidate::{ConfigPatch, SecretUpdate};
use gobby_test_support::falkor_store::{isolated_falkor, unique_graph_name};
use gobby_test_support::full_daemon::SeedContext;
use gobby_test_support::ports::ephemeral_port;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{RECORDS, memory_serve_seeded, ran_in_python};
use crate::common::gw2_harness::{AgentSession, GatewayHarness, SEED_PROJECT_ID};
use crate::mcp_gw2_agent::{CALL_PATH, post};

const GET: &str = "get_memory";
const RELATED: &str = "get_related_memories";
const GRAPH: &str = "search_knowledge_graph";
const NATIVE_KEYS: [&str; 3] = [
    "gobby-memory:get_memory",
    "gobby-memory:get_related_memories",
    "gobby-memory:search_knowledge_graph",
];

fn native_read(
    daemon: &GatewayHarness,
    headers: &[(&'static str, String)],
    tool: &str,
    arguments: Value,
) -> (u16, Value) {
    let (status, body) = post(
        daemon,
        CALL_PATH,
        headers,
        &json!({"server_name": RECORDS, "tool_name": tool, "arguments": arguments}),
    );
    assert!(!ran_in_python(daemon, RECORDS, tool), "{tool} relayed");
    (status, body)
}

fn foreign_project(daemon: &GatewayHarness) -> String {
    let project = Uuid::new_v4().to_string();
    daemon.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'Private neighbor')",
        &[&project],
    );
    project
}

fn access(daemon: &GatewayHarness, memory: Uuid, session: &AgentSession) -> Result<(i32, Value)> {
    let rows = daemon.query(
        "SELECT m.access_count, coalesce(s.variables->'accessed_memory_ids', '[]')::text
         FROM memories m LEFT JOIN session_variables s ON s.session_id = $2::text::uuid
         WHERE m.id = $1",
        &[&memory, &session.session_id],
    );
    Ok((rows[0].get(0), serde_json::from_str(rows[0].get(1))?))
}

fn assert_memory_not_found(body: &Value, field: &str) {
    assert!(
        body[field].is_null() && body["result"][field].is_null(),
        "{body}"
    );
    assert!(
        body["error"]
            .as_str()
            .or_else(|| body["result"]["error"].as_str())
            .is_some_and(|error| error.contains("not found")),
        "{body}",
    );
}

#[test]
fn native_get_memory_records_scoped_access() -> Result<()> {
    let daemon = memory_serve_seeded(true, &NATIVE_KEYS, |_| Ok(()));
    let foreign = foreign_project(&daemon);
    let owner = daemon.agent_session(SEED_PROJECT_ID);
    let outsider = daemon.agent_session(&foreign);
    let memory = Uuid::new_v4();
    daemon.execute(
        "INSERT INTO memories (id, project_id, content)
         VALUES ($1, $2::text::uuid, 'Scoped memory')",
        &[&memory, &SEED_PROJECT_ID],
    );
    let args =
        |session: &AgentSession| json!({"memory_id": memory, "session_id": session.session_id});
    let (status, reply) = native_read(&daemon, &owner.headers(), GET, args(&owner));
    assert_eq!(status, 200, "{reply}");
    let returned = &reply["result"]["memory"];
    assert_eq!(returned["id"], json!(memory), "{reply}");
    assert_eq!(returned["content"], "Scoped memory", "{reply}");
    assert_eq!(returned["access_count"], 0, "{reply}");
    assert_eq!(
        access(&daemon, memory, &owner)?,
        (1, json!([{"memory_id": memory, "task_id": null}])),
    );

    let (_, denied) = native_read(&daemon, &outsider.headers(), GET, args(&outsider));
    assert_memory_not_found(&denied, "memory");
    assert_eq!(access(&daemon, memory, &outsider)?, (1, json!([])));
    daemon.teardown();
    Ok(())
}

#[test]
fn native_related_memories_reads_project_visible_crossrefs() -> Result<()> {
    let daemon = memory_serve_seeded(true, &NATIVE_KEYS, |_| Ok(()));
    let foreign = foreign_project(&daemon);
    let owner = daemon.agent_session(SEED_PROJECT_ID);
    let outsider = daemon.agent_session(&foreign);
    let [source, own, private, global] = std::array::from_fn(|_| Uuid::new_v4());
    daemon.execute(
        "INSERT INTO memories (id, project_id, content, is_global) VALUES
         ($1, $5::text::uuid, 'Source', false), ($2, $5::text::uuid, 'Own', false),
         ($3, $6::text::uuid, 'Foreign', false), ($4, $6::text::uuid, 'Shared', true)",
        &[&source, &own, &private, &global, &SEED_PROJECT_ID, &foreign],
    );
    daemon.execute(
        "INSERT INTO memory_crossrefs (source_id, target_id, similarity)
         VALUES ($1, $2, 0.9), ($1, $3, 0.85), ($1, $4, 0.8)",
        &[&source, &own, &private, &global],
    );
    let args = json!({"memory_id": source});
    let (status, reply) = native_read(&daemon, &owner.headers(), RELATED, args.clone());
    assert_eq!(status, 200, "{reply}");
    let result = &reply["result"];
    assert_eq!(result["memory_id"], json!(source), "{reply}");
    assert_eq!(result["count"], 2, "{reply}");
    let related = result["related"].as_array().context("related rows")?;
    let observed: Vec<_> = related
        .iter()
        .map(|row| (&row["id"], &row["content"]))
        .collect();
    assert_eq!(
        observed,
        [
            (&json!(own), &json!("Own")),
            (&json!(global), &json!("Shared")),
        ],
    );
    for (row, expected) in related.iter().zip([0.9, 0.8]) {
        let similarity = row["similarity"]
            .as_f64()
            .context("cross-reference similarity")?;
        assert!((similarity - expected).abs() < 1e-6, "{row:?}");
    }

    let (_, denied) = native_read(&daemon, &outsider.headers(), RELATED, args);
    assert_memory_not_found(&denied, "related");
    let mut headers = owner.headers();
    headers.retain(|(name, _)| *name != "x-gobby-caller-project-id");
    for (tool, arguments) in [
        (RELATED, json!({"memory_id": source})),
        (GRAPH, json!({"query": "Archive"})),
    ] {
        let (status, refusal) = native_read(&daemon, &headers, tool, arguments);
        assert_eq!(status, 401, "{tool}: {refusal}");
        assert_eq!(refusal["code"], "identity_mismatch", "{tool}: {refusal}");
        assert!(
            refusal["related"].is_null() && refusal["results"].is_null(),
            "{refusal}"
        );
    }
    daemon.teardown();
    Ok(())
}

struct ReadGraph {
    config: FalkorConfig,
    name: String,
    client: GraphClient,
}

impl ReadGraph {
    fn seed(project: Uuid, foreign: Uuid) -> Result<Self> {
        let store = isolated_falkor()?;
        let config = FalkorConfig {
            host: store.host,
            port: store.port,
            password: Some(store.password),
        };
        let name = unique_graph_name("served_memory_reads");
        let client = GraphClient::from_config(&config, &name)?;
        let mut graph = Self {
            config,
            name,
            client,
        };
        for (id, project, name, vector) in [
            ("semantic", project, "Blue Heron", [1.0, 0.0, 0.0]),
            ("text", project, "Archive Ledger", [0.0, 1.0, 0.0]),
            (
                "foreign",
                foreign,
                "Archive Ledger Private",
                [1.0, 0.0, 0.0],
            ),
        ] {
            graph.client.query(
                "CREATE (e:_Entity {entity_key: $id, project_id: $project, name: $name,
                    is_global: false, entity_type: 'concept', embedding_dim: 3})
                 SET e.embedding = vecf32($vector)",
                Some(
                    [
                        ("id".to_owned(), json!(id).to_string()),
                        ("project".to_owned(), json!(project).to_string()),
                        ("name".to_owned(), json!(name).to_string()),
                        ("vector".to_owned(), json!(vector).to_string()),
                    ]
                    .into_iter()
                    .collect(),
                ),
            )?;
        }
        Ok(graph)
    }
}

impl Drop for ReadGraph {
    fn drop(&mut self) {
        let _ = self.client.delete_graph();
    }
}

async fn embedding_fixture(body: Json<Value>) -> (StatusCode, Json<Value>) {
    let inputs = &body["input"];
    if inputs == "shoreline marker" || inputs == &json!(["shoreline marker"]) {
        (
            StatusCode::OK,
            Json(json!({"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}]})),
        )
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "embedding unavailable"})),
        )
    }
}

pub(super) fn configure_graph(
    context: &SeedContext<'_>,
    graph: Option<(&FalkorConfig, &str, u16)>,
    embedding_url: Option<&str>,
    runtime: &tokio::runtime::Runtime,
) -> Result<()> {
    let pool = Arc::new(Pool::build(
        context.database_url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-memory-read-config-fixture".to_owned(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let secrets = SecretStore::new(Arc::clone(&pool), context.home.to_owned());
    let mut database = postgres::Client::connect(context.database_url, postgres::NoTls)?;
    let revision = database
        .query_one("SELECT revision FROM config_state WHERE id = true", &[])?
        .get(0);
    let mut settings = json!({"databases.falkordb.graph_search": graph.is_some()});
    let mut graph_secrets = Vec::new();
    if let Some((config, graph_name, port)) = graph {
        settings["databases.falkordb.host"] = json!(config.host);
        settings["databases.falkordb.port"] = json!(port);
        settings["databases.falkordb.graph_name"] = json!(graph_name);
        graph_secrets.push((
            "databases.falkordb.password".to_owned(),
            SecretUpdate {
                plaintext: config
                    .password
                    .clone()
                    .context("isolated graph credential")?,
                name: Some("memory_read_graph".to_owned()),
                category: "integration".to_owned(),
                description: None,
            },
        ));
    }
    if let Some(url) = embedding_url {
        settings["databases.qdrant.url"] = json!(url);
        settings["ai.embeddings.api_base"] = json!(format!("{url}/v1"));
        settings["ai.embeddings.model"] = json!("fixture-embedding");
        settings["ai.embeddings.dim"] = json!(3);
    }
    let patch = ConfigPatch {
        values: settings
            .as_object()
            .context("graph settings")?
            .iter()
            .map(|(key, value)| (key.clone(), gobby_core::json::Json::from(value)))
            .collect(),
        unset: BTreeSet::new(),
        secrets: graph_secrets,
    };
    runtime.block_on(commit(
        &pool,
        &secrets,
        &ConfigWrite {
            patch: &patch,
            expected_revision: revision,
            source: "fixture",
            allow_internal: true,
            namespace: None,
        },
    ))?;
    Ok(())
}

#[test]
fn native_graph_search_uses_embedding_and_substring_fallback() -> Result<()> {
    let runtime = Arc::new(tokio::runtime::Runtime::new()?);
    let listener = runtime.block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))?;
    let embedding_url = format!("http://{}", listener.local_addr()?);
    runtime.spawn(async move {
        let app = Router::new().route("/v1/embeddings", axum_post(embedding_fixture));
        axum::serve(listener, app)
            .await
            .expect("serve the isolated embedding response");
    });
    let project = Uuid::parse_str(SEED_PROJECT_ID)?;
    for embedding in [Some(embedding_url.clone()), None] {
        let graph = ReadGraph::seed(project, Uuid::new_v4())?;
        let daemon = memory_serve_seeded(true, &NATIVE_KEYS, {
            let config = graph.config.clone();
            let name = graph.name.clone();
            let runtime = Arc::clone(&runtime);
            let embedding = embedding.clone();
            move |context| {
                configure_graph(
                    context,
                    Some((&config, &name, config.port)),
                    embedding.as_deref(),
                    &runtime,
                )
                .map_err(|error| error.to_string())
            }
        });
        let owner = daemon.agent_session(SEED_PROJECT_ID);
        let headers = owner.headers();
        if embedding.is_some() {
            let reply = native_read(
                &daemon,
                &headers,
                GRAPH,
                json!({"query": "shoreline marker"}),
            );
            assert_graph_keys(&reply, &["semantic"])?;
            assert!(
                reply.1["result"]["results"][0]["score"].is_number(),
                "{reply:?}"
            );
        }
        let reply = native_read(&daemon, &headers, GRAPH, json!({"query": "aRcHiVe"}));
        assert_graph_keys(&reply, &["text"])?;
        assert_eq!(
            reply.1["result"]["results"][0]["name"], "Archive Ledger",
            "{reply:?}"
        );
        daemon.teardown();
    }
    Ok(())
}

#[test]
fn native_graph_search_without_project_returns_only_global_entities() -> Result<()> {
    const GLOBAL_KEY: &str = "g:10:__global__|n:15:archive commons";
    const WRITER_DEFINITION: &str = "fixture-graph-memory-writer";
    let runtime = tokio::runtime::Runtime::new()?;
    let project = Uuid::parse_str(SEED_PROJECT_ID)?;
    let mut graph = ReadGraph::seed(project, Uuid::new_v4())?;
    let mut native_keys = NATIVE_KEYS.to_vec();
    native_keys.push("gobby-memory:create_memory");
    let daemon = memory_serve_seeded(true, &native_keys, {
        let config = graph.config.clone();
        let name = graph.name.clone();
        move |context| {
            configure_graph(context, Some((&config, &name, config.port)), None, &runtime)
                .map_err(|error| error.to_string())
        }
    });
    let owner = daemon.agent_session(SEED_PROJECT_ID);
    // The write uses a managed caller, whose run and session share the installed definition.
    let definition_id = Uuid::new_v4().to_string();
    let definition = json!({
        "name": WRITER_DEFINITION,
        "prompts": {"agent": "Seed the global graph fixture."},
        "workflows": {"rules": [], "rule_selectors": {}, "variables": {}}
    })
    .to_string();
    daemon.execute(
        "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled, source)
         VALUES ($1::text::uuid, $2::text::uuid, $3, $4::text::jsonb, true, 'installed')",
        &[
            &definition_id,
            &owner.project_id,
            &WRITER_DEFINITION,
            &definition,
        ],
    );
    assert_eq!(
        daemon.execute(
            "UPDATE agent_runs SET agent_name = $3
             WHERE id = $1::text::uuid AND child_session_id = $2::text::uuid",
            &[&owner.run_id, &owner.session_id, &WRITER_DEFINITION],
        ),
        1
    );
    daemon.execute(
        "INSERT INTO session_agent_definition_bindings (session_id, session_project_id, definition_id)
         VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid)",
        &[&owner.session_id, &owner.project_id, &definition_id],
    );
    let (status, created) = native_read(
        &daemon,
        &owner.headers(),
        "create_memory",
        json!({
            "content": "Archive Commons documents a shared public collection.",
            "rationale": "Back the shared archive entity with a live global memory.",
            "memory_type": "fact",
            "is_global": true,
        }),
    );
    assert_eq!(
        (status, &created["success"]),
        (200, &json!(true)),
        "{created}"
    );
    let memory = &created["result"]["memory"];
    assert_eq!(memory["is_global"], true, "{created}");
    let memory_id = memory["id"].as_str().context("created global memory ID")?;
    let memory_project = memory["project_id"]
        .as_str()
        .context("created memory project")?;
    // ReadGraph already seeds a project-local Archive Ledger. Both global entities match the
    // same query, but only Commons has a graph link to a live global memory.
    graph.client.query(
        "CREATE (e:_Entity:Concept {entity_key: $key, name: 'Archive Commons',
            project_id: $global, is_global: true, entity_type: 'concept'})
         CREATE (e)-[:MENTIONED_IN]->(:Memory {memory_id: $memory,
            project_id: $owner, is_global: true})
         CREATE (:_Entity:Concept {entity_key: 'g:10:__global__|n:14:archive orphan',
            name: 'Archive Orphan', project_id: $global, is_global: true, entity_type: 'concept'})",
        Some(
            [
                ("key".to_owned(), json!(GLOBAL_KEY).to_string()),
                ("global".to_owned(), json!(GLOBAL_PROJECT_ID).to_string()),
                ("memory".to_owned(), json!(memory_id).to_string()),
                ("owner".to_owned(), json!(memory_project).to_string()),
            ]
            .into_iter()
            .collect(),
        ),
    )?;

    let headers = [("authorization", format!("Bearer {}", daemon.operator_key()))];
    let reply = native_read(&daemon, &headers, GRAPH, json!({"query": "Archive"}));
    assert_graph_keys(&reply, &[GLOBAL_KEY])?;
    assert_eq!(reply.1["success"], true, "{reply:?}");
    let entity = &reply.1["result"]["results"][0];
    assert_eq!(entity["name"], "Archive Commons");
    assert_eq!(entity["project_id"], GLOBAL_PROJECT_ID);
    daemon.teardown();
    Ok(())
}

fn assert_graph_keys(reply: &(u16, Value), expected: &[&str]) -> Result<()> {
    assert_eq!(reply.0, 200, "{reply:?}");
    let keys: Vec<_> = reply.1["result"]["results"]
        .as_array()
        .with_context(|| format!("graph results: {reply:?}"))?
        .iter()
        .map(|row| row["entity_key"].as_str().context("graph entity key"))
        .collect::<Result<_>>()?;
    assert_eq!(keys, expected, "{reply:?}");
    Ok(())
}

#[test]
fn native_graph_search_answers_empty_without_a_reachable_graph() -> Result<()> {
    let runtime = Arc::new(tokio::runtime::Runtime::new()?);
    for configured in [false, true] {
        let project = Uuid::parse_str(SEED_PROJECT_ID)?;
        let graph = configured
            .then(|| ReadGraph::seed(project, Uuid::new_v4()))
            .transpose()?;
        let closed_port = ephemeral_port()?;
        let mut daemon = memory_serve_seeded(true, &NATIVE_KEYS, {
            let settings = graph
                .as_ref()
                .map(|graph| (graph.config.clone(), graph.name.clone()));
            let runtime = Arc::clone(&runtime);
            move |context| {
                configure_graph(
                    context,
                    settings
                        .as_ref()
                        .map(|(config, name)| (config, name.as_str(), closed_port)),
                    None,
                    &runtime,
                )
                .map_err(|error| error.to_string())
            }
        });
        // On a fresh hub the first scope repair runs before the daemon has a configuration, so
        // it skips the graph. After a restart the repair reads the stored setting.
        daemon.restart();
        let owner = daemon.agent_session(SEED_PROJECT_ID);
        let reply = native_read(
            &daemon,
            &owner.headers(),
            GRAPH,
            json!({"query": "Archive"}),
        );
        // Python logs an unreachable graph and answers with an empty list.
        assert_graph_keys(&reply, &[])
            .with_context(|| format!("unreachable graph configured: {configured}"))?;
        daemon.teardown();
    }
    Ok(())
}

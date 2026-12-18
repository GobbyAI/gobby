use super::{
    Backend, BackendTable, CallEntry, CanonicalCall, Completion, DISPATCH_PROJECT, EntryCall,
    FixtureSessions, Hub, Json, Map, NativeTools, NoUpstream, PROJECT, Preflight, Registry,
    Request, SESSION, Step, ToolContext, ToolError, ToolKey, ToolRegistry, Worker, after_ran,
    connect_readwrite_without_grant, json,
};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_skills::{
    mcp::{DeliveryFamily, DiscoveryExclusions},
    registry::Registry as SkillsRegistry,
};
use gobby_workflows::matching::selectors::{SkillFacts, resolve_excluded_skills_for_agent};
use std::collections::BTreeSet;
use std::future::Future;
use std::io::{self, Write};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

#[path = "skills_delivery/materialize.rs"]
mod materialize;
#[path = "skills_delivery/registry_mutations.rs"]
mod registry_mutations;

const SERVER: &str = "gobby-skills";
const TOOL: &str = "get_skill";
const GET_FILE: &str = "get_skill_file";
const GET_FILES: &str = "get_skill_files";
const LIST: &str = "list_skills";
const SEARCH: &str = "search_skills";
const NAME: &str = "fixture-field-notes";
const DISPATCH_CONTENT: &str = "# Field notes\n\nRecord the observation date.";

fn descriptor_fixture(url: &str) -> Arc<SkillsRegistry> {
    let pool = Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-skills-descriptor-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("a Skills fixture pool");
    Arc::new(SkillsRegistry::new(pool, |_| {}))
}

fn registry(skills: &Arc<SkillsRegistry>) -> ToolRegistry {
    ToolRegistry::new(vec![Box::new(DeliveryFamily::new(Arc::clone(skills)))])
        .expect("the dormant delivery family composes")
}

async fn call(registry: ToolRegistry, table: BackendTable, arguments: Map<String, Json>) -> Json {
    call_on(
        NativeTools::new(registry, table, Arc::new(FixtureSessions)),
        TOOL,
        arguments,
    )
    .await
}

async fn call_on(tools: NativeTools, tool: &str, arguments: Map<String, Json>) -> Json {
    let entry = CallEntry::new(
        Arc::new(tools),
        Arc::new(Registry::new()),
        Arc::new(NoUpstream),
    );
    let inbound = Request::new(()).into_parts().0;
    entry
        .call(EntryCall {
            inbound: &inbound,
            scope: None,
            call_id: None,
            session_ref: "#1",
            project: None,
            call: CanonicalCall {
                server: SERVER.into(),
                tool: tool.into(),
                arguments,
            },
        })
        .await
        .expect("the fixture session resolves")
}

fn selected(worker: &Worker, tool: &str) -> BackendTable {
    BackendTable::new(
        [(ToolKey::new(SERVER, tool), Backend::Native)],
        Some(Arc::new(Preflight::new(worker.handle()))),
    )
    .expect("the native entry requires preflight")
}

#[test]
fn routed_registry_read_descriptors_match_python() {
    let skills = descriptor_fixture("postgresql://fixture@127.0.0.1:1/fixture");
    let tools = registry(&skills);
    let fixtures = [
        (
            LIST,
            include_str!(
                "../../../../tests/contracts/v3/catalog_skills_mcp_schema_list_skills.json"
            ),
        ),
        (
            SEARCH,
            include_str!(
                "../../../../tests/contracts/v3/catalog_skills_mcp_schema_search_skills.json"
            ),
        ),
    ];
    let expected = fixtures.map(|(_, fixture)| {
        let recording: Json = serde_json::from_str(fixture).expect("the Python descriptor");
        recording["response"]["result"]["structuredContent"]["tool"].clone()
    });
    let actual = fixtures.map(|(name, _)| {
        tools.tool(SERVER, name).map_or(Json::Null, |tool| {
            json!({"name": tool.name(), "description": tool.description(), "inputSchema": tool.input_schema()})
        })
    });
    assert_eq!(actual, expected, "the registry descriptors match Python");
    let default = BackendTable::compiled_default(&tools);
    for tool in [LIST, SEARCH] {
        assert!(default.entries().any(|(key, backend)| {
            key == &ToolKey::new(SERVER, tool) && backend == Backend::Proxy
        }));
    }
}

fn routed_registry_recording(tool: &str, fixture: &str, sql: &str) -> (Json, Json, Vec<String>) {
    let recording: Json = serde_json::from_str(fixture).expect("the Python tool recording");
    let arguments = recording["invocation"]["arguments"]
        .as_object()
        .expect("recorded call arguments")
        .clone();
    let hub = Hub::start();
    let mut db = connect_readwrite_without_grant(hub.run.url()).expect("connect the run database");
    db.batch_execute(sql).expect("seed the recorded skills");
    db.execute(
        "INSERT INTO skills (id, project_id, name, description, content, source)
         VALUES ('4e000000-0000-4000-8000-000000000099', $1::text::uuid,
                 'fixture-private-lantern', 'A lantern for the night', 'Fixture bytes.', 'project')",
        &[&PROJECT],
    )
    .expect("seed a skill outside the dispatch project");
    let skills = descriptor_fixture(hub.run.url());
    let (reply, phases) = hub
        .runtime
        .block_on(selected_tool(&skills, tool, arguments));
    let mut expected = recording["response"]
        .as_object()
        .expect("the recorded handler response")
        .clone();
    // The Python proxy removes the handler's legacy success marker on this route.
    assert_eq!(expected.shift_remove("success"), Some(json!(true)));
    (reply, Json::Object(expected), phases)
}

#[test]
fn routed_registry_list_matches_python() {
    let (reply, expected, phases) = routed_registry_recording(
        LIST,
        include_str!("../../../../tests/contracts/v3/catalog_skills_mcp_list_skills_default.json"),
        include_str!(
            "../../../../tests/contracts/v3/seeds/catalog_skills_mcp_list_skills_default.sql"
        ),
    );
    assert_eq!(reply, expected, "the routed list matches Python");
    assert_eq!(phases, ["before"]);
}

#[test]
fn routed_registry_keyword_search_matches_python() {
    let (reply, expected, phases) = routed_registry_recording(
        SEARCH,
        include_str!(
            "../../../../tests/contracts/v3/catalog_skills_mcp_search_skills_keyword.json"
        ),
        include_str!(
            "../../../../tests/contracts/v3/seeds/catalog_skills_mcp_search_skills_keyword.sql"
        ),
    );
    assert_eq!(reply, expected, "the routed keyword search matches Python");
    assert_eq!(phases, ["before"]);
}

#[test]
fn routed_registry_embedding_fallback_matches_python() {
    let (reply, expected, phases) = routed_registry_recording(
        SEARCH,
        include_str!(
            "../../../../tests/contracts/v3/catalog_skills_mcp_search_skills_embedding_fallback.json"
        ),
        include_str!(
            "../../../../tests/contracts/v3/seeds/catalog_skills_mcp_search_skills_embedding_fallback.sql"
        ),
    );
    assert_eq!(reply, expected, "the routed search fallback matches Python");
    assert_eq!(phases, ["before"]);
}

#[tokio::test]
async fn routed_registry_invalid_filters_match_python() {
    let skills = descriptor_fixture("postgresql://fixture@127.0.0.1:1/fixture");
    for (tool, fixture) in [
        (
            LIST,
            include_str!(
                "../../../../tests/contracts/v3/catalog_skills_mcp_list_skills_invalid_filter.json"
            ),
        ),
        (
            SEARCH,
            include_str!(
                "../../../../tests/contracts/v3/catalog_skills_mcp_search_skills_invalid_mode.json"
            ),
        ),
    ] {
        let recording: Json = serde_json::from_str(fixture).expect("recorded invalid filter");
        let arguments = recording["invocation"]["arguments"]
            .as_object()
            .expect("recorded invalid arguments")
            .clone();
        let (reply, _) = selected_tool(&skills, tool, arguments).await;
        assert_eq!(
            reply, recording["response"],
            "{tool} validates before reading Skills"
        );
    }
}

const DISCOVERY_OTHER_SESSION: &str = "4e000000-0000-4000-8000-000000000088";
const INTERNAL: &str = "fixture-a-internal";

#[derive(Default)]
struct FixtureDiscoveryExclusions {
    calls: Mutex<Vec<(Option<Uuid>, Uuid)>>,
}

impl DiscoveryExclusions for FixtureDiscoveryExclusions {
    fn excluded_names(
        &self,
        project: Option<Uuid>,
        session: Uuid,
    ) -> Pin<Box<dyn Future<Output = Result<BTreeSet<String>, DomainError>> + Send + '_>> {
        Box::pin(async move {
            self.calls
                .lock()
                .expect("record discovery scope")
                .push((project, session));
            let definition = json!({"workflows":{"skill_selectors":{"exclude":[SECOND]}}});
            let metadata = json!({});
            let skills = [NAME, SECOND, INTERNAL].map(|name| SkillFacts {
                name,
                source_type: "local",
                metadata: &metadata,
            });
            resolve_excluded_skills_for_agent(&definition, &skills).map_err(DomainError::internal)
        })
    }
}

fn seed_discovery(db: &mut postgres::Client) {
    seed_observer(db);
    db.batch_execute(&format!(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
         VALUES ('{DISCOVERY_OTHER_SESSION}', 'discovery-other',
                 '4e000000-0000-4000-8000-000000000002', 'codex', '{DISPATCH_PROJECT}');
         INSERT INTO session_skills (session_id, skill_name, created_at)
         VALUES ('{SESSION}', '{NAME}', '2026-02-02T03:04:05Z'),
                ('{DISCOVERY_OTHER_SESSION}', '{NAME}', '2026-02-03T04:05:06.120000Z');"
    ))
    .expect("seed same-name usage across projects");
    db.execute(
        "UPDATE skills SET description = 'Lantern observation', metadata = $1
         WHERE project_id = $2::text::uuid AND name IN ($3, $4)",
        &[
            &json!({"skillport":{"category":"field","tags":["lantern","field"]}}),
            &DISPATCH_PROJECT,
            &NAME,
            &SECOND,
        ],
    )
    .expect("seed projected metadata and ranking candidates");
    db.execute(
        "INSERT INTO skills (id, project_id, name, description, content, source, enabled, metadata)
         VALUES ('4e000000-0000-4000-8000-00000000009a', $1::text::uuid, $2,
                 'Lantern methodology', 'Fixture bytes.', 'project', true, $3),
                ('4e000000-0000-4000-8000-00000000009b', $1::text::uuid, 'fixture-a-disabled',
                 'Lantern disabled', 'Fixture bytes.', 'project', false, $4)",
        &[
            &DISPATCH_PROJECT,
            &INTERNAL,
            &json!({"gobby":{"internal":true},"skillport":{"category":"field"}}),
            &json!({"skillport":{"category":"field"}}),
        ],
    )
    .expect("seed internal and disabled skills");
    db.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2), ($3::text::uuid, $4)",
        &[
            &SESSION,
            &json!({"_active_skill_names":[NAME,INTERNAL]}),
            &DISCOVERY_OTHER_SESSION,
            &json!({"_active_skill_names":[SECOND]}),
        ],
    )
    .expect("seed different active skills for each session");
}

#[test]
fn routed_registry_list_applies_definition_exclusions_and_usage() {
    let hub = Hub::start();
    let mut db = connect_readwrite_without_grant(hub.run.url()).expect("connect the run database");
    seed_discovery(&mut db);
    let before = completion_state(&mut db);
    let skills = descriptor_fixture(hub.run.url());
    let exclusions = Arc::new(FixtureDiscoveryExclusions::default());
    let tools = ToolRegistry::new(vec![Box::new(
        DeliveryFamily::new(skills).with_discovery_exclusions(exclusions.clone()),
    )])
    .expect("the registry discovery family composes");
    let (reply, phases) = hub.runtime.block_on(selected_registered_tool(
        tools,
        LIST,
        Map::from_iter([
            ("category".into(), json!("field")),
            ("enabled".into(), json!(true)),
            ("limit".into(), json!(1)),
            ("session_id".into(), json!(DISCOVERY_OTHER_SESSION)),
        ]),
    ));
    assert_eq!(
        reply,
        json!({"result": {"count": 1, "skills": [{
            "id": "4e000000-0000-4000-8000-000000000011", "name": NAME,
            "description": "Lantern observation", "category": "field", "tags": ["lantern", "field"],
            "enabled": true, "source": "project", "loads": 2, "last_used": "2026-02-03T04:05:06.120000+00:00"
        }]}})
    );
    assert_eq!(phases, ["before"]);
    assert_eq!(
        *exclusions.calls.lock().expect("read discovery scope"),
        [(
            Some(Uuid::parse_str(DISPATCH_PROJECT).expect("dispatch project fixture")),
            Uuid::parse_str(SESSION).expect("effective session fixture"),
        )]
    );
    assert_eq!(completion_state(&mut db), before);
}

#[test]
fn routed_registry_search_uses_verified_active_names_and_preflight() {
    let hub = Hub::start();
    let mut db = connect_readwrite_without_grant(hub.run.url()).expect("connect the run database");
    seed_discovery(&mut db);
    let before = completion_state(&mut db);
    let skills = descriptor_fixture(hub.run.url());
    let arguments = Map::from_iter([
        ("query".into(), json!("lantern")),
        ("category".into(), json!("field")),
        ("tags_any".into(), json!(["field", "other"])),
        ("tags_all".into(), json!(["lantern", "field"])),
        ("session_id".into(), json!(DISCOVERY_OTHER_SESSION)),
    ]);
    let (reply, phases) = hub
        .runtime
        .block_on(selected_tool(&skills, SEARCH, arguments.clone()));
    assert_eq!(reply["result"]["count"], 1);
    assert_eq!(reply["result"]["results"][0]["skill_name"], NAME);
    assert_eq!(
        reply["result"]["results"][0]["tags"],
        json!(["lantern", "field"])
    );
    assert_eq!(phases, ["before"]);

    let refusal = json!({"success":false,"error":"fixture policy refused registry search"});
    let (reply, phases) = hub.runtime.block_on(async {
        let denied = Worker::new([Step::Result(json!({"decision":"deny","payload":refusal}))]);
        let tools = NativeTools::new(
            registry(&skills),
            selected(&denied, SEARCH),
            Arc::new(FixtureSessions),
        );
        let reply = call_on(tools, SEARCH, arguments).await;
        (reply, denied.script.phases())
    });
    assert_eq!(reply, refusal);
    assert_eq!(phases, ["before"]);
    assert_eq!(completion_state(&mut db), before);
}

#[test]
fn routed_get_skill_descriptor_matches_python() {
    let skills = descriptor_fixture("postgresql://fixture@127.0.0.1:1/fixture");
    let tools = registry(&skills);
    let tool = tools
        .tool(SERVER, TOOL)
        .expect("the routed Skills descriptor");
    let recording: Json = serde_json::from_str(include_str!(
        "../../../../tests/contracts/v3/catalog_skills_mcp_schema_get_skill.json"
    ))
    .expect("the pinned Python descriptor recording");
    let expected = &recording["response"]["result"]["structuredContent"]["tool"];
    assert_eq!(
        json!({"name": tool.name(), "description": tool.description(), "inputSchema": tool.input_schema()}),
        *expected,
        "the routed get_skill descriptor must match the Python recording"
    );
}

async fn selected_delivery(skills: &Arc<SkillsRegistry>, arguments: Map<String, Json>) -> Json {
    let (result, phases) = selected_tool(skills, TOOL, arguments).await;
    assert_eq!(phases, ["before"]);
    result
}

async fn selected_tool(
    skills: &Arc<SkillsRegistry>,
    tool: &str,
    arguments: Map<String, Json>,
) -> (Json, Vec<String>) {
    selected_registered_tool(registry(skills), tool, arguments).await
}

async fn selected_registered_tool(
    registry: ToolRegistry,
    tool: &str,
    arguments: Map<String, Json>,
) -> (Json, Vec<String>) {
    let allowed = Worker::new([Step::Result(json!({
        "decision": "allow", "server_name": SERVER, "tool_name": tool,
        "arguments": arguments, "effective_session_id": SESSION, "project_id": PROJECT,
        "dispatch_project_id": DISPATCH_PROJECT, "outcome_class": "allowed",
    }))]);
    let tools = NativeTools::new(
        registry,
        selected(&allowed, tool),
        Arc::new(FixtureSessions),
    );
    (
        call_on(tools, tool, arguments).await,
        allowed.script.phases(),
    )
}

#[test]
fn routed_companion_descriptors_match_python() {
    let skills = descriptor_fixture("postgresql://fixture@127.0.0.1:1/fixture");
    let tools = registry(&skills);
    let fixtures = [
        (
            GET_FILE,
            include_str!(
                "../../../../tests/contracts/v3/catalog_skills_mcp_schema_get_skill_file.json"
            ),
        ),
        (
            GET_FILES,
            include_str!(
                "../../../../tests/contracts/v3/catalog_skills_mcp_schema_get_skill_files.json"
            ),
        ),
    ];
    let expected = fixtures.map(|(_, fixture)| {
        let recording: Json = serde_json::from_str(fixture).expect("the pinned Python descriptor");
        recording["response"]["result"]["structuredContent"]["tool"].clone()
    });
    let actual = fixtures.map(|(name, _)| {
        tools.tool(SERVER, name).map_or(Json::Null, |tool| {
            json!({"name": tool.name(), "description": tool.description(), "inputSchema": tool.input_schema()})
        })
    });
    assert_eq!(
        actual, expected,
        "both routed companion descriptors match the pinned recordings"
    );
}

#[test]
fn routed_companion_reference_continues_and_credits_only_on_completion() {
    const PATH: &str = "references/long.md";
    const IDENTITY: &str = "fixture-field-notes:references/long.md";
    let hub = Hub::start();
    let mut db = connect_readwrite_without_grant(hub.run.url()).expect("connect the run database");
    seed_observer(&mut db);
    let content = long_observation();
    let len = i32::try_from(content.len()).expect("fixture byte count");
    db.execute(
        "INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes)
         VALUES ('4e000000-0000-4000-8000-000000000055', '4e000000-0000-4000-8000-000000000011',
                 $1, 'reference', $2, 'fixture-long', $3)",
        &[&PATH, &content, &len],
    )
    .expect("seed the long reference");
    let skills = descriptor_fixture(hub.run.url());
    let (mut reply, phases) = hub.runtime.block_on(selected_tool(
        &skills,
        GET_FILE,
        Map::from_iter([
            (
                "skill_id".into(),
                json!("4e000000-0000-4000-8000-000000000011"),
            ),
            ("name".into(), json!(SECOND)),
            ("path".into(), json!(PATH)),
        ]),
    ));
    assert_eq!(
        reply["result"]["view"], "brief",
        "the first companion page is routed: {reply}"
    );
    assert_eq!(phases, ["before"]);
    assert_eq!(reply["result"]["page"]["complete"], false);
    let cursor = reply["result"]["page"]["next_cursor"]
        .as_str()
        .expect("first reference cursor");
    let refusal = json!({"success":false,"error":"fixture policy refused reference continuation"});
    let (denied_reply, phases) = hub.runtime.block_on(async {
        let denied = Worker::new([Step::Result(json!({"decision":"deny","payload":refusal}))]);
        let tools = NativeTools::new(
            registry(&skills),
            selected(&denied, GET_FILE),
            Arc::new(FixtureSessions),
        );
        let reply = call_on(
            tools,
            GET_FILE,
            Map::from_iter([("cursor".into(), json!(cursor))]),
        )
        .await;
        (reply, denied.script.phases())
    });
    assert_eq!(denied_reply, refusal);
    assert_eq!(phases, ["before"]);
    assert_eq!(completion_state(&mut db), (vec![], json!({})));

    let (mixed, phases) = hub.runtime.block_on(selected_tool(
        &skills,
        GET_FILE,
        Map::from_iter([
            ("cursor".into(), json!(cursor)),
            ("path".into(), json!(PATH)),
        ]),
    ));
    assert_eq!(mixed["error_code"], "invalid_cursor");
    assert_eq!(phases, ["before"]);

    let mut payload: Json =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(cursor).expect("cursor encoding"))
            .expect("cursor payload");
    let mut wrong_kind = payload.clone();
    wrong_kind["kind"] = json!("skill");
    let wrong_kind =
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&wrong_kind).expect("wrong tool cursor"));
    let (wrong, phases) = hub.runtime.block_on(selected_tool(
        &skills,
        GET_FILE,
        Map::from_iter([("cursor".into(), json!(wrong_kind))]),
    ));
    assert_eq!(wrong["error_code"], "invalid_cursor");
    assert_eq!(wrong["message"], "Cursor belongs to a different tool");
    assert_eq!(phases, ["before"]);

    payload["path"] = json!("references/absent.md");
    let forged = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).expect("forged path cursor"));
    let (stale, phases) = hub.runtime.block_on(selected_tool(
        &skills,
        GET_FILE,
        Map::from_iter([("cursor".into(), json!(forged))]),
    ));
    assert_eq!(
        stale,
        json!({
            "success": false, "error_code": "stale_cursor", "message": "Cursor file no longer exists",
            "restart": "Call get_skill_file again without cursor to restart."
        })
    );
    assert_eq!(phases, ["before"]);
    assert_eq!(completion_state(&mut db), (vec![], json!({})));

    let (full, phases) = hub.runtime.block_on(selected_tool(
        &skills,
        GET_FILE,
        Map::from_iter([
            ("name".into(), json!(NAME)),
            ("path".into(), json!(PATH)),
            ("brief".into(), json!(false)),
        ]),
    ));
    assert_eq!(phases, ["before"]);
    assert_eq!(full["result"]["view"], "full");
    assert_eq!(full["result"]["file"]["file_type"], "reference");
    assert_eq!(full["result"]["file"]["size_bytes"], len);
    assert_eq!(full["result"]["file"]["content_hash"], "fixture-long");
    assert_ne!(full["result"]["page"]["content_hash"], "fixture-long");
    assert_eq!(full["result"]["page"]["complete"], false);
    assert_eq!(completion_state(&mut db), (vec![], json!({})));

    let mut remaining = content.as_str();
    loop {
        let page = &reply["result"]["page"];
        assert_eq!(reply["result"]["file"]["skill_name"], NAME);
        assert_eq!(reply["result"]["file"]["path"], PATH);
        let chunk = reply["result"]["file"]["content"]
            .as_str()
            .expect("reference page content");
        assert!(!chunk.is_empty());
        remaining = remaining
            .strip_prefix(chunk)
            .expect("ordered reference bytes");
        if remaining.is_empty() {
            assert_eq!(page, &json!({"complete":true,"next_cursor":null}));
            break;
        }
        assert_eq!(page["complete"], false);
        assert_eq!(completion_state(&mut db), (vec![], json!({})));
        let cursor = page["next_cursor"]
            .as_str()
            .expect("reference continuation cursor");
        let (next, phases) = hub.runtime.block_on(selected_tool(
            &skills,
            GET_FILE,
            Map::from_iter([("cursor".into(), json!(cursor))]),
        ));
        assert_eq!(
            next["result"]["view"], "brief",
            "the next reference page is routed: {next}"
        );
        assert_eq!(phases, ["before"]);
        reply = next;
    }
    assert_eq!(
        completion_state(&mut db),
        (vec![], json!({"loaded_skill_references":[IDENTITY]}))
    );
}

#[test]
fn routed_companion_manifest_matches_managed_files() {
    let hub = Hub::start();
    let mut db = connect_readwrite_without_grant(hub.run.url()).expect("connect the run database");
    seed_observer(&mut db);
    let skills = descriptor_fixture(hub.run.url());
    let (reply, phases) = hub.runtime.block_on(selected_tool(
        &skills,
        GET_FILES,
        Map::from_iter([("name".into(), json!(NAME))]),
    ));
    assert_eq!(
        reply["result"],
        json!({
            "skill_id":"4e000000-0000-4000-8000-000000000011",
            "name":NAME,
            "files":[{"file_type":"reference","path":"references/guide.md","size_bytes":20}],
            "total_files":1,"remaining_file_count":0,"next_after_path":null,"omitted_oversized_path_count":0
        }),
        "the managed manifest is routed: {reply}"
    );
    assert_eq!(phases, ["before"]);
    assert_eq!(completion_state(&mut db), (vec![], json!({})));

    let oversized_path = format!("references/{}.md", "long".repeat(260));
    db.execute(
        "INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes)
         VALUES ('4e000000-0000-4000-8000-000000000066', '4e000000-0000-4000-8000-000000000011',
                 $1, 'reference', 'Private fixture bytes', 'private-fixture-hash', 21),
                ('4e000000-0000-4000-8000-000000000077', '4e000000-0000-4000-8000-000000000022',
                 'references/other.md', 'reference', 'Other skill bytes', 'other-fixture-hash', 17)",
        &[&oversized_path],
    )
    .expect("seed omitted and unrelated manifest entries");
    let (filtered, phases) = hub.runtime.block_on(selected_tool(
        &skills,
        GET_FILES,
        Map::from_iter([
            ("name".into(), json!(NAME)),
            ("path_prefix".into(), json!("references/")),
            ("after_path".into(), json!("references/guide.md")),
        ]),
    ));
    assert_eq!(phases, ["before"]);
    assert_eq!(filtered["result"]["files"], json!([]));
    assert_eq!(filtered["result"]["total_files"], 0);
    assert_eq!(filtered["result"]["omitted_oversized_path_count"], 1);
    let filtered = filtered.to_string();
    for private in [
        oversized_path.as_str(),
        "references/other.md",
        "Private fixture bytes",
        "private-fixture-hash",
    ] {
        assert!(!filtered.contains(private));
    }
    assert_eq!(completion_state(&mut db), (vec![], json!({})));
}

#[test]
fn routed_get_skill_continues_single_entry() {
    let hub = Hub::start();
    let mut db = connect_readwrite_without_grant(hub.run.url()).expect("connect the run database");
    seed_observer(&mut db);
    let skills = descriptor_fixture(hub.run.url());
    let initial = hub.runtime.block_on(selected_delivery(
        &skills,
        Map::from_iter([("name".into(), json!(LONG))]),
    ));
    let initial = &initial["result"];
    assert_eq!(initial["view"], "brief");
    assert_eq!(initial["page"]["complete"], false);
    let content = format!("Active level: quick\n\n{}", long_observation());
    let head = initial["skill"]["content"]
        .as_str()
        .expect("first page content");
    let mut remaining = content
        .strip_prefix(head)
        .expect("first page matches the source");
    let mut page = initial["page"].clone();
    assert_eq!(completion_state(&mut db), (vec![], json!({})));
    while let Some(cursor) = page["next_cursor"].as_str() {
        let next = hub.runtime.block_on(selected_delivery(
            &skills,
            Map::from_iter([
                ("cursor".into(), json!(cursor)),
                ("session_id".into(), json!("#999999")),
            ]),
        ));
        let result = &next["result"];
        assert_eq!(
            result["view"], "brief",
            "expected a single-entry continuation: {next}"
        );
        let chunk = result["skill"]["content"]
            .as_str()
            .expect("continuation content");
        assert!(!chunk.is_empty());
        remaining = remaining
            .strip_prefix(chunk)
            .expect("continuation matches the source");
        page = result["page"].clone();
        if !remaining.is_empty() {
            assert_eq!(completion_state(&mut db), (vec![], json!({})));
        }
    }
    assert!(remaining.is_empty());
    assert_eq!(page["complete"], true);
    let (usage, variables) = completion_state(&mut db);
    assert_eq!(usage, [LONG], "credit the verified gateway session");
    assert_eq!(variables["loaded_skills"], json!([LONG]));
}

#[test]
fn routed_get_skill_rejects_stale_full_cursor_without_completion() {
    let hub = Hub::start();
    let mut db = connect_readwrite_without_grant(hub.run.url()).expect("connect the run database");
    seed_observer(&mut db);
    let skills = descriptor_fixture(hub.run.url());
    let initial = hub.runtime.block_on(selected_delivery(
        &skills,
        Map::from_iter([
            (
                "skill_id".into(),
                json!("4e000000-0000-4000-8000-000000000099"),
            ),
            ("name".into(), json!(LONG)),
            ("level".into(), json!("deep")),
            ("brief".into(), json!(false)),
        ]),
    ));
    let result = &initial["result"];
    assert_eq!(result["view"], "full");
    assert_eq!(result["skill"]["name"], LONG);
    let content = format!("Active level: deep\n\n{}", long_observation());
    let end = result["page"]["end_byte"]
        .as_u64()
        .expect("full page end byte");
    let head = result["skill"]["content"]
        .as_str()
        .expect("first full page content");
    assert!(content.starts_with(head));
    assert_eq!(end, head.len() as u64);
    assert_eq!(result["page"]["total_bytes"], content.len());
    assert_eq!(result["page"]["complete"], false);
    let cursor = result["page"]["next_cursor"]
        .as_str()
        .expect("full continuation cursor");
    assert_eq!(completion_state(&mut db), (vec![], json!({})));

    db.execute(
        "UPDATE skills SET content = $1 WHERE name = $2",
        &[&"Updated notes.", &LONG],
    )
    .expect("change the fixture skill after issuing its cursor");
    let stale = hub.runtime.block_on(selected_delivery(
        &skills,
        Map::from_iter([("cursor".into(), json!(cursor))]),
    ));
    assert_eq!(stale["error_code"], "stale_cursor");
    assert_eq!(
        stale["message"],
        "Skill content changed after the cursor was issued"
    );
    assert_eq!(completion_state(&mut db), (vec![], json!({})));
}

#[test]
fn selected_skill_delivery_uses_verified_dispatch_project() {
    let hub = Hub::start();
    let mut db = connect_readwrite_without_grant(hub.run.url()).expect("connect the run database");
    for (id, project, content) in [
        (
            "4e000000-0000-4000-8000-000000000011",
            PROJECT,
            "# Opening hours\n\nThe library opens at nine.",
        ),
        (
            "4e000000-0000-4000-8000-000000000022",
            DISPATCH_PROJECT,
            DISPATCH_CONTENT,
        ),
    ] {
        db.execute(
            "INSERT INTO skills (id, project_id, name, description, content, source)
             VALUES ($1::text::uuid, $2::text::uuid, $3, 'Fixture notes', $4, 'project')",
            &[&id, &project, &NAME, &content],
        )
        .expect("seed same-name project skills");
    }
    drop(db);

    hub.runtime.block_on(async {
        let pool = Pool::build(
            hub.run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-skills-mcp-delivery-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a Skills registry pool");
        let skills = Arc::new(SkillsRegistry::new(pool, |_| {}));
        let arguments = Map::from_iter([("name".to_owned(), json!(NAME))]);
        let tools = registry(&skills);
        let default = BackendTable::compiled_default(&tools);
        assert_eq!(
            default.entries().collect::<Vec<_>>(),
            [
                (&ToolKey::new(SERVER, TOOL), Backend::Proxy),
                (&ToolKey::new(SERVER, GET_FILE), Backend::Proxy),
                (&ToolKey::new(SERVER, GET_FILES), Backend::Proxy),
                (&ToolKey::new(SERVER, LIST), Backend::Proxy),
                (
                    &ToolKey::new(SERVER, "move_skill_to_installed"),
                    Backend::Proxy
                ),
                (
                    &ToolKey::new(SERVER, "move_skill_to_project"),
                    Backend::Proxy
                ),
                (&ToolKey::new(SERVER, "remove_skill"), Backend::Proxy),
                (&ToolKey::new(SERVER, "restore_skill"), Backend::Proxy),
                (&ToolKey::new(SERVER, SEARCH), Backend::Proxy),
                (&ToolKey::new(SERVER, "update_skill"), Backend::Proxy),
            ]
        );
        assert_eq!(
            call(tools, default, arguments.clone()).await,
            json!({"success": false, "error": "no fixture tool is upstream"})
        );

        let refusal = json!({"success": false, "error": "fixture policy refused delivery"});
        let denied = Worker::new([Step::Result(
            json!({"decision": "deny", "payload": refusal}),
        )]);
        assert_eq!(
            call(
                registry(&skills),
                selected(&denied, TOOL),
                arguments.clone()
            )
            .await,
            refusal
        );
        assert_eq!(denied.script.phases(), ["before"]);

        let allowed = Worker::new([Step::Result(json!({
            "decision": "allow",
            "server_name": SERVER,
            "tool_name": TOOL,
            "arguments": arguments,
            "effective_session_id": SESSION,
            "project_id": PROJECT,
            "dispatch_project_id": DISPATCH_PROJECT,
            "outcome_class": "allowed",
        }))]);
        let result = call(
            registry(&skills),
            selected(&allowed, TOOL),
            arguments.clone(),
        )
        .await;
        assert_eq!(allowed.script.phases(), ["before"]);
        assert_eq!(
            result.pointer("/result/skill/content"),
            Some(&json!(DISPATCH_CONTENT)),
            "the selected native entry must deliver the dispatch project's skill: {result}",
        );

        let exact = selected_delivery(
            &skills,
            Map::from_iter([
                ("name".into(), json!(NAME)),
                (
                    "skill_id".into(),
                    json!("4e000000-0000-4000-8000-000000000011"),
                ),
            ]),
        )
        .await;
        assert_eq!(
            exact["result"]["skill"]["content"], "# Opening hours\n\nThe library opens at nine.",
            "an exact live ID takes precedence over the dispatch project's same-name skill",
        );

        let rejected = registry(&skills)
            .call(
                SERVER,
                TOOL,
                ToolContext {
                    session_id: Some(SESSION.into()),
                    project_id: Some(DISPATCH_PROJECT.into()),
                    ..ToolContext::default()
                },
                Json::Object(arguments),
            )
            .await;
        assert!(matches!(
            rejected,
            Err(ToolError::Failed { code, .. }) if code == "CALLER_REQUIRED"
        ));
    });
}

const SECOND: &str = "fixture-bird-count";
const LONG: &str = "fixture-long-observation";
const GUIDE: &str = "fixture-field-notes:references/guide.md";

fn long_observation() -> String {
    "Observation entry.\n".repeat(1_000)
}

async fn observe_batch(
    hub: &Hub,
    skills: &Arc<SkillsRegistry>,
    arguments: Map<String, Json>,
) -> Json {
    let worker = Worker::new([
        Step::Result(json!({
            "decision": "allow", "server_name": SERVER, "tool_name": TOOL,
            "arguments": arguments, "effective_session_id": SESSION, "project_id": PROJECT,
            "dispatch_project_id": DISPATCH_PROJECT, "outcome_class": "allowed",
        })),
        after_ran(),
    ]);
    let tools = NativeTools::new(
        registry(skills),
        selected(&worker, TOOL),
        Arc::new(FixtureSessions),
    )
    .with_post_dispatch(Arc::new(Completion::new(
        worker.handle(),
        Arc::clone(&hub.pool),
    )));
    let result = call_on(tools, TOOL, arguments).await;
    assert!(
        result.pointer("/result/page").is_some(),
        "the selected route must return a batch page: {result}"
    );
    assert_eq!(worker.script.phases(), ["before", "after"]);
    let observed = &worker.script.requests()[1];
    assert_eq!(observed["effective_session_id"], SESSION);
    assert_eq!(observed["dispatch_project_id"], DISPATCH_PROJECT);
    assert_eq!(observed["result"], result);
    result
}

#[derive(Clone, Default)]
struct Diagnostics(Arc<Mutex<Vec<u8>>>);

impl Write for Diagnostics {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("diagnostic buffer").write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn completion_state(db: &mut postgres::Client) -> (Vec<String>, Json) {
    let usage = db
        .query(
            "SELECT skill_name FROM session_skills WHERE session_id = $1::text::uuid ORDER BY skill_name",
            &[&SESSION],
        )
        .expect("read fixture usage")
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    let variables = db
        .query_opt(
            "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
            &[&SESSION],
        )
        .expect("read fixture variables")
        .map_or_else(|| json!({}), |row| row.get(0));
    (usage, variables)
}

fn seed_observer(db: &mut postgres::Client) {
    db.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash) VALUES
           ('4e000000-0000-4000-8000-000000000001', 'observer@example.test', 'Observer', 'fixture');
         INSERT INTO machines (id, owner_user_id) VALUES
           ('4e000000-0000-4000-8000-000000000002', '4e000000-0000-4000-8000-000000000001');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id) VALUES
           ('{SESSION}', 'observer-fixture', '4e000000-0000-4000-8000-000000000002', 'codex', '{PROJECT}');"
    ))
    .expect("seed the observer session");
    for (id, name, content) in [
        (
            "4e000000-0000-4000-8000-000000000011",
            NAME,
            DISPATCH_CONTENT.to_owned(),
        ),
        (
            "4e000000-0000-4000-8000-000000000022",
            SECOND,
            "Count the birds.".to_owned(),
        ),
        (
            "4e000000-0000-4000-8000-000000000033",
            LONG,
            long_observation(),
        ),
    ] {
        db.execute(
            "INSERT INTO skills (id, project_id, name, description, content, source, metadata)
             VALUES ($1::text::uuid, $2::text::uuid, $3, 'Observer fixture', $4, 'project', $5)",
            &[
                &id,
                &DISPATCH_PROJECT,
                &name,
                &content,
                &json!({"gobby":{"default_level":"quick","levels":["quick","deep"]}}),
            ],
        )
        .expect("seed a dispatch project instruction");
    }
    db.batch_execute(
        "INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes)
         VALUES ('4e000000-0000-4000-8000-000000000044', '4e000000-0000-4000-8000-000000000011',
                 'references/guide.md', 'reference', 'Use the tally sheet.', 'fixture', 20)",
    )
    .expect("seed the reference");
}

#[test]
fn native_batch_output_credits_the_existing_observer() {
    let hub = Hub::start();
    let mut db = connect_readwrite_without_grant(hub.run.url()).expect("connect the run database");
    seed_observer(&mut db);
    let skills = hub.runtime.block_on(async {
        let pool = Pool::build(
            hub.run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-skills-observer-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a Skills registry pool");
        Arc::new(SkillsRegistry::new(pool, |_| {}))
    });
    let batch = Map::from_iter([
        ("names".into(), json!([NAME, GUIDE, SECOND, NAME])),
        ("levels".into(), json!({(NAME): "deep"})),
    ]);
    let page = json!({
        "result": {
            "view": "brief",
            "instructions": [
                {"identity": NAME, "content": format!("Active level: deep\n\n{DISPATCH_CONTENT}\n<!-- end: {NAME} -->\n")},
                {"identity": GUIDE, "content": format!("Use the tally sheet.\n<!-- end: {GUIDE} -->\n")},
                {"identity": SECOND, "content": format!("Active level: quick\n\nCount the birds.\n<!-- end: {SECOND} -->\n")},
            ],
            "page": {"completed": [NAME, GUIDE, SECOND], "complete": true, "next_cursor": null},
        },
    });

    let delivered = hub
        .runtime
        .block_on(observe_batch(&hub, &skills, batch.clone()));
    assert_eq!(
        delivered, page,
        "the gateway must deliver the completed batch envelope"
    );
    let credited = (
        vec![SECOND.to_owned(), NAME.to_owned()],
        json!({"loaded_skills": [NAME, SECOND], "loaded_skill_references": [GUIDE],
               "fixture_field_notes_level": "deep", "fixture_bird_count_level": "quick"}),
    );
    assert_eq!(completion_state(&mut db), credited);
    assert_eq!(
        hub.runtime
            .block_on(observe_batch(&hub, &skills, batch.clone())),
        page
    );
    assert_eq!(completion_state(&mut db), credited);

    let mut partial = hub.runtime.block_on(observe_batch(
        &hub,
        &skills,
        Map::from_iter([("names".into(), json!([LONG]))]),
    ));
    assert_eq!(partial["result"]["page"]["complete"], false);
    let body = format!(
        "Active level: quick\n\n{}<!-- end: {LONG} -->\n",
        long_observation()
    );
    let mut remaining = body.as_str();
    loop {
        let chunk = partial["result"]["instructions"][0]["content"]
            .as_str()
            .expect("each long-observation page carries content");
        assert!(!chunk.is_empty(), "each continuation advances the body");
        remaining = remaining
            .strip_prefix(chunk)
            .expect("pages serve the original body in order");
        let page = &partial["result"]["page"];
        if remaining.is_empty() {
            assert_eq!(
                page,
                &json!({"completed": [LONG], "complete": true, "next_cursor": null})
            );
            break;
        }
        assert_eq!(page["complete"], false);
        assert_eq!(page["completed"], json!([]));
        assert_eq!(completion_state(&mut db), credited);
        let cursor = page["next_cursor"]
            .as_str()
            .expect("an unfinished instruction has a continuation");
        partial = hub.runtime.block_on(observe_batch(
            &hub,
            &skills,
            Map::from_iter([("cursor".into(), json!(cursor))]),
        ));
    }
    assert_eq!(
        completion_state(&mut db).1["loaded_skills"],
        json!([NAME, SECOND, LONG])
    );

    db.batch_execute("DELETE FROM session_skills; DELETE FROM session_variables")
        .expect("reset the isolated completion ledgers");
    let refusal = json!({"success": false, "error": "fixture policy refused delivery"});
    hub.runtime.block_on(async {
        let denied = Worker::new([Step::Result(
            json!({"decision": "deny", "payload": refusal}),
        )]);
        let tools = NativeTools::new(
            registry(&skills),
            selected(&denied, TOOL),
            Arc::new(FixtureSessions),
        )
        .with_post_dispatch(Arc::new(Completion::new(
            denied.handle(),
            Arc::clone(&hub.pool),
        )));
        assert_eq!(call_on(tools, TOOL, batch.clone()).await, refusal);
        assert_eq!(denied.script.phases(), ["before"]);
    });
    assert_eq!(completion_state(&mut db), (vec![], json!({})));

    db.batch_execute(
        "ALTER TABLE session_variables ADD CONSTRAINT fixture_private_tracking_refusal CHECK (false)",
    )
    .expect("force the isolated completion transaction to roll back");
    let diagnostics = Diagnostics::default();
    let writer = diagnostics.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    // CallEntry detaches the handler. Run it on this thread so its private
    // event reaches the scoped subscriber without changing global tracing.
    let diagnostic_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime for the scoped diagnostic");
    let after_failure = tracing::subscriber::with_default(subscriber, || {
        diagnostic_runtime.block_on(observe_batch(&hub, &skills, batch))
    });
    assert_eq!(
        serde_json::to_vec(&after_failure).unwrap(),
        serde_json::to_vec(&delivered).unwrap()
    );
    assert_eq!(completion_state(&mut db), (vec![], json!({})));
    let output = diagnostics.0.lock().expect("diagnostic buffer");
    assert_eq!(
        String::from_utf8_lossy(&output)
            .matches("Best-effort completed skill tracking failed")
            .count(),
        1,
    );
}

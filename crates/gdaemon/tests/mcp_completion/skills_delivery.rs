use super::{
    Backend, BackendTable, CallEntry, CanonicalCall, DISPATCH_PROJECT, EntryCall, FixtureSessions,
    Hub, Json, Map, NativeTools, NoUpstream, PROJECT, Preflight, Registry, Request, SESSION, Step,
    ToolContext, ToolError, ToolKey, ToolRegistry, Worker, connect_readwrite_without_grant, json,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_skills::{mcp::DeliveryFamily, registry::Registry as SkillsRegistry};
use std::sync::Arc;
use std::time::Duration;

const SERVER: &str = "gobby-skills";
const TOOL: &str = "get_skill";
const NAME: &str = "fixture-field-notes";
const DISPATCH_CONTENT: &str = "# Field notes\n\nRecord the observation date.";

fn registry(skills: &Arc<SkillsRegistry>) -> ToolRegistry {
    ToolRegistry::new(vec![Box::new(DeliveryFamily::new(Arc::clone(skills)))])
        .expect("the dormant delivery family composes")
}

async fn call(registry: ToolRegistry, table: BackendTable, arguments: Map<String, Json>) -> Json {
    let entry = CallEntry::new(
        Arc::new(NativeTools::new(registry, table, Arc::new(FixtureSessions))),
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
                tool: TOOL.into(),
                arguments,
            },
        })
        .await
        .expect("the fixture session resolves")
}

fn selected(worker: &Worker) -> BackendTable {
    BackendTable::new(
        [(ToolKey::new(SERVER, TOOL), Backend::Native)],
        Some(Arc::new(Preflight::new(worker.handle()))),
    )
    .expect("the native entry requires preflight")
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
            [(&ToolKey::new(SERVER, TOOL), Backend::Proxy)]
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
            call(registry(&skills), selected(&denied), arguments.clone()).await,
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
        let result = call(registry(&skills), selected(&allowed), arguments.clone()).await;
        assert_eq!(allowed.script.phases(), ["before"]);
        assert_eq!(
            result.pointer("/result/skill/content"),
            Some(&json!(DISPATCH_CONTENT)),
            "the selected native entry must deliver the dispatch project's skill: {result}",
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

//! Stored result contracts through the production MCP registry.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gobby_core::family::Extensions;
use gobby_core::mcp::{ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::tool_results::store::{SaveRequest, save};
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_daemon::mcp::routing::{Backend, BackendTable};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};

use crate::fixture_database::migrated_database;

const SERVER: &str = "gobby-results";
const PAGE: &str = "get_tool_result";
const SEARCH: &str = "search_tool_result";
const PROJECT: &str = "71000000-0000-4000-8000-000000000001";
const OTHER_PROJECT: &str = "71000000-0000-4000-8000-000000000002";

fn fixture(test: impl AsyncFnOnce(Arc<Pool>, ToolRegistry) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-test-tool-results".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?);
    let outcome = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async move {
            let client = pool.get().await?;
            client
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'own'),
                     ($2::text::uuid, 'other')",
                    &[&PROJECT, &OTHER_PROJECT],
                )
                .await?;
            drop(client);
            let registry = production_registry(&mut ServeDeps {
                composer_release: None,
                pool: Arc::clone(&pool),
                services: &mut Extensions::new(),
                #[cfg(unix)]
                worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                    tokio::sync::watch::channel(None).1,
                ),
            })?;
            test(pool, registry).await
        });
    database.teardown()?;
    outcome
}

async fn store(pool: &Pool, content: &str, kind: &str, total_chars: usize) -> Result<String> {
    let stored = save(
        pool,
        &SaveRequest {
            project_id: PROJECT,
            session_id: None,
            server_name: "fixture",
            tool_name: "produce_result",
            content,
            content_kind: kind,
            total_chars,
            chunk_chars: 200,
        },
    )
    .await?;
    Ok(stored.result_id)
}

async fn call(registry: &ToolRegistry, tool: &str, project: Option<&str>, args: Value) -> Value {
    registry
        .call(
            SERVER,
            tool,
            ToolContext {
                project_id: project.map(str::to_owned),
                ..ToolContext::default()
            },
            args,
        )
        .await
        .expect("native stored-result answer")
}

#[test]
fn stored_result_tools_register_incumbent_schemas_and_remain_dormant() -> Result<()> {
    fixture(async |_, registry| {
        let table = BackendTable::compiled_default(&registry);
        let id = json!({"type": "string", "minLength": 1, "maxLength": 64});
        for (name, schema) in [
            (
                PAGE,
                json!({"type": "object", "properties": {
                    "result_id": id,
                    "offset": {"type": "integer", "minimum": 0, "default": 0},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 999488, "default": 1000}
                }, "required": ["result_id"]}),
            ),
            (
                SEARCH,
                json!({"type": "object", "properties": {
                    "result_id": id,
                    "query": {"type": "string", "minLength": 1, "maxLength": 1000},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 5}
                }, "required": ["result_id", "query"]}),
            ),
        ] {
            let definition = registry
                .tool(SERVER, name)
                .expect("native result descriptor");
            assert_eq!(definition.input_schema(), &schema);
            assert!(definition.read_only());
            assert_eq!(table.backend(SERVER, name), Backend::Proxy);
        }
        Ok(())
    })
}

#[test]
fn stored_result_pages_keep_unicode_offsets_and_the_truncated_total() -> Result<()> {
    fixture(async |pool, registry| {
        let id = store(&pool, "aé🚀z", "text", 9).await?;
        let first = call(
            &registry,
            PAGE,
            Some(PROJECT),
            json!({"result_id": id, "offset": 1, "limit": 2}),
        )
        .await;
        assert_eq!(
            first,
            json!({"content":"é🚀", "offset":1, "next_offset":3, "total_chars":9, "stored_chars":4})
        );
        let last = call(
            &registry,
            PAGE,
            Some(PROJECT),
            json!({"result_id": id, "offset": 3, "limit": 999488}),
        )
        .await;
        assert_eq!(
            last,
            json!({"content":"z", "offset":3, "next_offset":null, "total_chars":9, "stored_chars":4})
        );

        pool.get()
            .await?
            .execute(
                "INSERT INTO config_store (key, value)
                 VALUES ('tool_result_offload.max_envelope_chars', '2000')
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[],
            )
            .await?;
        let escaped = "🚀\\".repeat(1500);
        let id = store(&pool, &escaped, "text", 3000).await?;
        let bounded = call(
            &registry,
            PAGE,
            Some(PROJECT),
            json!({"result_id": id, "limit": 999488}),
        )
        .await;
        let prefix = bounded["content"].as_str().expect("page text");
        assert!(!prefix.is_empty() && escaped.starts_with(prefix));
        assert_eq!(bounded["next_offset"], prefix.chars().count());
        assert_eq!(bounded["stored_chars"], 3000);
        // Python's JSON adds one space after each colon and comma in this flat object.
        assert!(
            bounded.to_string().chars().count() + 9 <= 1488,
            "escaped response budget"
        );
        Ok(())
    })
}

#[test]
fn stored_result_search_hydrates_only_the_selected_results_chunks() -> Result<()> {
    fixture(async |pool, registry| {
        let contents = r#"{"data":"distinctive gateway payload"}"#;
        let total = contents.chars().count();
        let id = store(&pool, contents, "json", total).await?;
        store(&pool, "distinctive unrelated payload", "text", 30).await?;
        let found = call(
            &registry,
            SEARCH,
            Some(PROJECT),
            json!({"result_id": id, "query": "distinctive"}),
        )
        .await;
        assert_eq!(found["result_id"], id);
        assert_eq!(found["total_chars"], total);
        let matches = found["matches"].as_array().expect("search matches");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["ordinal"], 0);
        assert_eq!(matches[0]["start_offset"], 0);
        assert_eq!(matches[0]["end_offset"], total);
        assert_eq!(matches[0]["content"], contents);
        assert!(
            matches[0]["score"]
                .as_f64()
                .is_some_and(|score| score > 0.0)
        );
        Ok(())
    })
}

#[test]
fn stored_result_tools_conceal_malformed_expired_and_out_of_scope_ids() -> Result<()> {
    fixture(async |pool, registry| {
        let active = store(&pool, "live payload", "text", 12).await?;
        let expired = store(&pool, "old payload", "text", 11).await?;
        pool.get()
            .await?
            .execute(
                "UPDATE tool_results SET created_at = now() - interval '4000 days'
                 WHERE id = $1::text::uuid",
                &[&expired],
            )
            .await?;
        for (id, project) in [
            ("malformed", Some(PROJECT)),
            (expired.as_str(), Some(PROJECT)),
            (active.as_str(), Some(OTHER_PROJECT)),
            (active.as_str(), None),
        ] {
            let page = call(&registry, PAGE, project, json!({"result_id": id})).await;
            let search = call(
                &registry,
                SEARCH,
                project,
                json!({"result_id": id, "query": "payload"}),
            )
            .await;
            assert_eq!(page, search);
            assert_eq!(page["success"], false);
            assert!(page["error"].as_str().is_some_and(|error| {
                error.starts_with("result_id not found or expired (")
                    && error.ends_with("-day retention)")
            }));
        }
        Ok(())
    })
}

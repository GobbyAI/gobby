use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use gobby_core::admission::{Admission, Caller};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::mcp::{ToolContext, ToolError, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::mcp::routing::{Backend, BackendTable};
use gobby_skills::family::{SKILLS, SkillsFamily};
use gobby_skills::hubs::{HubReads, HubSkill, HubSummary};
use gobby_skills::mcp::DeliveryFamily;
use gobby_skills::registry::Registry;
use serde_json::{Value, json};
use tower_service::Service;

const SERVER: &str = "gobby-skills";
const LIST: &str = "/api/skills/hubs";
const SEARCH: &str = "/api/skills/hubs/search";

fn fixture_hubs() -> Arc<HubReads> {
    let hubs = vec![
        HubSummary {
            name: "zeta".into(),
            kind: "fixture-catalog".into(),
            base_url: Some("https://catalog.invalid".into()),
            repo: None,
            auth_key_name: None,
            auth_configured: true,
        },
        HubSummary {
            name: "offline".into(),
            kind: "fixture-catalog".into(),
            base_url: Some("https://fixture-user@catalog.invalid".into()),
            repo: None,
            auth_key_name: Some("fixture-secret-name".into()),
            auth_configured: false,
        },
        HubSummary {
            name: "alpha".into(),
            kind: "fixture-collection".into(),
            base_url: Some("https://catalog.invalid?fixture=marker".into()),
            repo: Some("fixture/field-notes".into()),
            auth_key_name: None,
            auth_configured: true,
        },
    ];
    Arc::new(HubReads::new(
        hubs,
        NonZeroUsize::new(2).expect("two fixture providers can search at once"),
        async |hub, query, limit| {
            if hub == "offline" {
                return Err(DomainError::new(
                    DomainErrorClass::Unavailable,
                    "private fixture diagnostic",
                ));
            }
            Ok((0..limit.clamp(0, 2))
                .map(|index| HubSkill {
                    slug: format!("{hub}-{index}"),
                    display_name: format!("Fixture {index}"),
                    description: query.clone(),
                    version: None,
                    score: None,
                })
                .collect())
        },
    ))
}

fn projected_hubs(http: bool) -> Value {
    let mut hubs = [
        json!({"name":"zeta", "type":"fixture-catalog", "base_url":"https://catalog.invalid", "auth_required":false, "auth_configured":true}),
        json!({"name":"offline", "type":"fixture-catalog", "base_url":null, "auth_required":true, "auth_configured":false, "auth_key_name":"fixture-secret-name"}),
        json!({"name":"alpha", "type":"fixture-collection", "base_url":null, "auth_required":false, "auth_configured":true}),
    ];
    if http {
        hubs[0]["repo"] = Value::Null;
        hubs[1]["repo"] = Value::Null;
        hubs[2]["repo"] = json!("fixture/field-notes");
    }
    json!(hubs)
}

fn hit(hub: &str, query: &str) -> Value {
    json!({"slug":format!("{hub}-0"), "display_name":"Fixture 0", "description":query, "hub_name":hub, "version":null, "score":null})
}

fn request(uri: &str) -> Result<Request<Body>> {
    Ok(Request::builder()
        .uri(uri)
        .extension(Admission::Admitted(Caller::ApiKey {
            user_id: "fixture-user".into(),
            machine_id: "fixture-machine".into(),
            key_id: "fixture-key".into(),
        }))
        .body(Body::empty())?)
}

fn claims(family: &SkillsFamily, uri: &str) -> Result<bool> {
    let (parts, _) = request(uri)?.into_parts();
    Ok(<SkillsFamily as RouteFamily<()>>::claims(family, &parts))
}

async fn http(router: &mut Router, uri: &str) -> Result<(StatusCode, Value)> {
    let response = router.call(request(uri)?).await?;
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 64 * 1024).await?;
    Ok((parts.status, serde_json::from_slice(&bytes)?))
}

fn mcp(hubs: Option<Arc<HubReads>>) -> Result<ToolRegistry> {
    // The delivery registrar requires a lazy pool. Hub reads never acquire a connection.
    let pool = Pool::build(
        "postgresql://fixture@127.0.0.1:1/fixture",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-skills-hub-fixture".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?;
    let family = DeliveryFamily::new(Arc::new(Registry::new(pool, |_| {})));
    let family = match hubs {
        Some(hubs) => family.with_hub_reads(hubs),
        None => family,
    };
    Ok(ToolRegistry::new(vec![Box::new(family)])?)
}

#[tokio::test]
async fn unbound_hub_reads_keep_http_and_mcp_on_proxy() -> Result<()> {
    let mcp = mcp(None)?;
    let table = BackendTable::compiled_default(&mcp);
    assert_eq!(
        <SkillsFamily as RouteFamily<()>>::default_backend(&SKILLS),
        RouteBackend::Proxy
    );
    for (path, tool) in [(LIST, "list_hubs"), (SEARCH, "search_hub")] {
        assert!(!claims(&SKILLS, path)?);
        assert_eq!(table.backend(SERVER, tool), Backend::Proxy);
        assert!(matches!(
            mcp.call(SERVER, tool, ToolContext::default(), json!({}))
                .await,
            Err(ToolError::UnknownTool { .. })
        ));
    }
    Ok(())
}

#[tokio::test]
async fn bound_http_hub_list_matches_public_projection() -> Result<()> {
    let family = SkillsFamily::default().with_hub_reads(fixture_hubs());
    assert!(
        claims(&family, LIST)?,
        "bound hub list must claim its GET path"
    );
    assert_eq!(
        <SkillsFamily as RouteFamily<()>>::default_backend(&family),
        RouteBackend::Proxy
    );
    let mut router = <SkillsFamily as RouteFamily<()>>::router(&family);
    assert_eq!(
        http(&mut router, LIST).await?,
        (StatusCode::OK, json!({"hubs":projected_hubs(true)}))
    );
    let mut unauthenticated = request(LIST)?;
    unauthenticated
        .extensions_mut()
        .insert(Admission::Unauthenticated);
    assert_eq!(
        router.call(unauthenticated).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    Ok(())
}

#[tokio::test]
async fn bound_http_hub_search_selects_providers_and_preserves_partial_results() -> Result<()> {
    let family = SkillsFamily::default().with_hub_reads(fixture_hubs());
    assert!(
        claims(&family, SEARCH)?,
        "bound hub search must claim its GET path"
    );
    let mut router = <SkillsFamily as RouteFamily<()>>::router(&family);
    assert_eq!(
        http(&mut router, "/api/skills/hubs/search?q=field+notes&limit=1").await?,
        (
            StatusCode::OK,
            json!({"query":"field notes", "results":[hit("zeta", "field notes"),hit("alpha", "field notes")], "count":2,"hub_errors":{"offline":"Hub search failed"}})
        )
    );
    assert_eq!(
        http(
            &mut router,
            "/api/skills/hubs/search?q=field+notes&hub_name=alpha&limit=1"
        )
        .await?,
        (
            StatusCode::OK,
            json!({"query":"field notes", "results":[hit("alpha", "field notes")], "count":1,"hub_errors":{}})
        )
    );
    assert_eq!(
        http(&mut router, SEARCH).await?.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    Ok(())
}

#[tokio::test]
async fn bound_mcp_hub_list_matches_descriptor_and_projection() -> Result<()> {
    let mcp = mcp(Some(fixture_hubs()))?;
    let tool = mcp
        .tool(SERVER, "list_hubs")
        .expect("bound hub list descriptor");
    assert!(tool.read_only());
    assert_eq!(
        tool.description(),
        "List all configured skill hubs. Returns hub names and types."
    );
    assert_eq!(tool.input_schema()["properties"], json!({}));
    assert_eq!(
        BackendTable::compiled_default(&mcp).backend(SERVER, "list_hubs"),
        Backend::Proxy
    );
    assert_eq!(
        mcp.call(SERVER, "list_hubs", ToolContext::default(), json!({}))
            .await?,
        json!({"success":true, "count":3, "hubs":projected_hubs(false)})
    );
    Ok(())
}

#[tokio::test]
async fn bound_mcp_hub_search_matches_descriptor_and_safe_provider_results() -> Result<()> {
    let mcp = mcp(Some(fixture_hubs()))?;
    let tool = mcp
        .tool(SERVER, "search_hub")
        .expect("bound hub search descriptor");
    assert!(tool.read_only());
    assert_eq!(
        tool.description(),
        "Search for skills across configured hubs. Returns ranked results from all or specific hubs."
    );
    assert_eq!(tool.input_schema()["required"], json!(["query"]));
    assert_eq!(tool.input_schema()["properties"]["limit"]["default"], 20);
    assert_eq!(
        BackendTable::compiled_default(&mcp).backend(SERVER, "search_hub"),
        Backend::Proxy
    );
    let search = |arguments| mcp.call(SERVER, "search_hub", ToolContext::default(), arguments);
    assert_eq!(
        search(json!({"query":" field notes ","limit":1})).await?,
        json!({"success":true,"count":2,"results":[hit("zeta", "field notes"),hit("alpha", "field notes")],"hub_errors":{"offline":"Hub search failed"}})
    );
    assert_eq!(
        search(json!({"query":"field notes","hub_name":"missing"})).await?,
        json!({"success":true,"count":0,"results":[],"hub_errors":{"missing":"Unknown hub: missing"}})
    );
    assert_eq!(
        search(json!({"query":"  "})).await?,
        json!({"success":false,"error":"Query is required and cannot be empty"})
    );
    assert!(matches!(
        search(json!({})).await,
        Err(ToolError::InvalidArguments(_))
    ));
    Ok(())
}

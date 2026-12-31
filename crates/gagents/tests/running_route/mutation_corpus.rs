use super::*;

async fn replay(family: &AgentsFamily, recording: &str, admission: Admission) -> TestResult {
    let case: Value = serde_json::from_str(recording)?;
    let path = case["request"]["path"].as_str().expect("recorded path");
    let claims = <AgentsFamily as RouteFamily<()>>::route_claims(family);
    assert!(
        claims
            .iter()
            .any(|claim| claim.matches(&Method::POST, path, false)),
        "native POST claim for {path}"
    );
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&case["request"]["body"])?))?;
    request.extensions_mut().insert(admission);
    let response = <AgentsFamily as RouteFamily<()>>::serve_claim(
        family,
        &(),
        ([127, 0, 0, 1], 4100).into(),
        request,
    )
    .await
    .expect_err("the native family answers the recorded mutation");
    assert_eq!(
        Some(u64::from(response.status().as_u16())),
        case["response"]["status"].as_u64()
    );
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
    assert_eq!(body, case["response"]["body"]);
    Ok(())
}

#[tokio::test]
async fn cancel_route_matches_python() -> TestResult {
    replay(
        &AgentsFamily::new(),
        include_str!("../../../../tests/contracts/v3/agents_http_admission_post_agents_runs_run_id_cancel_none.json"),
        Admission::Unauthenticated,
    ).await?;
    let fixture = Fixture::open(0).await?;
    replay(
        &fixture.family,
        include_str!("../../../../tests/contracts/v3/agents_http_cancel_unknown.json"),
        Admission::Admitted(Caller::BreakGlass),
    )
    .await
}

#[tokio::test]
async fn cleanup_route_matches_python() -> TestResult {
    replay(
        &AgentsFamily::new(),
        include_str!(
            "../../../../tests/contracts/v3/agents_http_admission_post_agents_cleanup_none.json"
        ),
        Admission::Unauthenticated,
    )
    .await?;
    let fixture = Fixture::open(0).await?;
    replay(
        &fixture.family,
        include_str!("../../../../tests/contracts/v3/agents_http_cleanup_timeout_invalid.json"),
        Admission::Admitted(Caller::BreakGlass),
    )
    .await
}

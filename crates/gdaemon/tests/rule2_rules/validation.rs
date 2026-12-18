//! Rule authoring diagnostics and publication boundaries.

use super::{DETAIL, PROBE, RULES, TOGGLE, definition, seed, status, stored};
use crate::rule2_support::Fixture;
use anyhow::{Context, Result};
use axum::http::Method;
use serde_json::{Value, json};

fn definition_with_unresolved_variables() -> (Value, Value) {
    let mut body = definition("synthetic-group");
    body["when"] = json!("synthetic_runtime_flag");
    body["effects"][0]["when"] = json!("synthetic_effect_flag");
    let warnings = json!([
        {
            "field": "when",
            "code": "unresolved",
            "message": "Invalid expression: Runtime variable 'synthetic_runtime_flag' is unavailable",
        },
        {
            "field": "effects.0.when",
            "code": "unresolved",
            "message": "Invalid expression: Runtime variable 'synthetic_effect_flag' is unavailable",
        },
    ]);
    (body, warnings)
}

#[tokio::test]
async fn rule_detail_returns_ordered_dry_run_warnings() -> Result<()> {
    let fixture = Fixture::open().await?;
    let (body, warnings) = definition_with_unresolved_variables();
    let before = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    let created = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&created, 201, "warnings-only rule publishes");
    assert_eq!(created.body["rule"]["warnings"], warnings);
    let after = stored(&fixture).await?;
    assert_eq!(after["rules"][0]["id"], created.body["rule"]["id"]);
    let revision = before["revision"].as_i64().context("rules revision")? + 1;
    assert_eq!(after["revision"], revision);
    assert_eq!(
        revisions.through_fence().await?,
        [format!("rules:{revision}")]
    );
    let frames = fixture.frames();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["event"], "rule_created");
    assert_eq!(frames[0]["definition_id"], created.body["rule"]["id"]);
    assert!(
        !fixture
            .home()
            .join("workflows/rules")
            .join(format!("{PROBE}.yaml"))
            .exists()
    );
    let detail = fixture
        .send(Method::GET, DETAIL, &Value::Null, None)
        .await?;
    status(&detail, 200, "read ordered warnings");
    assert_eq!(detail.body["rule"]["warnings"], warnings);
    assert_eq!(stored(&fixture).await?, after);
    assert_eq!(fixture.frames(), frames);
    assert!(revisions.through_fence().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn rule_detail_reads_seeded_warnings_without_publication() -> Result<()> {
    let fixture = Fixture::open().await?;
    let (body, warnings) = definition_with_unresolved_variables();
    seed(&fixture, PROBE, None, true, "synthetic-group", &body).await?;
    let before = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    let frames = fixture.frames();
    let detail = fixture
        .send(Method::GET, DETAIL, &Value::Null, None)
        .await?;
    status(&detail, 200, "read seeded ordered warnings");
    assert_eq!(detail.body["rule"]["name"], PROBE);
    assert_eq!(detail.body["rule"]["warnings"], warnings);
    assert_eq!(stored(&fixture).await?, before);
    assert_eq!(fixture.frames(), frames);
    assert!(revisions.through_fence().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn rule_authored_pattern_accepts_the_configured_cap() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let mut body = definition("synthetic-group");
    let pattern = "a".repeat(2048);
    body["effects"][0]["reason"] =
        json!(format!("{{{{ '{pattern}' | regex_search('{pattern}') }}}}"));
    let before = stored(&fixture).await?;
    let created = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&created, 201, "pattern exactly at configured cap");
    assert_eq!(created.body["rule"]["warnings"], json!([]));
    let after = stored(&fixture).await?;
    assert_eq!(
        after["rules"][0]["definition_json"]["effects"],
        body["effects"]
    );
    let revision = before["revision"].as_i64().context("rules revision")? + 1;
    assert_eq!(after["revision"], revision);
    assert_eq!(
        revisions.through_fence().await?,
        [format!("rules:{revision}")]
    );
    Ok(())
}

fn rule_with_invalid_regex_and_over_cap_template() -> Value {
    let mut malformed = definition("synthetic-group");
    malformed["event"] = json!("before_tool");
    malformed["when"] = json!("assistant_response_matches_any(['('], regex=True)");
    malformed["effects"][0]["reason"] = json!(format!(
        "{{{{ 'a' | regex_search('{}') }}}}",
        "a".repeat(2049)
    ));
    malformed
}

#[tokio::test]
async fn authored_admission_reports_diagnostics_without_publishing() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let malformed = rule_with_invalid_regex_and_over_cap_template();
    let before = stored(&fixture).await?;
    let create = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": malformed}),
            None,
        )
        .await?;
    status(
        &create,
        400,
        "create validates the syntax before the configured cap",
    );
    let detail = create.body["detail"]
        .as_str()
        .context("create diagnostic")?;
    assert!(detail.contains("when"), "{detail}");
    assert!(detail.contains("both regex engines"), "{detail}");
    assert!(!detail.contains("2048"), "{detail}");
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(fixture.frames().is_empty());

    Ok(())
}

#[tokio::test]
async fn authored_update_checks_incoming_body_cap_before_dry_run() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let malformed = rule_with_invalid_regex_and_over_cap_template();
    seed(
        &fixture,
        PROBE,
        None,
        false,
        "synthetic-group",
        &definition("synthetic-group"),
    )
    .await?;
    let before = stored(&fixture).await?;
    let update = fixture
        .send(Method::PUT, DETAIL, &json!({"definition": malformed}), None)
        .await?;
    status(
        &update,
        400,
        "update checks the incoming-body cap before dry run",
    );
    let detail = update.body["detail"]
        .as_str()
        .context("update diagnostic")?;
    assert_eq!(
        detail,
        format!(
            "Definition '{PROBE}' field 'effects[0].reason': regex length 2049 exceeds configured cap 2048"
        )
    );
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(fixture.frames().is_empty());
    Ok(())
}

#[tokio::test]
async fn authored_direct_pattern_over_cap_refuses_without_publication() -> Result<()> {
    let mut body = definition("synthetic-group");
    body["event"] = json!("before_tool");
    body["effects"][0]["command_pattern"] = json!("a".repeat(2049));
    expect_over_cap_without_publication(body, "effects[0].command_pattern").await?;
    Ok(())
}

#[tokio::test]
async fn authored_regex_list_over_cap_refuses_without_publication() -> Result<()> {
    let mut body = definition("synthetic-group");
    body["event"] = json!("before_tool");
    body["effects"] = json!([{
        "type": "set_variable",
        "variable": "synthetic_pattern",
        "value": {"regex": ["ok", "a".repeat(2049)]}
    }]);
    expect_over_cap_without_publication(body, "effects[0].value.regex[1]").await?;
    Ok(())
}

#[tokio::test]
async fn authored_condition_pattern_over_cap_refuses_without_publication() -> Result<()> {
    let body = hook_condition_definition(&"a".repeat(2049));
    expect_over_cap_without_publication(body, "when").await?;
    Ok(())
}

fn hook_condition_definition(pattern: &str) -> Value {
    let mut body = definition("synthetic-group");
    body["event"] = json!("before_tool");
    body["when"] = json!(format!(
        "assistant_response_matches_any(['ok', '{pattern}'], regex=True)"
    ));
    body
}

#[tokio::test]
async fn authored_hook_condition_accepts_a_short_pattern() -> Result<()> {
    let fixture = Fixture::open().await?;
    let body = hook_condition_definition("aaa");
    let before = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    let reply = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&reply, 201, "valid hook condition publishes");
    let after = stored(&fixture).await?;
    assert_eq!(after["rules"][0]["definition_json"]["when"], body["when"]);
    let revision = before["revision"].as_i64().context("rules revision")? + 1;
    assert_eq!(after["revision"], revision);
    assert_eq!(
        revisions.through_fence().await?,
        [format!("rules:{revision}")]
    );
    Ok(())
}

#[tokio::test]
async fn authored_jinja_pattern_over_cap_refuses_without_publication() -> Result<()> {
    let mut body = definition("synthetic-group");
    body["effects"][0]["reason"] = json!(format!(
        "{{{{ 'a' | regex_search('{}') }}}}",
        "a".repeat(2049)
    ));
    expect_over_cap_without_publication(body, "effects[0].reason").await?;
    Ok(())
}

async fn expect_over_cap_without_publication(body: Value, field: &str) -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let export = fixture
        .home()
        .join("workflows/rules")
        .join(format!("{PROBE}.yaml"));
    let diagnostic = format!(
        "Definition '{PROBE}' field '{field}': regex length 2049 exceeds configured cap 2048"
    );
    let before = stored(&fixture).await?;
    let create = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&create, 400, field);
    assert_eq!(create.body["detail"], diagnostic);
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(fixture.frames().is_empty());
    assert!(!export.exists());

    seed(
        &fixture,
        PROBE,
        None,
        false,
        "synthetic-group",
        &definition("synthetic-group"),
    )
    .await?;
    let before = stored(&fixture).await?;
    let update = fixture
        .send(Method::PUT, DETAIL, &json!({"definition": body}), None)
        .await?;
    status(&update, 400, field);
    assert_eq!(update.body["detail"], diagnostic);
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(fixture.frames().is_empty());
    assert!(!export.exists());
    Ok(())
}

#[tokio::test]
async fn regex_extraction_parser_failures_follow_field_use() -> Result<()> {
    let waivers: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/rule2/waivers_fixture.json"
    ))?;
    let waiver = &waivers["waivers"][0];
    assert_eq!(waiver["id"], "rules.create.expression-parser-diagnostic");
    assert_eq!(waiver["surface"], "HTTP POST /api/rules");
    assert_eq!(
        waiver["cases"],
        json!(["expression syntax", "expression tokenization"])
    );
    let syntax = waiver["native_diagnostic"]
        .as_str()
        .context("native syntax diagnostic")?;
    assert_eq!(syntax, "syntax");
    expect_authored_refusal_without_publication(
        "expression syntax",
        "/when",
        "when",
        "assistant_response_matches_any(, regex=True)",
        syntax,
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn regex_extraction_reports_tokenization_as_syntax() -> Result<()> {
    expect_authored_refusal_without_publication(
        "expression tokenization",
        "/when",
        "when",
        "assistant_response_matches_any(",
        "syntax",
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn regex_extraction_reports_template_syntax() -> Result<()> {
    expect_authored_refusal_without_publication(
        "template syntax",
        "/effects/0/reason",
        "effects.0.reason",
        "{{ 'x' | regex_search( }}",
        "template",
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn regex_extraction_refuses_verbose_patterns() -> Result<()> {
    expect_authored_refusal_without_publication(
        "verbose regex",
        "/effects/0/reason",
        "effects.0.reason",
        "{{ 'x' | regex_search('(?x) x') }}",
        "verbose",
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn regex_extraction_refuses_unproved_executable_source() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let before = stored(&fixture).await?;
    let mut opaque = definition("synthetic-group");
    opaque["event"] = json!("before_tool");
    opaque["match"] = json!({"synthetic_extension": "assistant_response_matches_any("});
    let reply = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": opaque}),
            None,
        )
        .await?;
    status(&reply, 400, "unproved executable source refuses");
    let diagnostic = reply.body["detail"]
        .as_str()
        .context("unproved field diagnostic")?;
    assert!(
        diagnostic.contains("match.synthetic_extension"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.to_ascii_lowercase().contains("inert"),
        "{diagnostic}"
    );
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(fixture.frames().is_empty());

    Ok(())
}

#[tokio::test]
async fn authored_admission_refuses_invalid_closure_applicability() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let before = stored(&fixture).await?;
    let mut closure = definition("synthetic-group");
    closure["attestation_shape"] = json!({
        "kinds": ["synthetic-evidence"],
        "result": "approved",
        "applies_when": "synthetic_unknown_helper(task)",
    });
    let reply = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": closure}),
            None,
        )
        .await?;
    status(
        &reply,
        400,
        "invalid closure applicability expression refuses",
    );
    let diagnostic = reply.body["detail"]
        .as_str()
        .context("applicability diagnostic")?;
    assert!(diagnostic.contains("applies_when"), "{diagnostic}");
    assert!(
        diagnostic.contains("synthetic_unknown_helper"),
        "{diagnostic}"
    );
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(fixture.frames().is_empty());

    Ok(())
}

#[tokio::test]
async fn authored_admission_refuses_nested_description() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let before = stored(&fixture).await?;
    // Python HTTP witness: test_python_rule_inert_metadata_shape in
    // tests/servers/routes/test_rules_routes.py.
    let description = "{{ 'x' | regex_search( }}";
    let body = definition("synthetic-group");
    let mut nested = body.clone();
    nested["description"] = json!(description);
    let reply = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": nested}),
            None,
        )
        .await?;
    status(&reply, 400, "nested description is not rule body");
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(fixture.frames().is_empty());

    Ok(())
}

#[tokio::test]
async fn authored_update_preserves_inert_metadata() -> Result<()> {
    let fixture = Fixture::open().await?;
    let description = "{{ 'x' | regex_search( }}";
    let body = definition("synthetic-group");
    let reply = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&reply, 201, "valid create");
    let created = stored(&fixture).await?;
    let reply = fixture
        .send(
            Method::PUT,
            DETAIL,
            &json!({"description": description}),
            None,
        )
        .await?;
    status(&reply, 200, "inert update metadata");
    assert_eq!(reply.body["rule"]["description"], description);
    assert_eq!(reply.body["rule"]["warnings"], json!([]));
    let updated = stored(&fixture).await?;
    assert_eq!(updated["rules"][0]["description"], description);
    assert_eq!(
        updated["rules"][0]["definition_json"],
        created["rules"][0]["definition_json"]
    );
    Ok(())
}

#[tokio::test]
async fn rule_authored_extraction_depth_accepts_6000_and_refuses_6001() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let before = stored(&fixture).await?;
    let mut body = definition("synthetic-group");
    body["event"] = json!("before_tool");
    // The comment sends the candidate through source extraction without adding AST depth.
    body["match"] = json!({
        "synthetic_extension": format!("{}1 # assistant_response_matches_any", "-".repeat(6001))
    });
    let reply = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&reply, 400, "first depth refused");
    let diagnostic = reply.body["detail"].as_str().context("depth diagnostic")?;
    assert!(
        diagnostic.contains("match.synthetic_extension"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.to_ascii_lowercase().contains("depth"),
        "{diagnostic}"
    );
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(fixture.frames().is_empty());

    body["match"]["synthetic_extension"] = json!(format!(
        "{}1 # assistant_response_matches_any",
        "-".repeat(6000)
    ));
    let reply = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&reply, 201, "last depth reaches analysis");
    assert_eq!(reply.body["rule"]["warnings"], json!([]));
    let after = stored(&fixture).await?;
    assert_eq!(after["rules"][0]["definition_json"]["match"], body["match"]);
    let revision = before["revision"].as_i64().context("initial revision")? + 1;
    assert_eq!(after["revision"], revision);
    assert_eq!(
        revisions.through_fence().await?,
        [format!("rules:{revision}")]
    );
    Ok(())
}

async fn expect_authored_refusal_without_publication(
    label: &str,
    field: &str,
    path: &str,
    source: &str,
    reason: &str,
) -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let before = stored(&fixture).await?;
    let yaml = fixture
        .home()
        .join("workflows/rules")
        .join(format!("{PROBE}.yaml"));
    let mut body = definition("synthetic-group");
    *body.pointer_mut(field).context("case field")? = json!(source);
    let reply = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&reply, 400, label);
    let diagnostic = reply.body["detail"]
        .as_str()
        .context("refusal diagnostic")?;
    assert!(diagnostic.contains(path), "{diagnostic}");
    assert!(
        diagnostic.to_ascii_lowercase().contains(reason),
        "{diagnostic}"
    );
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(fixture.frames().is_empty());
    assert!(!yaml.exists());
    Ok(())
}

#[tokio::test]
async fn authored_refusal_witness_parser_depth() -> Result<()> {
    let source = format!("{}1 # assistant_response_matches_any", "-".repeat(6001));
    expect_authored_refusal_without_publication("parser depth", "/when", "when", &source, "depth")
        .await?;
    Ok(())
}

#[tokio::test]
async fn authored_refusal_witness_parser_syntax() -> Result<()> {
    expect_authored_refusal_without_publication(
        "parser syntax",
        "/when",
        "when",
        "assistant_response_matches_any(, regex=True)",
        "syntax",
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn authored_refusal_witness_parser_unsupported_syntax() -> Result<()> {
    expect_authored_refusal_without_publication(
        "unsupported syntax",
        "/when",
        "when",
        "assistant_response_matches_any([*part for part in parts], regex=True)",
        "unsupported",
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn authored_refusal_witness_matcher_backtrack_limit() -> Result<()> {
    use gobby_workflows::matching::patterns::{PatternRuntimeError, compile};

    let subject = format!("{}z", "a".repeat(47));
    let pattern = "^(?:(?P<unit>a+)(?P=unit))+z$";
    assert_eq!(
        compile(pattern)?.search(&subject),
        Err(PatternRuntimeError::BacktrackLimitExceeded),
        "fixture must reach the existing fallback matcher's bounded refusal"
    );
    let source = format!("{{{{ '{subject}' | regex_search('{pattern}') }}}}");
    expect_authored_refusal_without_publication(
        "matcher backtrack limit",
        "/effects/0/reason",
        "effects.0.reason",
        &source,
        "pattern search exceeded the backtracking limit",
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn rule_authored_regex_accepts_a_compatible_fallback() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut body = definition("synthetic-group");
    body["effects"][0]["reason"] = json!("{{ 'aa' | regex_search('(?=aa)aa') }}");
    let mut revisions = fixture.watch_revisions().await?;
    let before = stored(&fixture).await?;
    let reply = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&reply, 201, "compatible fallback publishes");
    assert_eq!(reply.body["rule"]["warnings"], json!([]));
    let after = stored(&fixture).await?;
    assert_eq!(
        after["rules"][0]["definition_json"]["effects"],
        body["effects"]
    );
    let revision = before["revision"].as_i64().context("initial revision")? + 1;
    assert_eq!(after["revision"], revision);
    assert_eq!(
        revisions.through_fence().await?,
        [format!("rules:{revision}")]
    );
    Ok(())
}

/// Python's rule write runs `validate_rule(...).raise_for_errors()`, which refuses an effect
/// template that calls a function outside the template vocabulary.
#[tokio::test]
async fn authored_template_with_an_unknown_function_refuses_without_publication() -> Result<()> {
    expect_authored_refusal_without_publication(
        "template function",
        "/effects/0/reason",
        "effects.0.reason",
        "{{ synthetic_missing() }}",
        "function not allowed",
    )
    .await?;
    Ok(())
}

/// An undefined template value is only a warning in Python: the rule publishes and the create
/// reply lists the warning at the effect field.
#[tokio::test]
async fn authored_undefined_template_value_publishes_with_a_warning() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut body = definition("synthetic-group");
    body["effects"][0]["reason"] = json!("{{ synthetic_value }}");
    let created = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&created, 201, "warning-only template publishes");
    let warnings = created.body["rule"]["warnings"]
        .as_array()
        .context("warnings list")?;
    let located: Vec<_> = warnings
        .iter()
        .map(|warning| (&warning["field"], &warning["code"]))
        .collect();
    assert_eq!(
        located,
        [(&json!("effects.0.reason"), &json!("unresolved"))]
    );
    let detail = fixture
        .send(Method::GET, DETAIL, &Value::Null, None)
        .await?;
    status(&detail, 200, "read stored rule");
    assert_eq!(detail.body["rule"]["warnings"], json!([]));
    let disabled = fixture
        .send(Method::PUT, TOGGLE, &json!({"enabled": false}), None)
        .await?;
    status(&disabled, 200, "disable stored rule");
    assert_eq!(disabled.body["rule"]["warnings"], json!([]));
    Ok(())
}

use std::future::Future;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_templates::{
    AgentDefinitionIdentity, EffectiveAgentDefinition, read_effective_agent_definition,
};
use gobby_workflows::condition::rule_queries::RuleSelection;
#[cfg(test)]
use gobby_workflows::definitions::{
    DefinitionsUnavailable, RuleTriggerEvent, StoredRule, ToolScope,
};
use gobby_workflows::engine::compiled::{CompiledRuleSource, HubRuleSource, RevisionVector};
#[cfg(test)]
use gobby_workflows::engine::compiled::{CompiledRules, rule_functions};
use gobby_workflows::engine::pass::{
    PassDriver,
    tool_scope::{ScopeAudience, ScopeDecision, ScopeInput},
};
use gobby_workflows::matching::selectors::Selection;
#[cfg(test)]
use gobby_workflows::templates::Templates;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use uuid::Uuid;

use super::{CanonicalCall, PolicyError};
use crate::hook_definition_reads::{NameSource, installed_rule_selection, validate_installed_body};

/// Session and project facts supplied by admission, with its verified spawned relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AdmittedScopeSession {
    pub(super) session_id: Uuid,
    pub(super) project_id: Uuid,
    pub(super) is_spawned_agent: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct InstalledScopeSnapshot {
    session: AdmittedScopeSession,
    definition: AgentDefinitionIdentity,
    binding_version: Option<String>,
    revision: RevisionVector,
    selection: RuleSelection,
    audience: Option<String>,
}

#[derive(Debug, PartialEq)]
pub(super) struct AdmittedScopeDecision {
    session: AdmittedScopeSession,
    call: CanonicalCall,
    pub(super) decision: ScopeDecision,
}

async fn evaluate_installed_scope(
    driver: &PassDriver,
    source: &impl CompiledRuleSource,
    snapshot: &InstalledScopeSnapshot,
    session: AdmittedScopeSession,
    call: CanonicalCall,
) -> Result<Option<AdmittedScopeDecision>, PolicyError> {
    if snapshot.session != session {
        return Err(PolicyError::Refused);
    }
    let selection = &snapshot.selection;
    let selection = Selection {
        name: &selection.name,
        explicit: selection.rules.iter().map(String::as_str).collect(),
        include: selection.include.iter().map(String::as_str).collect(),
        exclude: selection.exclude.iter().map(String::as_str).collect(),
    };
    let decision = driver
        .evaluate_tool_scope(
            source,
            ScopeInput {
                project_id: snapshot.session.project_id,
                selection: &selection,
                audience: ScopeAudience::Verified(snapshot.audience.as_deref()),
                is_spawned_agent: snapshot.session.is_spawned_agent,
                revision: snapshot.revision,
                server: &call.server,
                tool: &call.tool,
                arguments: &call.arguments,
            },
        )
        .await
        .map_err(|_| PolicyError::Unavailable)?;
    Ok(decision.map(|decision| AdmittedScopeDecision {
        session,
        call,
        decision,
    }))
}

async fn evaluate_with_current_binding<F>(
    driver: &PassDriver,
    source: &impl CompiledRuleSource,
    snapshot: InstalledScopeSnapshot,
    session: AdmittedScopeSession,
    call: CanonicalCall,
    read_current: impl FnOnce(AdmittedScopeSession) -> F,
) -> Result<Option<AdmittedScopeDecision>, PolicyError>
where
    F: Future<Output = Result<InstalledScopeSnapshot, PolicyError>>,
{
    let decision = evaluate_installed_scope(driver, source, &snapshot, session, call).await?;
    if read_current(session).await? != snapshot {
        return Err(PolicyError::Unavailable);
    }
    Ok(decision)
}

/// Projects the effective installed row already resolved for the admitted session.
fn project_installed_scope(
    session: AdmittedScopeSession,
    definition: EffectiveAgentDefinition,
    before: RevisionVector,
    after: RevisionVector,
) -> Result<InstalledScopeSnapshot, PolicyError> {
    if before != after {
        return Err(PolicyError::Unavailable);
    }

    let EffectiveAgentDefinition {
        identity,
        enabled,
        body,
    } = definition;
    if !enabled
        || identity
            .project_id
            .as_deref()
            .is_some_and(|project| project.parse::<Uuid>().ok() != Some(session.project_id))
    {
        return Err(PolicyError::Refused);
    }

    let definition = validate_installed_body(body, &identity.name, NameSource::Row)
        .map_err(|_| PolicyError::Refused)?;
    let workflows = &definition.normalized()["workflows"];
    let audience = match workflows.pointer("/variables/_audience") {
        Some(Value::String(audience)) => Some(audience.clone()),
        Some(_) => return Err(PolicyError::Refused),
        None => None,
    };
    Ok(InstalledScopeSnapshot {
        session,
        definition: identity,
        binding_version: None,
        revision: before,
        selection: installed_rule_selection(&definition),
        audience,
    })
}

/// Brackets the session-bound installed row read with authoritative revisions.
async fn resolve_installed_scope<R, D>(
    session: AdmittedScopeSession,
    mut read_revision: impl FnMut() -> R,
    read_effective_definition: impl FnOnce(AdmittedScopeSession) -> D,
) -> Result<InstalledScopeSnapshot, PolicyError>
where
    R: Future<Output = Result<RevisionVector, PolicyError>>,
    D: Future<Output = Result<(EffectiveAgentDefinition, String), PolicyError>>,
{
    let before = read_revision().await?;
    let (definition, binding_version) = read_effective_definition(session).await?;
    let after = read_revision().await?;
    let mut snapshot = project_installed_scope(session, definition, before, after)?;
    snapshot.binding_version = Some(binding_version);
    Ok(snapshot)
}

async fn resolve_installed_scope_from_hub(
    pool: Arc<Pool>,
    session: AdmittedScopeSession,
) -> Result<InstalledScopeSnapshot, PolicyError> {
    let revisions = HubRuleSource::new(Arc::clone(&pool));
    resolve_installed_scope(
        session,
        || async {
            revisions
                .revisions()
                .await
                .map_err(|_| PolicyError::Unavailable)
        },
        |admitted| async move {
            let binding = current_definition_binding(&pool, admitted).await?;
            let definition = read_effective_agent_definition(
                &pool,
                &binding.name,
                &admitted.project_id.to_string(),
            )
            .await
            .map_err(|_| PolicyError::Unavailable)?
            .ok_or(PolicyError::Unavailable)?;
            if definition.identity.id != binding.id {
                return Err(PolicyError::Refused);
            }
            // Session activation does not advance the installed registry revisions.
            if current_definition_binding(&pool, admitted).await? != binding {
                return Err(PolicyError::Unavailable);
            }
            Ok((definition, binding.version))
        },
    )
    .await
}

pub(super) async fn evaluate_installed_scope_from_hub(
    driver: &PassDriver,
    pool: Arc<Pool>,
    session: AdmittedScopeSession,
    call: CanonicalCall,
    run_definition: Option<&str>,
) -> Result<Option<AdmittedScopeDecision>, PolicyError> {
    let snapshot = resolve_installed_scope_from_hub(Arc::clone(&pool), session).await?;
    if run_definition.is_some_and(|name| name != snapshot.definition.name) {
        return Err(PolicyError::Refused);
    }
    let source = HubRuleSource::new(Arc::clone(&pool));
    evaluate_with_current_binding(driver, &source, snapshot, session, call, |admitted| {
        resolve_installed_scope_from_hub(pool, admitted)
    })
    .await
}

#[derive(PartialEq, Eq)]
struct DefinitionBinding {
    id: String,
    name: String,
    // PostgreSQL's tuple version is compared only across this evaluation's reads.
    version: String,
}

/// Reads activation provenance and the current session project together.
async fn current_definition_binding(
    pool: &Pool,
    admitted: AdmittedScopeSession,
) -> Result<DefinitionBinding, PolicyError> {
    pool.read_snapshot(async |tx| {
        let row = tx
            .query_opt(
                "SELECT b.definition_id::text, d.name, b.xmin::text
                 FROM session_agent_definition_bindings AS b
                 JOIN sessions AS s ON s.id = b.session_id
                 JOIN agent_definitions AS d ON d.id = b.definition_id
                 WHERE b.session_id = $1 AND s.project_id = $2
                   AND b.session_project_id = $2 AND d.deleted_at IS NULL",
                &[&admitted.session_id, &admitted.project_id],
            )
            .await?;
        let Some(row) = row else {
            return Ok::<_, TransactionError>(None);
        };
        Ok(Some(DefinitionBinding {
            id: row.try_get(0)?,
            name: row.try_get(1)?,
            version: row.try_get(2)?,
        }))
    })
    .await
    .map_err(|_| PolicyError::Unavailable)?
    .ok_or(PolicyError::Unavailable)
}

#[cfg(test)]
fn fixture(
    variables: Value,
) -> (
    AdmittedScopeSession,
    EffectiveAgentDefinition,
    RevisionVector,
) {
    let session = AdmittedScopeSession {
        session_id: Uuid::from_u128(1),
        project_id: Uuid::from_u128(2),
        is_spawned_agent: true,
    };
    let identity = AgentDefinitionIdentity {
        id: Uuid::from_u128(3).to_string(),
        name: "fixture-definition".into(),
        project_id: Some(session.project_id.to_string()),
        step_workflow_id: Some(Uuid::from_u128(4).to_string()),
    };
    let revision = RevisionVector {
        rules: 11,
        agents: 22,
        step_workflows: 33,
    };
    let definition = EffectiveAgentDefinition {
        identity,
        enabled: true,
        body: json!({
            "prompts": {"agent": "Fixture prompt"},
            "workflows": {
                "rules": ["fixture-rule"],
                "rule_selectors": {
                    "include": ["tag:fixture-include"],
                    "exclude": ["tag:fixture-exclude"]
                },
                "variables": variables
            }
        })
        .as_object()
        .expect("the fixture definition body is an object")
        .clone(),
    };
    (session, definition, revision)
}

#[cfg(test)]
struct FixtureRuleSource {
    project_id: Uuid,
    revision: RevisionVector,
    rule_id: Uuid,
    revision_reads: AtomicUsize,
}

#[cfg(test)]
impl CompiledRuleSource for FixtureRuleSource {
    async fn revisions(&self) -> Result<RevisionVector, DefinitionsUnavailable> {
        self.revision_reads.fetch_add(1, Ordering::Relaxed);
        Ok(self.revision)
    }

    async fn load(
        &self,
        triggers: &[RuleTriggerEvent],
        project_id: Option<Uuid>,
    ) -> Result<Vec<StoredRule>, DefinitionsUnavailable> {
        assert_eq!(triggers, [RuleTriggerEvent::BeforeTool]);
        assert_eq!(project_id, Some(self.project_id));
        Ok(vec![StoredRule {
            id: self.rule_id,
            project_id,
            name: "fixture-rule".into(),
            priority: 10,
            definition: Some(json!({
                "event": "before_tool",
                "audience": "fixture-audience",
                "effects": [{
                    "type": "set_tool_scope",
                    "scope": "restrict",
                    "mcp_tools": ["fixture-server:fixture-echo"],
                    "when": "tool_input.get('intent') == 'fixture'"
                }]
            })),
            tags: Vec::new(),
            source: "project".into(),
        }])
    }
}

#[tokio::test]
async fn installed_scope_decision_tracks_the_admitted_session_and_canonical_call() {
    let (session, definition, revision) = fixture(json!({"_audience": "fixture-audience"}));
    let snapshot = project_installed_scope(session, definition, revision, revision)
        .expect("the admitted definition is available");
    let driver = PassDriver::new(CompiledRules::new(
        Arc::new(rule_functions),
        Arc::new(Templates::new()),
    ));
    let source = FixtureRuleSource {
        project_id: session.project_id,
        revision,
        rule_id: Uuid::from_u128(5),
        revision_reads: AtomicUsize::default(),
    };
    let call = CanonicalCall {
        server: "fixture-server".into(),
        tool: "fixture-echo".into(),
        arguments: serde_json::Map::from_iter([("intent".into(), "fixture".into())]),
    };
    assert_eq!(
        evaluate_installed_scope(&driver, &source, &snapshot, session, call.clone()).await,
        Ok(Some(AdmittedScopeDecision {
            session,
            call,
            decision: ScopeDecision {
                scope: ToolScope::Restrict,
                rule_id: source.rule_id,
                revision,
            },
        }))
    );
}

#[tokio::test]
async fn installed_scope_decision_requires_current_admitted_context() {
    let snapshot = || {
        let (session, definition, revision) = fixture(json!({"_audience": "fixture-audience"}));
        project_installed_scope(session, definition, revision, revision)
            .expect("the admitted definition is available")
    };
    let InstalledScopeSnapshot {
        session, revision, ..
    } = snapshot();
    let driver = PassDriver::new(CompiledRules::new(
        Arc::new(rule_functions),
        Arc::new(Templates::new()),
    ));
    let source = FixtureRuleSource {
        project_id: session.project_id,
        revision,
        rule_id: Uuid::from_u128(5),
        revision_reads: AtomicUsize::default(),
    };
    let mut call = CanonicalCall {
        server: "fixture-server".into(),
        tool: "fixture-echo".into(),
        arguments: serde_json::Map::from_iter([("intent".into(), "fixture".into())]),
    };
    for changed_session in [
        AdmittedScopeSession {
            session_id: Uuid::from_u128(6),
            ..session
        },
        AdmittedScopeSession {
            project_id: Uuid::from_u128(7),
            ..session
        },
        AdmittedScopeSession {
            is_spawned_agent: false,
            ..session
        },
    ] {
        assert_eq!(
            evaluate_installed_scope(&driver, &source, &snapshot(), changed_session, call.clone())
                .await,
            Err(PolicyError::Refused),
            "a different admission context must refuse"
        );
    }

    let stale_call = call.clone();
    call.tool = "fixture-other-echo".into();
    assert_eq!(
        evaluate_installed_scope(&driver, &source, &snapshot(), session, call).await,
        Ok(None),
        "the rule for another canonical operation must not produce a decision"
    );

    let current_source = FixtureRuleSource {
        revision: RevisionVector {
            rules: revision.rules + 1,
            ..revision
        },
        ..source
    };
    assert_eq!(
        evaluate_installed_scope(&driver, &current_source, &snapshot(), session, stale_call).await,
        Err(PolicyError::Unavailable),
        "a stale revision must be unavailable"
    );
}

#[tokio::test]
async fn installed_scope_decision_rechecks_the_stable_binding_after_evaluation() {
    let (session, definition, revision) = fixture(json!({"_audience": "fixture-audience"}));
    let snapshot = project_installed_scope(session, definition, revision, revision)
        .expect("the initial admitted definition is available");
    let driver = PassDriver::new(CompiledRules::new(
        Arc::new(rule_functions),
        Arc::new(Templates::new()),
    ));
    let source = FixtureRuleSource {
        project_id: session.project_id,
        revision,
        rule_id: Uuid::from_u128(5),
        revision_reads: AtomicUsize::default(),
    };
    let call = CanonicalCall {
        server: "fixture-server".into(),
        tool: "fixture-echo".into(),
        arguments: serde_json::Map::from_iter([("intent".into(), "fixture".into())]),
    };
    let rechecked = std::cell::Cell::new(None);
    let decision = evaluate_with_current_binding(
        &driver,
        &source,
        snapshot,
        session,
        call.clone(),
        |admitted| {
            let (source, rechecked) = (&source, &rechecked);
            async move {
                // The cold evaluator reads revisions at load and again after rule selection.
                assert_eq!(source.revision_reads.load(Ordering::Relaxed), 2);
                rechecked.set(Some(admitted));
                let (_, definition, _) = fixture(json!({"_audience": "fixture-audience"}));
                project_installed_scope(admitted, definition, revision, revision)
            }
        },
    )
    .await;
    assert_eq!(
        decision,
        Ok(Some(AdmittedScopeDecision {
            session,
            call: call.clone(),
            decision: ScopeDecision {
                scope: ToolScope::Restrict,
                rule_id: source.rule_id,
                revision,
            },
        }))
    );
    assert_eq!(
        rechecked.get(),
        Some(session),
        "read the same admitted binding before returning the decision"
    );

    for (replacement, version) in [(Some(Uuid::from_u128(6)), None), (None, Some("2"))] {
        let (_, definition, _) = fixture(json!({"_audience": "fixture-audience"}));
        let mut snapshot = project_installed_scope(session, definition, revision, revision)
            .expect("the initial admitted definition is available");
        snapshot.binding_version = version.map(|_| "1".to_owned());
        assert_eq!(
            evaluate_with_current_binding(
                &driver,
                &source,
                snapshot,
                session,
                call.clone(),
                |admitted| async move {
                    let (_, mut definition, _) = fixture(json!({"_audience": "fixture-audience"}));
                    if let Some(id) = replacement {
                        definition.identity.id = id.to_string();
                    }
                    let mut current =
                        project_installed_scope(admitted, definition, revision, revision)?;
                    current.binding_version = version.map(str::to_owned);
                    Ok(current)
                }
            )
            .await,
            Err(PolicyError::Unavailable),
            "a different binding must withhold the decision even at the same registry revision"
        );
    }
}

#[test]
fn admitted_installed_scope_snapshot_preserves_verified_audience() {
    let (session, definition, revision) = fixture(json!({"_audience": "fixture-audience"}));
    let identity = definition.identity.clone();
    assert_eq!(
        project_installed_scope(session, definition, revision, revision),
        Ok(InstalledScopeSnapshot {
            binding_version: None,
            session,
            definition: identity,
            revision,
            selection: RuleSelection {
                name: "fixture-definition".into(),
                rules: vec!["fixture-rule".into()],
                include: vec!["tag:fixture-include".into()],
                exclude: vec!["tag:fixture-exclude".into()],
            },
            audience: Some("fixture-audience".into()),
        })
    );
}

#[test]
fn admitted_installed_scope_snapshot_records_verified_absence() {
    let (session, definition, revision) = fixture(json!({}));
    let snapshot = project_installed_scope(session, definition, revision, revision)
        .expect("an installed definition without an audience still yields a verified snapshot");
    assert_eq!(snapshot.audience, None);
}

#[test]
fn admitted_installed_scope_snapshot_rejects_revision_drift() {
    let (session, definition, before) = fixture(json!({"_audience": "fixture-audience"}));
    let after = RevisionVector {
        step_workflows: before.step_workflows + 1,
        ..before
    };
    assert_eq!(
        project_installed_scope(session, definition, before, after),
        Err(PolicyError::Unavailable)
    );
}

#[test]
fn admitted_installed_scope_snapshot_refuses_disabled_winning_row() {
    let (session, mut definition, revision) = fixture(json!({"_audience": "fixture-audience"}));
    definition.enabled = false;
    assert_eq!(
        project_installed_scope(session, definition, revision, revision),
        Err(PolicyError::Refused)
    );
}

#[test]
fn admitted_installed_scope_snapshot_refuses_foreign_definition_project() {
    let (session, mut definition, revision) = fixture(json!({"_audience": "fixture-audience"}));
    definition.identity.project_id = Some(Uuid::from_u128(5).to_string());
    assert_eq!(
        project_installed_scope(session, definition, revision, revision),
        Err(PolicyError::Refused)
    );
}

#[test]
fn admitted_installed_scope_snapshot_refuses_non_string_audience() {
    let (session, definition, revision) = fixture(json!({"_audience": 7}));
    assert_eq!(
        project_installed_scope(session, definition, revision, revision),
        Err(PolicyError::Refused)
    );
}

#[tokio::test]
async fn admitted_installed_scope_resolution_brackets_the_effective_definition_read() {
    let (session, definition, revision) = fixture(json!({"_audience": "fixture-audience"}));
    let identity = definition.identity.clone();
    let reads = std::cell::RefCell::new(Vec::new());
    let definition_reads = &reads;
    let snapshot = resolve_installed_scope(
        session,
        || async {
            reads.borrow_mut().push("revision");
            Ok(revision)
        },
        |admitted_session| async move {
            assert_eq!(admitted_session, session);
            definition_reads.borrow_mut().push("effective definition");
            Ok((definition, "fixture-version".to_owned()))
        },
    )
    .await
    .expect("a stable admitted scope with an effective installed definition resolves");

    assert_eq!(snapshot.session, session);
    assert_eq!(snapshot.definition, identity);
    assert_eq!(snapshot.binding_version.as_deref(), Some("fixture-version"));
    assert_eq!(snapshot.revision, revision);
    assert_eq!(
        reads.into_inner(),
        ["revision", "effective definition", "revision"]
    );
}

#[cfg(test)]
async fn bind_fixture_effect(
    pool: &Pool,
    policy: &dyn super::PreDispatch,
    session: AdmittedScopeSession,
    machine_id: Uuid,
    run_id: Option<Uuid>,
    call: &CanonicalCall,
) -> anyhow::Result<Result<Option<crate::mcp::in_process::BoundDispatch>, PolicyError>> {
    use axum::http::{HeaderMap, HeaderValue, Request};
    use gobby_core::admission::{Admission, AgentClaims, Caller};

    use crate::front_door::internal_call::VerifiedCredential;
    use crate::mcp::authority::{AuthorizedScope, EffectAuthority};
    use crate::mcp::in_process::bind_native_dispatch;

    let session_id = session.session_id.to_string();
    let project_id = session.project_id.to_string();
    let mut parts = Request::new(()).into_parts().0;
    // This fixture supplies the verified extension without using a real credential.
    parts
        .extensions
        .insert(Admission::Admitted(Caller::Agent(AgentClaims {
            kind: if run_id.is_some() { "agent" } else { "session" }.into(),
            session_id: session_id.clone(),
            project_id: project_id.clone(),
            machine_id: machine_id.to_string(),
            agent_run_id: run_id.map(|id| id.to_string()),
            managed_execution_id: None,
            iat: 0,
            exp: 0,
        })));
    parts.extensions.insert(VerifiedCredential::Bearer {
        authorization: HeaderValue::from_static("Bearer fixture"),
        bound: HeaderMap::new(),
    });
    let authority = EffectAuthority::from_verified(&parts, pool)
        .await
        .map_err(|error| anyhow::anyhow!("fixture admission must resolve: {error:?}"))?;
    let context = super::CallContext::new(&session_id, Some(project_id.clone()))
        .with_authority(authority.clone());
    context
        .authorized_scope
        .set(AuthorizedScope::new(
            authority,
            Some(session_id),
            Some(project_id.clone()),
            Some(project_id),
        ))
        .expect("the fixture sets the authorized scope once");
    context
        .policy_not_after
        .set(tokio::time::Instant::now() + policy.deadline())
        .expect("the fixture sets the admission deadline once");
    Ok(bind_native_dispatch(&parts, &context, call, Some(policy), Some(pool)).await)
}

#[cfg(test)]
mod session_start_tests;

#[tokio::test]
async fn admitted_sessions_resolve_the_bound_project_definition() -> anyhow::Result<()> {
    use std::time::Duration;

    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_core::postgres_pool::PoolSettings;
    use gobby_core::schema::{SchemaRunner, schema_identity};
    use gobby_test_support::database::start_migrated_run_database;
    use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

    const USER: Uuid = Uuid::from_u128(801);
    const MACHINE: Uuid = Uuid::from_u128(802);
    const PROJECT: Uuid = Uuid::from_u128(803);
    const PARENT: Uuid = Uuid::from_u128(804);
    const CHILD: Uuid = Uuid::from_u128(805);
    const RUN: Uuid = Uuid::from_u128(806);
    const GLOBAL_DEFINITION: Uuid = Uuid::from_u128(807);
    const PROJECT_DEFINITION: Uuid = Uuid::from_u128(808);
    const OTHER_PROJECT: Uuid = Uuid::from_u128(809);
    const UNBOUND: Uuid = Uuid::from_u128(810);
    const STALE_BINDING: Uuid = Uuid::from_u128(811);
    const SHADOWED_BINDING: Uuid = Uuid::from_u128(812);
    const PROJECT_RULE: Uuid = Uuid::from_u128(813);
    const DEFINITION_NAME: &str = "fixture-run-definition";
    const RULE_NAME: &str = "fixture-hub-scope-rule";
    let source = session_start_tests::SOURCE.as_str();

    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || {
        let identity = schema_identity();
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
    })
    .await??;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-installed-scope-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?);
    pool.transaction(None, async |tx| -> anyhow::Result<()> {
        tx.execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'installed-scope@example.test', 'Fixture', 'fixture')",
            &[&USER],
        )
        .await?;
        tx.execute(
            "INSERT INTO machines (id, hostname, owner_user_id)
             VALUES ($1, 'installed-scope-fixture', $2)",
            &[&MACHINE, &USER],
        )
        .await?;
        tx.execute(
            "INSERT INTO projects (id, name)
             VALUES ($1, 'fixture-project'), ($2, 'other-fixture-project')",
            &[&PROJECT, &OTHER_PROJECT],
        )
        .await?;
        tx.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ($1, 'fixture-parent', $3, $8, $4, 1, 'active'),
                    ($2, 'fixture-child', $3, $8, $4, 2, 'active'),
                    ($5, 'fixture-unbound', $3, $8, $4, 3, 'active'),
                    ($6, 'fixture-stale', $3, $8, $4, 4, 'active'),
                    ($7, 'fixture-shadowed', $3, $8, $4, 5, 'active')",
            &[
                &PARENT, &CHILD, &MACHINE, &PROJECT, &UNBOUND, &STALE_BINDING, &SHADOWED_BINDING,
                &source,
            ],
        )
        .await?;
        tx.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     provider, prompt, status, started_at, agent_name)
             VALUES ($1, $2, $3, $4, $6, 'Fixture prompt', 'running', now(), $5)",
            &[&RUN, &MACHINE, &PARENT, &CHILD, &DEFINITION_NAME, &source],
        )
        .await?;
        tx.execute(
            "UPDATE sessions SET agent_run_id = $1, parent_session_id = $2 WHERE id = $3",
            &[&RUN, &PARENT, &CHILD],
        )
        .await?;
        tx.execute("UPDATE sessions SET agent_run_id = $1 WHERE id = $2", &[&RUN, &PARENT])
            .await?;
        tx.execute("UPDATE sessions SET agent_depth = 1 WHERE id = $1", &[&UNBOUND])
            .await?;

        for (id, project, audience) in [
            (GLOBAL_DEFINITION, None, "fixture-global-audience"),
            (PROJECT_DEFINITION, Some(PROJECT), "fixture-project-audience"),
        ] {
            let body = json!({
                "name": DEFINITION_NAME,
                "prompts": {"agent": "Fixture prompt"},
                "workflows": {
                    "rules": [RULE_NAME],
                    "rule_selectors": {},
                    "variables": {"_audience": audience}
                }
            });
            tx.execute(
                "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled, source)
                 VALUES ($1, $2, $3, $4, true, 'installed')",
                &[&id, &project, &DEFINITION_NAME, &body],
            )
            .await?;
        }
        tx.execute(
            "INSERT INTO session_agent_definition_bindings
                 (session_id, session_project_id, definition_id)
             VALUES ($1, $2, $3), ($4, $5, $6), ($7, $2, $6)",
            &[
                &PARENT, &PROJECT, &PROJECT_DEFINITION, &STALE_BINDING, &OTHER_PROJECT,
                &GLOBAL_DEFINITION, &SHADOWED_BINDING,
            ],
        )
        .await?;
        let rule = json!({
            "event": "before_tool",
            "audience": "fixture-project-audience",
            "effects": [{
                "type": "set_tool_scope",
                "scope": "restrict",
                "mcp_tools": ["fixture-server:fixture-echo"],
                "when": "tool_input.get('intent') == 'fixture'"
            }]
        });
        tx.execute(
            "INSERT INTO rule_definitions
                 (id, project_id, name, priority, definition_json, enabled, source)
             VALUES ($1, $2, $3, 10, $4, true, 'project')",
            &[&PROJECT_RULE, &PROJECT, &RULE_NAME, &rule],
        )
        .await?;
        Ok(())
    })
    .await?;

    session_start_tests::activate_spawned_session(
        &pool,
        CHILD,
        PROJECT,
        MACHINE,
        PROJECT_DEFINITION,
    )
    .await?;

    for (session_id, is_spawned_agent) in [(CHILD, true), (PARENT, false)] {
        let session = AdmittedScopeSession {
            session_id,
            project_id: PROJECT,
            is_spawned_agent,
        };
        let snapshot = resolve_installed_scope_from_hub(Arc::clone(&pool), session)
            .await
            .unwrap_or_else(|error| {
                panic!("binding for session {session_id} must resolve: {error:?}")
            });

        assert_eq!(snapshot.session, session);
        assert_eq!(snapshot.definition.id, PROJECT_DEFINITION.to_string());
        assert_eq!(snapshot.selection.name, DEFINITION_NAME);
        assert_eq!(
            snapshot.audience.as_deref(),
            Some("fixture-project-audience")
        );
    }

    for (session_id, project_id, expected) in [
        (UNBOUND, PROJECT, PolicyError::Unavailable),
        (STALE_BINDING, PROJECT, PolicyError::Unavailable),
        (PARENT, OTHER_PROJECT, PolicyError::Unavailable),
        (SHADOWED_BINDING, PROJECT, PolicyError::Refused),
    ] {
        let session = AdmittedScopeSession {
            session_id,
            project_id,
            is_spawned_agent: false,
        };
        assert_eq!(
            resolve_installed_scope_from_hub(Arc::clone(&pool), session).await,
            Err(expected),
            "binding for session {session_id} in project {project_id} must fail closed"
        );
    }

    let driver = PassDriver::new(CompiledRules::new(
        Arc::new(rule_functions),
        Arc::new(Templates::new()),
    ));
    let revision = HubRuleSource::new(Arc::clone(&pool)).revisions().await?;
    let session = AdmittedScopeSession {
        session_id: CHILD,
        project_id: PROJECT,
        is_spawned_agent: true,
    };
    let call = CanonicalCall {
        server: "fixture-server".into(),
        tool: "fixture-echo".into(),
        arguments: serde_json::Map::from_iter([("intent".into(), "fixture".into())]),
    };
    assert_eq!(
        evaluate_installed_scope_from_hub(&driver, Arc::clone(&pool), session, call.clone(), None)
            .await,
        Ok(Some(AdmittedScopeDecision {
            session,
            call: call.clone(),
            decision: ScopeDecision {
                scope: ToolScope::Restrict,
                rule_id: PROJECT_RULE,
                revision,
            },
        })),
        "the admitted project's installed rule must produce the composed decision"
    );

    use crate::mcp::in_process::dispatch_tool_scope;

    let policy = super::FixtureEffectPolicy {
        driver: &driver,
        pool: &pool,
    };
    for run_id in [None, Some(RUN)] {
        let bound = bind_fixture_effect(&pool, &policy, session, MACHINE, run_id, &call)
            .await?
            .unwrap_or_else(|error| panic!("the verified fixture must bind: {error:?}"))
            .expect("the gateway issues a lease for the admitted fixture");
        assert_eq!(
            dispatch_tool_scope(
                bound.authority(),
                &CHILD.to_string(),
                &PROJECT.to_string(),
                &call
            ),
            Some(ToolScope::Restrict),
            "the planted installed rule must restrict the verified canonical effect"
        );
    }
    assert!(matches!(
        bind_fixture_effect(&pool, &policy, session, MACHINE, Some(PARENT), &call).await?,
        Err(PolicyError::Refused)
    ));

    let no_match = CanonicalCall {
        tool: "fixture-no-match".into(),
        ..call.clone()
    };
    let unrestricted = bind_fixture_effect(&pool, &policy, session, MACHINE, None, &no_match)
        .await?
        .unwrap_or_else(|error| panic!("a valid no-match must bind: {error:?}"))
        .expect("a no-match may carry normal invocation identity");
    assert_eq!(
        dispatch_tool_scope(
            unrestricted.authority(),
            &CHILD.to_string(),
            &PROJECT.to_string(),
            &no_match
        ),
        None
    );
    assert!(matches!(
        bind_fixture_effect(&pool, &policy, session, OTHER_PROJECT, None, &call).await?,
        Err(PolicyError::Refused | PolicyError::Unavailable)
    ));
    for session_id in [PARENT, UNBOUND] {
        let inconsistent = AdmittedScopeSession {
            session_id,
            ..session
        };
        assert!(matches!(
            bind_fixture_effect(&pool, &policy, inconsistent, MACHINE, None, &call).await?,
            Err(PolicyError::Refused)
        ));
    }
    Ok(())
}

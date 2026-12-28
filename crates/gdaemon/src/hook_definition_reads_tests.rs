use std::sync::Arc;
use std::time::Duration;

use super::hook_definition_reads;
use anyhow::Result;
use axum::http::StatusCode;
use gobby_core::admission::AgentClaims;
use gobby_core::capabilities::ACTIVATE_DAEMON;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use gobby_workflows::condition::rule_queries::{
    DefinitionRecord, InvalidDefinition, RuleSelection,
};
use serde_json::json;
use uuid::Uuid;

use crate::admin_lifecycle::bodies::MANAGED_ACTIVATION_REFUSED;
use crate::admin_lifecycle::native_activation::DefinitionActivationCapability;
use crate::admin_lifecycle::ports::{
    ActivationCapabilityPort, CapabilityDecision, VerifiedActivation,
};

const PROJECT: Uuid = Uuid::from_u128(111);
const OTHER_PROJECT: Uuid = Uuid::from_u128(112);
const MACHINE: Uuid = Uuid::from_u128(211);

fn pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-hook-definition-reads-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?))
}

/// One session per `(id, project, _agent_type)`; `None` stores no variables.
const SESSIONS: [(u128, Uuid, Option<&str>); 7] = [
    (311, PROJECT, Some("fixture-lead")),
    (312, OTHER_PROJECT, Some("fixture-lead")),
    (313, PROJECT, Some("fixture-off")),
    (314, PROJECT, Some("fixture-bad")),
    (315, PROJECT, None),
    (316, PROJECT, Some("fixture-absent")),
    (317, PROJECT, Some("fixture-legacy")),
];

async fn definitions_database() -> Result<(RunDatabase, Arc<Pool>)> {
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
    let pool = pool(database.url())?;
    let client = pool.get().await?;
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
                 ('00000000-0000-0000-0000-000000000001', 'definition-reads@example.test',
                  'Fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                 ('{MACHINE}', 'definition-local', '00000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES
                 ('{PROJECT}', 'definition-home'), ('{OTHER_PROJECT}', 'definition-away');"
        ))
        .await?;
    for (seq, (id, project, agent_type)) in (1_i32..).zip(SESSIONS) {
        let id = Uuid::from_u128(id);
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                 VALUES ($1::uuid, $1::uuid::text, $2, 'codex', $3, $4, 'active')",
                &[&id, &MACHINE, &project, &seq],
            )
            .await?;
        if let Some(agent_type) = agent_type {
            client
                .execute(
                    "INSERT INTO session_variables (session_id, variables)
                     VALUES ($1, jsonb_build_object('_agent_type', $2::text))",
                    &[&id, &agent_type],
                )
                .await?;
        }
    }
    let rows: [(Option<Uuid>, &str, bool, &str); 6] = [
        (
            None,
            "fixture-lead",
            true,
            r#"{"name": "fixture-lead", "prompts": {"agent": "fixture prompt"},
                "workflows": {"rule_selectors": {}}}"#,
        ),
        (
            Some(PROJECT),
            "fixture-lead",
            true,
            r#"{"name": "fixture-lead", "prompts": {"agent": "fixture prompt"},
                "workflows": {"rules": ["fixture-rule"],
                              "rule_selectors": {"include": ["tag:fixture"],
                                                 "exclude": ["fixture-off"]}},
                "capabilities": ["fixture:write"],
                "direct_integration_commit_paths": ["docs/fixture.md"],
                "spawnable_agents": ["fixture-helper"],
                "spawner_capabilities": ["fixture:spawn"],
                "fallback_agent": "fixture-helper",
                "send_message_targets": ["parent", "session"]}"#,
        ),
        (
            Some(PROJECT),
            "fixture-off",
            false,
            r#"{"name": "fixture-off", "prompts": {"agent": "fixture prompt"},
                "workflows": {"rule_selectors": {}}}"#,
        ),
        (
            Some(PROJECT),
            "fixture-bad",
            true,
            r#"{"name": "fixture-bad", "terminal_backend": "fixture"}"#,
        ),
        (
            Some(PROJECT),
            "fixture-legacy",
            true,
            r#"{"name": "fixture-legacy", "terminal_backend": "fixture",
                "prompts": {"agent": "fixture prompt"},
                "workflows": {"rule_selectors": {}}}"#,
        ),
        (
            Some(OTHER_PROJECT),
            "fixture-elsewhere",
            true,
            r#"{"name": "fixture-elsewhere", "prompts": {"agent": "fixture prompt"},
                "workflows": {"rule_selectors": {}}}"#,
        ),
    ];
    for (project, name, enabled, body) in rows {
        client
            .execute(
                "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
                 VALUES (gen_random_uuid(), $1, $2, $3::text::jsonb, $4)",
                &[&project, &name, &body, &enabled],
            )
            .await?;
    }
    drop(client);
    Ok((database, pool))
}

/// A record with the body defaults and no other field set.
fn plain(name: &str, enabled: bool, terminal_backend: bool) -> DefinitionRecord {
    DefinitionRecord {
        name: name.to_owned(),
        enabled,
        terminal_backend,
        send_message_targets: vec!["parent".to_owned()],
        rule_selection: RuleSelection {
            name: name.to_owned(),
            include: vec!["*".to_owned()],
            ..RuleSelection::default()
        },
        ..DefinitionRecord::default()
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(ToString::to_string).collect()
}

fn project_lead() -> DefinitionRecord {
    DefinitionRecord {
        name: "fixture-lead".to_owned(),
        enabled: true,
        terminal_backend: false,
        capabilities: strings(&["fixture:write"]),
        direct_integration_commit_paths: strings(&["docs/fixture.md"]),
        spawnable_agents: strings(&["fixture-helper"]),
        spawner_capabilities: strings(&["fixture:spawn"]),
        fallback_agent: Some("fixture-helper".to_owned()),
        send_message_targets: strings(&["parent", "session"]),
        rule_selection: RuleSelection {
            name: "fixture-lead".to_owned(),
            rules: strings(&["fixture-rule"]),
            include: strings(&["tag:fixture"]),
            exclude: strings(&["fixture-off"]),
        },
    }
}

#[tokio::test]
async fn session_definition_reads_the_enabled_row_of_the_sessions_project() -> Result<()> {
    let (_database, pool) = definitions_database().await?;
    let mut reads = (hook_definition_reads(pool))();
    let cases = [
        (311, Some(project_lead())),
        (312, Some(plain("fixture-lead", true, false))),
        (313, None),
        (314, None),
        (315, None),
        (316, None),
        (317, Some(plain("fixture-legacy", true, true))),
        (399, None),
    ];
    let mut answers = Vec::new();
    for (session, _) in &cases {
        let session = Uuid::from_u128(*session).to_string();
        answers.push(reads.session_definition(&session).await);
    }
    for ((session, expected), answer) in cases.into_iter().zip(answers) {
        assert_eq!(answer, Ok(expected), "session {session}");
    }
    Ok(())
}

#[tokio::test]
async fn session_definition_resolves_activation_permission() -> Result<()> {
    let (_database, pool) = definitions_database().await?;
    pool.get()
        .await?
        .batch_execute(
            r#"UPDATE agent_definitions
               SET definition_json = jsonb_set(definition_json, '{capabilities}',
                   CASE WHEN project_id IS NULL THEN '["*"]'::jsonb
                        ELSE '["activate_daemon"]'::jsonb END)
               WHERE name = 'fixture-lead';
               INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
               SELECT gen_random_uuid(), NULL, name,
                      jsonb_set(definition_json, '{capabilities}', '["activate_daemon"]'), true
               FROM agent_definitions WHERE name = 'fixture-off' AND project_id IS NOT NULL;"#,
        )
        .await?;
    let reader = hook_definition_reads(pool);
    let mut reads = reader();
    let port = DefinitionActivationCapability(reader);
    for (session, project, expected) in [
        (311, PROJECT, Some(ACTIVATE_DAEMON)),
        (312, OTHER_PROJECT, Some("*")),
        (313, PROJECT, None), // The disabled project definition shadows the enabled global one.
        (314, PROJECT, None), // The selected definition body is invalid.
    ] {
        let session = Uuid::from_u128(session).to_string();
        let definition = reads.session_definition(&session).await.unwrap();
        assert_eq!(
            definition.as_ref().map(|row| row.capabilities.as_slice()),
            expected
                .map(|capability| vec![capability.to_owned()])
                .as_deref(),
            "session {session}"
        );
        let activation = VerifiedActivation {
            claims: AgentClaims {
                kind: "agent_run".into(),
                session_id: session.clone(),
                project_id: project.to_string(),
                machine_id: MACHINE.to_string(),
                agent_run_id: Some(Uuid::from_u128(411).to_string()),
                managed_execution_id: None,
                iat: 0,
                exp: i64::MAX,
            },
            operation: "restart",
        };
        let decision = if expected.is_some() {
            CapabilityDecision::Allowed
        } else {
            CapabilityDecision::Refused {
                status: StatusCode::FORBIDDEN,
                body: json!({"detail": MANAGED_ACTIVATION_REFUSED}),
            }
        };
        assert_eq!(
            port.decide(&activation).await,
            Ok(decision),
            "session {session}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn named_definition_reads_the_row_the_project_shadows() -> Result<()> {
    let (_database, pool) = definitions_database().await?;
    let mut reads = (hook_definition_reads(pool))();
    let home = PROJECT.to_string();
    let away = OTHER_PROJECT.to_string();
    let cases = [
        (
            "fixture-lead",
            Some(home.as_str()),
            Some(Ok(project_lead())),
        ),
        (
            "fixture-lead",
            None,
            Some(Ok(plain("fixture-lead", true, false))),
        ),
        (
            "fixture-lead",
            Some(away.as_str()),
            Some(Ok(plain("fixture-lead", true, false))),
        ),
        (
            "fixture-off",
            Some(home.as_str()),
            Some(Ok(plain("fixture-off", false, false))),
        ),
        (
            "fixture-bad",
            Some(home.as_str()),
            Some(Err(InvalidDefinition {
                terminal_backend: true,
            })),
        ),
        (
            "fixture-legacy",
            Some(home.as_str()),
            Some(Ok(plain("fixture-legacy", true, true))),
        ),
        ("fixture-off", None, None),
        ("fixture-elsewhere", Some(home.as_str()), None),
        ("fixture-absent", Some(home.as_str()), None),
    ];
    let mut answers = Vec::new();
    for (name, project, _) in &cases {
        answers.push(reads.named_definition(name, *project).await);
    }
    for ((name, project, expected), answer) in cases.into_iter().zip(answers) {
        assert_eq!(answer, Ok(expected), "{name} in {project:?}");
    }
    Ok(())
}

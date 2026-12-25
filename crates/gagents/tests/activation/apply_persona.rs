use anyhow::Result;
use gobby_agents::apply_definition::ActivationTask;
use gobby_agents::apply_persona::{ApplyPersonaInput, apply_persona};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

use super::db::{
    SESSION, batch, put_variables, rows_snapshot, seed_steps, stored_variables, with_db,
};
use super::object;

const PERSONA: &str = "fixture-persona-overlay";
const SEAT: &str = "fixture-persona-seat";
const SKILL: &str = "fixture-persona-skill";
const SEAT_SKILL: &str = "fixture-persona-seat-skill";

fn input(agent: &str) -> ApplyPersonaInput<'_> {
    ApplyPersonaInput {
        session_id: SESSION,
        agent,
        variables: None,
        task: ActivationTask::None,
    }
}

fn persona_body() -> Value {
    json!({
        "surfaces": ["persona"],
        "prompts": {"persona": "Fixture persona."},
        "workflows": {"rule_selectors": {}},
    })
}

fn seat_body() -> Value {
    json!({
        "surfaces": ["spawn"],
        "prompts": {"agent": "Fixture seat."},
        "workflows": {"rule_selectors": {}},
    })
}

fn select_skill(body: &mut Value, skill: &str) {
    body["workflows"]["skill_selectors"] = json!({"include": [format!("name:{skill}")]});
}

async fn seed_definition(pool: &Pool, name: &str, enabled: bool, body: &Value) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
             VALUES (gen_random_uuid(), $1, $2, $3, 'custom')",
            &[&name, &enabled, body],
        )
        .await?;
    Ok(())
}

async fn seed_skill(pool: &Pool, name: &str, metadata: Value) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO skills (id, name, description, content, metadata)
             VALUES (gen_random_uuid(), $1, 'Fixture description', 'Fixture content', $2)",
            &[&name, &metadata],
        )
        .await?;
    Ok(())
}

fn refusal(error: &str) -> Value {
    json!({"success": false, "error": error})
}

fn success(name: &str, active_skills: Value) -> Value {
    json!({
        "success": true,
        "mode": "persona",
        "persona_applied": name,
        "active_skills": active_skills,
        "message": format!("Persona '{name}' will be injected on the next user turn."),
    })
}

#[test]
fn persona_definition_refusals_have_no_code_or_choices() -> Result<()> {
    with_db(async |pool| {
        let mut invalid = persona_body();
        invalid["workflows"] = json!(5);
        seed_definition(&pool, "fixture-persona-invalid", true, &invalid).await?;
        let mut spawn_only = seat_body();
        spawn_only["name"] = json!("fixture-persona-seat-body");
        seed_definition(&pool, SEAT, true, &spawn_only).await?;
        put_variables(
            &pool,
            &json!({"_agent_type": SEAT, "_persona_name": "fixture-kept"}),
        )
        .await?;
        let before = rows_snapshot(&pool).await?;
        for (agent, error, invalid_name) in [
            (
                "fixture-persona-missing",
                "Agent definition 'fixture-persona-missing' not found",
                None,
            ),
            (
                "fixture-persona-invalid",
                "Agent definition 'fixture-persona-invalid' not found",
                Some("fixture-persona-invalid"),
            ),
            (
                SEAT,
                "Agent definition 'fixture-persona-seat-body' does not support the 'persona' surface",
                None,
            ),
        ] {
            let result = apply_persona(&pool, input(agent)).await?;
            assert_eq!(
                result.answer,
                refusal(error),
                "persona definition refusal for {agent}"
            );
            assert_eq!(result.invalid_definition.as_deref(), invalid_name);
            assert_eq!(rows_snapshot(&pool).await?, before);
        }
        Ok(())
    })
}

#[test]
fn persona_task_refusal_follows_definition_and_precedes_collision() -> Result<()> {
    with_db(async |pool| {
        seed_definition(&pool, PERSONA, true, &persona_body()).await?;
        let variables = object(json!({"operator_claim_hold": true}));
        let request = |agent| ApplyPersonaInput {
            variables: Some(&variables),
            task: ActivationTask::Refused,
            ..input(agent)
        };
        let before = rows_snapshot(&pool).await?;
        let missing = apply_persona(&pool, request("fixture-persona-missing")).await?;
        assert_eq!(
            missing.answer,
            refusal("Agent definition 'fixture-persona-missing' not found"),
            "definition refusal wins over a refused persona task"
        );
        let refused = apply_persona(&pool, request(PERSONA)).await?;
        assert_eq!(
            refused.answer,
            refusal("The persona task could not be resolved"),
            "task refusal wins over a caller variable collision"
        );
        assert_eq!(rows_snapshot(&pool).await?, before);
        Ok(())
    })
}

#[test]
fn persona_collision_checks_reserved_change_and_task_keys_without_writing() -> Result<()> {
    with_db(async |pool| {
        seed_definition(&pool, PERSONA, true, &persona_body()).await?;
        put_variables(&pool, &json!({"_persona_name": "fixture-kept"})).await?;
        let before = rows_snapshot(&pool).await?;
        let variables = object(json!({
            "_persona_name": "fixture-spoof",
            "assigned_task_id": "#2",
            "enforce_fixture": true,
            "operator_claim_hold": true,
        }));
        let result = apply_persona(
            &pool,
            ApplyPersonaInput {
                variables: Some(&variables),
                task: ActivationTask::Resolved { reference: "#1" },
                ..input(PERSONA)
            },
        )
        .await?;
        assert_eq!(
            result.answer,
            refusal(
                "Caller variables collide with reserved or definition-owned keys: _persona_name, assigned_task_id, enforce_fixture, operator_claim_hold"
            ),
            "report exact reserved, prefix reserved, persona and task keys"
        );
        assert_eq!(rows_snapshot(&pool).await?, before);
        Ok(())
    })
}

#[test]
fn applied_persona_preserves_seat_variables_and_step_instance() -> Result<()> {
    with_db(async |pool| {
        let mut persona = persona_body();
        select_skill(&mut persona, SKILL);
        persona["workflows"]["skill_format"] = json!("full");
        persona["workflows"]["variables"] = json!({"fixture_caller": "definition"});
        persona["blocked_tools"] = json!(["fixture-persona-blocked"]);
        seed_definition(&pool, PERSONA, true, &persona).await?;
        seed_skill(&pool, SKILL, Value::Null).await?;
        seed_steps(&pool).await?;
        batch(
            &pool,
            &format!(
                r#"UPDATE agent_step_instances
                   SET agent_name = '{SEAT}', current_step = 'fixture-continue',
                       variables = '{{"fixture_counter":3}}',
                       snapshot_json = '{{"steps":[{{"name":"fixture-continue"}}]}}'
                   WHERE session_id = '{SESSION}'"#
            ),
        )
        .await?;
        put_variables(
            &pool,
            &json!({
                "_agent_type": SEAT,
                "_agent_definition_hash": "fixture-seat-pin",
                "_agent_definition_keys": ["fixture_state"],
                "_agent_blocked_tools": ["fixture-seat-blocked"],
                "_agent_blocked_mcp_tools": ["fixture-mcp:seat-blocked"],
                "_active_rule_names": ["fixture-seat-rule"],
                "_agent_workspace_dir": "/fixture/persona-seat",
                "fixture_state": {"count": 3},
                "step_workflow_complete": false,
                "_persona_name": "fixture-previous-persona",
                "_active_skill_names": [SEAT_SKILL],
                "_skill_format": "summary",
                "_agent_context_injected": true,
                "_agent_identity_reinject": false,
                "assigned_task_id": "#1",
            }),
        )
        .await?;
        let mut expected_variables = object(stored_variables(&pool).await?);
        let before = rows_snapshot(&pool).await?;
        let variables = object(json!({"fixture_caller": ["caller", 7]}));
        let result = apply_persona(
            &pool,
            ApplyPersonaInput {
                variables: Some(&variables),
                task: ActivationTask::Resolved { reference: "#2" },
                ..input(PERSONA)
            },
        )
        .await?;
        assert_eq!(
            result.answer,
            success(PERSONA, json!(1)),
            "persona success answer"
        );
        assert!(result.invalid_definition.is_none());
        expected_variables.extend(object(json!({
            "_persona_name": PERSONA,
            "_active_skill_names": [SKILL],
            "_skill_format": "full",
            "_agent_context_injected": false,
            "_agent_identity_reinject": true,
            "assigned_task_id": "#2",
            "fixture_caller": ["caller", 7],
        })));
        assert_eq!(
            stored_variables(&pool).await?,
            Value::Object(expected_variables)
        );
        assert_eq!(
            rows_snapshot(&pool).await?[1],
            before[1],
            "step instance rows are preserved"
        );
        Ok(())
    })
}

#[test]
fn persona_active_skills_is_a_selected_count_or_all() -> Result<()> {
    with_db(async |pool| {
        let mut selected = persona_body();
        select_skill(&mut selected, SKILL);
        seed_definition(&pool, PERSONA, true, &selected).await?;
        let unrestricted = "fixture-persona-unrestricted";
        seed_definition(&pool, unrestricted, true, &persona_body()).await?;
        seed_skill(&pool, SKILL, Value::Null).await?;
        seed_skill(&pool, SEAT_SKILL, Value::Null).await?;

        let selected = apply_persona(&pool, input(PERSONA)).await?;
        assert_eq!(
            selected.answer["active_skills"], 1,
            "count only the selected skill"
        );
        assert_eq!(
            stored_variables(&pool).await?["_active_skill_names"],
            json!([SKILL])
        );

        let all = apply_persona(&pool, input(unrestricted)).await?;
        assert_eq!(
            all.answer["active_skills"], "all",
            "use all when there is no skill selector"
        );
        assert_eq!(
            stored_variables(&pool).await?.get("_active_skill_names"),
            Some(&Value::Null)
        );
        Ok(())
    })
}

#[test]
fn clear_persona_restores_seat_skills_and_falls_back_to_default() -> Result<()> {
    with_db(async |pool| {
        let mut seat = seat_body();
        select_skill(&mut seat, SEAT_SKILL);
        seed_definition(&pool, SEAT, true, &seat).await?;
        seed_definition(&pool, "default", true, &persona_body()).await?;
        seed_skill(&pool, SEAT_SKILL, Value::Null).await?;
        put_variables(
            &pool,
            &json!({
                "_agent_type": SEAT,
                "_persona_name": PERSONA,
                "_active_skill_names": [SKILL],
            }),
        )
        .await?;

        let result = apply_persona(&pool, input("default")).await?;
        assert_eq!(
            result.answer,
            success(SEAT, json!(1)),
            "clear uses the seat without a persona surface"
        );
        let stored = stored_variables(&pool).await?;
        assert_eq!(stored["_agent_type"], SEAT);
        assert_eq!(stored.get("_persona_name"), Some(&Value::Null));
        assert_eq!(stored["_active_skill_names"], json!([SEAT_SKILL]));

        put_variables(&pool, &json!({"_persona_name": PERSONA})).await?;
        let result = apply_persona(&pool, input("default")).await?;
        assert_eq!(
            result.answer,
            success("default", json!("all")),
            "clear without an agent uses default"
        );
        let stored = stored_variables(&pool).await?;
        assert!(stored.get("_agent_type").is_none());
        assert_eq!(stored.get("_persona_name"), Some(&Value::Null));
        assert_eq!(stored.get("_active_skill_names"), Some(&Value::Null));
        Ok(())
    })
}

#[test]
fn persona_accepts_disabled_definitions_pipelines_and_spawned_sessions() -> Result<()> {
    with_db(async |pool| {
        let mut disabled = persona_body();
        disabled["enabled"] = json!(false);
        seed_definition(&pool, "fixture-persona-disabled", false, &disabled).await?;
        let mut pipeline = persona_body();
        pipeline["workflows"]["pipeline"] = json!("fixture-persona-pipeline");
        seed_definition(&pool, "fixture-persona-with-pipeline", true, &pipeline).await?;
        seed_definition(&pool, PERSONA, true, &persona_body()).await?;
        for (agent, spawned) in [
            ("fixture-persona-disabled", false),
            ("fixture-persona-with-pipeline", false),
            (PERSONA, true),
        ] {
            put_variables(
                &pool,
                &json!({"_agent_type": SEAT, "is_spawned_agent": spawned}),
            )
            .await?;
            let result = apply_persona(&pool, input(agent)).await?;
            assert_eq!(
                result.answer,
                success(agent, json!("all")),
                "persona accepted for {agent} with spawned={spawned}"
            );
            let stored = stored_variables(&pool).await?;
            assert_eq!(stored["_agent_type"], SEAT);
            assert_eq!(stored["is_spawned_agent"], spawned);
            assert_eq!(stored["_persona_name"], agent);
        }
        Ok(())
    })
}

#[test]
fn persona_terminal_backend_and_malformed_skill_have_fixed_refusals() -> Result<()> {
    with_db(async |pool| {
        let retired_name = "fixture-persona-retired";
        let mut retired = persona_body();
        retired["terminal_backend"] = json!("fixture-retired");
        seed_definition(&pool, retired_name, true, &retired).await?;
        seed_definition(&pool, PERSONA, true, &persona_body()).await?;
        seed_skill(
            &pool,
            "fixture-persona-private-malformed-skill",
            json!(true),
        )
        .await?;
        let before = rows_snapshot(&pool).await?;
        let retired = apply_persona(&pool, input(retired_name)).await?;
        assert_eq!(
            retired.answer,
            refusal("Agent definition 'fixture-persona-retired' is not valid"),
            "terminal backend gets the fixed persona refusal"
        );
        assert!(retired.invalid_definition.is_none());
        let malformed = apply_persona(&pool, input(PERSONA)).await?;
        assert_eq!(
            malformed.answer,
            refusal("A skill has malformed metadata"),
            "malformed skill refusal excludes the skill name"
        );
        assert!(malformed.invalid_definition.is_none());
        assert_eq!(rows_snapshot(&pool).await?, before);
        Ok(())
    })
}

#[test]
fn persona_refuses_the_pending_step_transition_notice_as_a_caller_variable() -> Result<()> {
    with_db(async |pool| {
        seed_definition(&pool, PERSONA, true, &persona_body()).await?;
        let before = rows_snapshot(&pool).await?;
        let variables = object(json!({"_pending_step_transition_notice": "fixture-notice"}));
        let result = apply_persona(
            &pool,
            ApplyPersonaInput {
                variables: Some(&variables),
                task: ActivationTask::Resolved { reference: "#1" },
                ..input(PERSONA)
            },
        )
        .await?;
        assert_eq!(
            result.answer,
            refusal(
                "Caller variables collide with reserved or definition-owned keys: _pending_step_transition_notice"
            )
        );
        assert_eq!(rows_snapshot(&pool).await?, before);
        Ok(())
    })
}

#[test]
fn persona_refuses_the_edit_ledgers_as_caller_variables() -> Result<()> {
    with_db(async |pool| {
        seed_definition(&pool, PERSONA, true, &persona_body()).await?;
        let before = rows_snapshot(&pool).await?;
        let caller = object(json!({
            "task_edited_checkout_hashes": {},
            "task_edited_checkout_times": {},
            "task_live_edit_starts": {},
            "task_edited_file_times": {},
            "task_edited_file_checkouts_history": {},
            "task_edited_file_checkouts_history_started_at": {},
            "session_edited_files": {},
            "task_edited_files": {},
        }));
        let result = apply_persona(
            &pool,
            ApplyPersonaInput {
                variables: Some(&caller),
                task: ActivationTask::Resolved { reference: "#1" },
                ..input(PERSONA)
            },
        )
        .await?;
        assert_eq!(
            result.answer,
            refusal(
                "Caller variables collide with reserved or definition-owned keys: session_edited_files, task_edited_checkout_hashes, task_edited_checkout_times, task_edited_file_checkouts_history, task_edited_file_checkouts_history_started_at, task_edited_file_times, task_edited_files, task_live_edit_starts"
            )
        );
        assert_eq!(rows_snapshot(&pool).await?, before);
        Ok(())
    })
}

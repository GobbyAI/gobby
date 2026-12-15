use std::fs;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::front_door::hook_runtime::observer_host::{
    ObserverTranscripts, checkout_root, context_config, terminal_live,
};
use gobby_daemon::front_door::hook_runtime::policy::{adapter_execution, rule_pass};
use gobby_sessions::model::SessionRow;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_sessions::transcripts::raw_read::TranscriptRoots;
use gobby_workflows::engine::observers::{ContextConfig, ObserverRead};
use serde_json::{Map, json};
use uuid::Uuid;

use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

use super::{
    Frames, context, context_with_config, run, seams, seams_with_config, seed_rule,
    session_variables, unconfigured,
};

async fn session(hub: &Hub) -> Result<SessionRow> {
    let session_id = uuid(SESSION)?;
    let rows = hub
        .pool
        .transaction(None, async |tx| {
            session_rows(
                tx,
                SessionSelector::SessionIds(&[session_id]),
                RowLock::None,
            )
            .await
        })
        .await?;
    rows.into_iter().next().context("fixture session row")
}

#[test]
fn host_observer_transcript_reads_the_verified_local_session() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    let root = hub.home.join("fixture-transcripts");
    fs::create_dir(&root)?;
    let roots = [root.clone()];
    let archive = hub.home.join("fixture-archive");
    let path = root.join("current.jsonl");
    fs::write(&path, b"alpha\nbad\xff\nomega\n")?;
    let path = path.to_str().context("fixture path is UTF-8")?;
    let alternate = root.join("alternate.jsonl");
    fs::write(&alternate, b"alternate record\n")?;
    let alternate = alternate.to_str().context("fixture path is UTF-8")?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "UPDATE sessions SET transcript_path = $1 WHERE id = $2::text::uuid",
        &[&path, &SESSION],
    )?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let row = session(&hub).await?;
        let transcripts = ObserverTranscripts {
            local_machine: uuid(HUB)?,
            roots: TranscriptRoots {
                transcript_roots: &roots,
                archive_dir: &archive,
            },
            user_home: &hub.home,
            permits: hub.transcripts.permits(),
        };
        let full = ObserverRead::Available("alpha\nomega\n".to_owned());
        assert_eq!(transcripts.read(&row, row.id, path, None).await, full);
        assert_eq!(transcripts.read(&row, row.id, path, Some(100)).await, full);
        assert_eq!(
            transcripts.read(&row, row.id, path, Some(10)).await,
            ObserverRead::Available("omega\n".to_owned())
        );
        assert_eq!(
            transcripts.read(&row, row.id, path, Some(6)).await,
            ObserverRead::Available(String::new())
        );
        assert_eq!(
            transcripts.read(&row, Uuid::new_v4(), path, None).await,
            ObserverRead::Unavailable
        );
        assert_eq!(
            transcripts.read(&row, row.id, alternate, None).await,
            ObserverRead::Unavailable
        );
        let mut foreign = row.clone();
        foreign.machine_id = Uuid::new_v4();
        assert_eq!(
            transcripts.read(&foreign, row.id, path, None).await,
            ObserverRead::Unavailable
        );

        let mut home_relative = row.clone();
        let relative = "~/fixture-transcripts/current.jsonl";
        home_relative.transcript_path = Some(relative.to_owned());
        assert_eq!(
            transcripts
                .read(&home_relative, row.id, relative, Some(100))
                .await,
            full
        );
        assert!(matches!(
            transcripts
                .read(&home_relative, row.id, relative, None)
                .await,
            ObserverRead::Missing | ObserverRead::Unavailable
        ));

        #[cfg(unix)]
        {
            let symlink = root.join("linked.jsonl");
            std::os::unix::fs::symlink(path, &symlink)?;
            let linked_path = symlink.to_str().context("fixture path is UTF-8")?;
            let mut linked = row.clone();
            linked.transcript_path = Some(linked_path.to_owned());
            assert_eq!(
                transcripts.read(&linked, row.id, linked_path, None).await,
                ObserverRead::Unavailable
            );
        }
        Ok(())
    })
}

#[test]
fn host_observer_terminal_reads_bound_and_eligible_context_targets() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    let fallback = Uuid::new_v4();
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "UPDATE sessions SET session_type = 'terminal', terminal_context = $1::text::jsonb
         WHERE id = $2::text::uuid",
        &[
            &json!({"gobby_terminal_id": fallback}).to_string(),
            &SESSION,
        ],
    )?;
    admin.execute(
        "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id)
         VALUES ($1, 'native', 'gobby', 'pending', 'fixture-terminal', $2::text::uuid, $3::text::uuid)",
        &[&fallback, &HUB, &PROJECT],
    )?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut row = runtime.block_on(session(&hub))?;
    assert_eq!(
        runtime.block_on(terminal_live(&hub.pool, &row)),
        ObserverRead::Available(true),
        "a same-project pending context target is eligible"
    );
    row.project_id = Uuid::new_v4();
    assert_eq!(
        runtime.block_on(terminal_live(&hub.pool, &row)),
        ObserverRead::Available(false),
        "context cannot select a terminal across projects"
    );

    admin.execute(
        "UPDATE terminals SET session_id = $1::text::uuid WHERE id = $2",
        &[&SESSION, &fallback],
    )?;
    let mut row = runtime.block_on(session(&hub))?;
    row.terminal_context = None;
    assert_eq!(
        runtime.block_on(terminal_live(&hub.pool, &row)),
        ObserverRead::Available(true),
        "the bound row is found without context"
    );
    Ok(())
}

#[tokio::test]
async fn host_observer_checkout_resolves_an_absolute_missing_suffix() -> Result<()> {
    let root = tempfile::tempdir()?;
    let root_path = root.path().canonicalize()?;
    let input = root_path.join("missing/../checkout");
    let expected = root_path.join("checkout");
    assert_eq!(
        checkout_root(input.to_str().context("fixture path is UTF-8")?).await,
        ObserverRead::Available(expected.to_string_lossy().into_owned())
    );
    assert_eq!(
        checkout_root("relative/checkout").await,
        ObserverRead::Missing
    );
    Ok(())
}

#[test]
fn host_observer_context_projects_active_thresholds() {
    let values = json!({
        "context_handoff.warn_tokens": 120000,
        "context_handoff.block_tokens": 140000,
        "context_handoff.small_window_tokens": 160000,
        "context_handoff.small_window_warn_ratio": 0.6,
        "context_handoff.small_window_block_ratio": 0.8,
        "context_handoff.extended_window_tokens": 300000,
        "context_handoff.extended_warn_tokens": 250000,
        "context_handoff.extended_block_tokens": 280000,
        "context_handoff.warn_every_tool_calls": 7,
        "warn_tokens": 1,
    });
    assert_eq!(
        context_config(values.as_object().unwrap()),
        Some(ContextConfig {
            warn_tokens: Some(120000),
            block_tokens: Some(140000),
            small_window_tokens: Some(160000),
            small_window_warn_ratio: Some(0.6),
            small_window_block_ratio: Some(0.8),
            extended_window_tokens: Some(300000),
            extended_warn_tokens: Some(250000),
            extended_block_tokens: Some(280000),
            warn_every_tool_calls: Some(7),
        })
    );
}

#[test]
fn composed_observers_feed_terminal_and_context_facts_into_the_rule_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "UPDATE sessions SET session_type = 'terminal', context_used_tokens = 120000
         WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    admin.execute(
        "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                project_id, session_id)
         VALUES (gen_random_uuid(), 'native', 'gobby', 'pending', 'fixture-observer-target',
                 $1::text::uuid, $2::text::uuid, $3::text::uuid)",
        &[&HUB, &PROJECT, &SESSION],
    )?;
    drop(admin);
    seed_rule(
        &hub,
        "fixture-observer-turn",
        10,
        json!({"event": "before_agent", "effects": [{
            "type": "set_variable", "variable": "fixture_observer_turn_ran", "value": true,
        }]}),
    )?;
    seed_rule(
        &hub,
        "fixture-observer-active-threshold",
        20,
        json!({"event": "before_agent",
            "when": "variables.get('native_terminal_hosted') == True and \
                     variables.get('context_compact_mid_turn_pressure_band') == 'warn'",
            "effects": [{"type": "set_variable", "variable": "fixture_observer_warn_seen", "value": true}],
        }),
    )?;
    let config = config_channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::new(Map::from_iter([
            ("context_handoff.warn_tokens".to_owned(), json!(100000)),
            ("context_handoff.block_tokens".to_owned(), json!(150000)),
        ])),
    });
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        config.1.clone(),
        seams_with_config(&hub, config.1.clone()),
    );
    let port = adapter_execution(context_with_config(
        &hub,
        &Arc::new(Frames::default()),
        &Arc::new(Mutex::new(Vec::new())),
        passes.hook,
        config,
    )?);
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "continue",
    });
    run(
        &port,
        &Delivery::claude("user-prompt-submit", EpochScope::Local, input).header(SESSION),
    )?
    .map_err(|error| anyhow::anyhow!("observer prompt delivery: {error:?}"))?;

    let variables = session_variables(&hub)?;
    assert_eq!(
        variables.get("fixture_observer_turn_ran"),
        Some(&json!(true))
    );
    assert_eq!(
        variables.get("fixture_observer_warn_seen"),
        Some(&json!(true))
    );
    assert_eq!(variables.get("native_terminal_hosted"), Some(&json!(true)));
    assert_eq!(
        variables.get("context_compact_mid_turn_pressure_band"),
        Some(&json!("warn"))
    );
    Ok(())
}

#[test]
fn composed_observers_feed_the_admitted_transcript_into_the_rule_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let root = hub.home.join(".claude/projects/fixture");
    fs::create_dir_all(&root)?;
    let filename = root.join("transcript.jsonl");
    fs::write(
        &filename,
        concat!(
            r#"{"type":"user","message":{"role":"user","content":"[Request interrupted by user]"}}"#,
            "\n"
        ),
    )?;
    let path = filename.to_str().context("fixture path is UTF-8")?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE sessions SET transcript_path = $1 WHERE id = $2::text::uuid",
        &[&path, &SESSION],
    )?;
    seed_rule(
        &hub,
        "fixture-observer-stop",
        10,
        json!({"event": "stop", "effects": [{
            "type": "set_variable", "variable": "fixture_observer_stop_ran", "value": true,
        }]}),
    )?;
    seed_rule(
        &hub,
        "fixture-observer-interrupt",
        20,
        json!({"event": "stop", "when": "variables.get('turn_interrupt_initiated') == True",
            "effects": [{"type": "set_variable", "variable": "fixture_observer_interrupt_seen", "value": true}],
        }),
    )?;
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        unconfigured(),
        seams(&hub),
    );
    let port = adapter_execution(context(
        &hub,
        &Arc::new(Frames::default()),
        &Arc::new(Mutex::new(Vec::new())),
        passes.hook,
    )?);
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "Stop",
        "stop_hook_active": false,
        "transcript_path": path,
    });
    run(
        &port,
        &Delivery::claude("stop", EpochScope::Local, input).header(SESSION),
    )?
    .map_err(|error| anyhow::anyhow!("observer stop delivery: {error:?}"))?;

    let variables = session_variables(&hub)?;
    assert_eq!(
        variables.get("fixture_observer_stop_ran"),
        Some(&json!(true))
    );
    assert_eq!(
        variables.get("fixture_observer_interrupt_seen"),
        Some(&json!(true))
    );
    assert_eq!(
        variables.get("turn_interrupt_initiated"),
        Some(&json!(true))
    );
    Ok(())
}

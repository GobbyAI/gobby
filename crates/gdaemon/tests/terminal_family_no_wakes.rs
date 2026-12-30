use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use gobby_agents::host::{
    AttentionHost, ComposerActivity, ComposerState, ForegroundProcess, GuardedWake, NodeComposer,
    WakeEffect, WakeState, WakeTerminal,
};
use gobby_agents::messaging::wake::{
    LiveWake, LiveWakeDispatcher, WAKE_PROMPT, WakeMethod, WakeRequest,
};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::admission::agent::AgentAuthority;
use gobby_daemon::wake_host::{NativeAttentionHost, NativeWebChatWake};
use gobby_terminals::WorkspaceReadStore;
use gobby_terminals::repository;
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

use super::*;
use crate::fixture_database::migrated_database;

struct LiveFixtureAgent;

impl AgentAuthority for LiveFixtureAgent {
    fn is_live<'a>(&'a self, _: &'a AgentClaims) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }

    fn resolve_session<'a>(
        &'a self,
        reference: &'a str,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move { Ok(Some(reference.to_owned())) })
    }
}

#[tokio::test]
async fn live_agent_credential_cannot_change_or_reset_pane_wakes() -> Result<()> {
    let home = tempfile::tempdir()?;
    let key = [91_u8; 32];
    write_capability_signing_key(home.path(), &key)?;
    let session = Uuid::from_u128(26).to_string();
    let run = Uuid::from_u128(28).to_string();
    let machine = MACHINE.to_string();
    let now = Utc::now().timestamp();
    let token = mint_agent_token(
        &key,
        &AgentTokenClaims {
            session_id: &session,
            project_id: PROJECT,
            machine_id: &machine,
            iat: now - 60,
            exp: now + 600,
            agent_run_id: Some(&run),
            managed_execution_id: None,
            kind: Some("agent_run"),
        },
    );
    let state = front_door_state()
        .await
        .with_credential_home(home.path().to_path_buf())
        .with_agent_authority(Arc::new(LiveFixtureAgent));
    let door = FrontDoor::new(state.clone(), terminal_routes(&state, RouteBackend::Native));
    let terminal = Uuid::from_u128(12);
    let bearer = format!("Bearer {token}");
    for request in [
        Request::patch(format!("/api/terminals/{terminal}"))
            .header("authorization", &bearer)
            .header("content-type", "application/json")
            .body(Body::from(r#"{"no_wakes":true}"#))?,
        Request::post("/api/terminals/reset-wakes")
            .header("authorization", &bearer)
            .body(Body::empty())?,
    ] {
        let path = request.uri().path().to_owned();
        let response = door
            .handle(request, ([127, 0, 0, 1], 4000).into(), false)
            .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        let body = response.into_body().collect().await?.to_bytes();
        let value: Value = serde_json::from_slice(&body)?;
        assert_eq!(value["code"], "route_not_permitted", "{path}");
    }
    Ok(())
}

async fn set_no_wakes(door: &FrontDoor, terminal: Uuid, bearer: &str, enabled: bool) -> Result<()> {
    let request = Request::patch(format!("/api/terminals/{terminal}"))
        .header("authorization", bearer)
        .header("content-type", "application/json")
        .body(Body::from(json!({"no_wakes": enabled}).to_string()))?;
    let response = door
        .handle(request, ([127, 0, 0, 1], 4000).into(), false)
        .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "set the pane wake policy"
    );
    let body = response.into_body().collect().await?.to_bytes();
    let value: Value = serde_json::from_slice(&body)?;
    assert_eq!(value["no_wakes"], enabled);
    Ok(())
}

async fn read_no_wakes(door: &FrontDoor, terminal: Uuid, bearer: &str) -> bool {
    let (status, body) = get(door, &format!("/api/terminals/{terminal}"), bearer).await;
    assert_eq!(status, StatusCode::OK, "read the current pane wake policy");
    body["no_wakes"].as_bool().expect("authoritative pane bit")
}

async fn reset_wakes(door: &FrontDoor, bearer: &str, expected: u64) -> Result<()> {
    let request = Request::post("/api/terminals/reset-wakes")
        .header("authorization", bearer)
        .body(Body::empty())?;
    let response = door
        .handle(request, ([127, 0, 0, 1], 4000).into(), false)
        .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "reset all pane wake policies"
    );
    let body = response.into_body().collect().await?.to_bytes();
    let value: Value = serde_json::from_slice(&body)?;
    assert_eq!(value["cleared"], expected);
    Ok(())
}

async fn dispatch(host: &dyn AttentionHost, session: Uuid) -> Result<LiveWake> {
    Ok(LiveWakeDispatcher::default()
        .dispatch(
            host,
            &NativeWebChatWake,
            WakeRequest {
                session,
                prompt: WAKE_PROMPT,
                require_unread: true,
                bypass_debounce: true,
                expected_terminal: None,
            },
        )
        .await?)
}

#[derive(Clone, Copy)]
struct MuteAtWrite<'a> {
    host: &'a NativeAttentionHost,
    door: &'a FrontDoor,
    terminal: Uuid,
    bearer: &'a str,
}

impl AttentionHost for MuteAtWrite<'_> {
    fn wake_state(&self, session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        self.host.wake_state(session)
    }

    fn read_state(&self, session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        self.host.read_state(session)
    }

    fn lock_terminal<'a>(
        &'a self,
        terminal_id: &'a str,
    ) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>> {
        assert_eq!(terminal_id, self.terminal.to_string());
        Box::pin(async move {
            let terminal: Box<dyn WakeTerminal + 'a> = Box::new(*self);
            Some(terminal)
        })
    }

    fn node_composer<'a>(
        &'a self,
        terminal: &'a str,
        machine: &'a str,
    ) -> BoxFut<'a, NodeComposer> {
        self.host.node_composer(terminal, machine)
    }

    fn wake_sdk<'a>(&'a self, session: Uuid, prompt: &'a str) -> BoxFut<'a, WakeEffect> {
        self.host.wake_sdk(session, prompt)
    }

    fn record_wake(&self, session: Uuid, sent_at: DateTime<Utc>) -> BoxFut<'_, ()> {
        self.host.record_wake(session, sent_at)
    }
}

impl WakeTerminal for MuteAtWrite<'_> {
    fn activity(&mut self, _: Uuid) -> BoxFut<'_, ComposerActivity> {
        Box::pin(async {
            ComposerActivity {
                state: ComposerState::Empty,
                blocked_reason: None,
                open_turn_fingerprint: None,
            }
        })
    }

    fn sync_composer_attention<'a>(&'a mut self, _: Uuid, _: Option<&'a str>) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }

    fn hold_if_focused(&mut self, _: Uuid) -> BoxFut<'_, bool> {
        Box::pin(async { false })
    }

    fn foreground(&mut self) -> BoxFut<'_, ForegroundProcess> {
        Box::pin(async { ForegroundProcess::AgentCli })
    }

    fn write<'a>(&'a mut self, wake: GuardedWake<'a>) -> BoxFut<'a, WakeEffect> {
        Box::pin(async move {
            set_no_wakes(self.door, self.terminal, self.bearer, true)
                .await
                .expect("toggle after the dispatcher authorizes the write");
            let current = self
                .host
                .read_state(wake.session())
                .await
                .expect("fresh state at the write boundary");
            match wake.revalidate(current.as_ref(), wake.activity()) {
                Ok(_) => WakeEffect::Delivered(Utc::now()),
                Err(reason) => WakeEffect::Refused(reason),
            }
        })
    }
}

async fn confirm_compact_continuation(pool: &Pool, session: Uuid) -> Result<String> {
    let handoff = Uuid::from_u128(30);
    let attempt = "0123456789abcdef0123456789abcdef";
    pool.get()
        .await?
        .batch_execute(&format!(
            "UPDATE sessions SET status = 'awaiting_handoff' WHERE id = '{session}';
             INSERT INTO session_handoffs (id, session_id, current_state, next_steps_json,
                  rendered_markdown, content_sha256, authored_at)
                 VALUES ('{handoff}', '{session}', 'fixture', '[\"next\"]', 'fixture',
                  repeat('0', 64), now());
             INSERT INTO session_handoff_deliveries
                 (handoff_id, attempt_id, boundary_kind, continuation_session_id)
                 VALUES ('{handoff}', '{attempt}', 'compact', '{session}');
             INSERT INTO session_variables (session_id, variables)
                 VALUES ('{session}', jsonb_build_object('set_handoff_pending', jsonb_build_object(
                    'clear_session', false, 'attempt_id', '{attempt}', 'handoff_record_id',
                    '{handoff}')));"
        ))
        .await?;
    Ok(attempt.to_owned())
}

async fn bind_spawned_run(
    pool: &Pool,
    session: Uuid,
    terminal: Uuid,
    project: Uuid,
) -> Result<Uuid> {
    let parent = Uuid::from_u128(31);
    let run = Uuid::from_u128(32);
    pool.get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                  status, agent_depth, session_type)
                 VALUES ('{parent}', 'wakes-fixture-parent', '{MACHINE}', 'codex', '{project}', 2,
                  'idle', 0, 'terminal');
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                  terminal_id, provider, prompt, status)
                 VALUES ('{run}', '{MACHINE}', '{parent}', '{session}', '{terminal}',
                  'codex', '', 'running');
             UPDATE sessions SET status = 'idle', agent_run_id = '{run}', agent_depth = 1
                 WHERE id = '{session}';
             UPDATE terminals SET agent_run_id = '{run}' WHERE id = '{terminal}';"
        ))
        .await?;
    Ok(run)
}

#[tokio::test]
async fn pane_wake_policy_is_independent_durable_and_resettable() -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || migrated_database(&guard)).await??;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-terminal-no-wakes-fixture".into(),
            acquire_timeout: Duration::from_secs(3),
        },
    )?);
    let project: Uuid = PROJECT.parse()?;
    let workspace = Uuid::from_u128(22);
    let tab = Uuid::from_u128(23);
    let first_pane = Uuid::from_u128(24);
    let second_pane = Uuid::from_u128(25);
    let session = Uuid::from_u128(26);
    let mut first = row(12, project, State::Live);
    first.spawn_key = Some("wake-policy-fixture:first".into());
    first.session_id = Some(session);
    first.locator = Some(json!({"host_terminal_id": "first"}));
    first.locator_key = Some("native:fixture:first".into());
    let mut second = row(13, project, State::Live);
    second.spawn_key = Some("wake-policy-fixture:second".into());
    second.locator = Some(json!({"host_terminal_id": "second"}));
    second.locator_key = Some("native:fixture:second".into());
    pool.get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
                 ('{OWNER}', 'wake-policy@example.test', 'Fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id)
                 VALUES ('{MACHINE}', 'wake-policy-fixture', '{OWNER}');
             INSERT INTO projects (id, name) VALUES ('{project}', 'Wake policy fixture');
             INSERT INTO workspaces (id, machine_id, ref, name)
                 VALUES ('{workspace}', '{MACHINE}', 0, 'Wake policy fixture');
             INSERT INTO workspace_tabs (id, workspace_id, ref, project_id, position, layout)
                 VALUES ('{tab}', '{workspace}', 0, '{project}', 0,
                 '{{\"kind\":\"split\",\"axis\":\"horizontal\",\"ratio\":0.5,\"children\":[
                     {{\"kind\":\"pane\",\"pane_id\":\"{first_pane}\"}},
                     {{\"kind\":\"pane\",\"pane_id\":\"{second_pane}\"}}]}}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                  status, agent_depth, session_type)
                 VALUES ('{session}', 'wakes-fixture', '{MACHINE}', 'codex', '{project}', 1,
                  'idle', 0, 'terminal');
             INSERT INTO inter_session_messages (id, from_session, to_session, content, sent_at)
                 VALUES ('{}', '{session}', '{session}', 'fixture message', now());",
            Uuid::from_u128(27),
        ))
        .await?;
    for (terminal, pane, reference) in [(&first, first_pane, 0), (&second, second_pane, 1)] {
        pool.transaction(None, async |tx| repository::insert(tx, terminal).await)
            .await?;
        pool.get()
            .await?
            .execute(
                "INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal)
                 VALUES ($1, $2, $3, $4, false)",
                &[&pane, &tab, &reference, &terminal.id],
            )
            .await?;
        let (scope, stored) = WorkspaceReadStore::new(Arc::clone(&pool), MACHINE)
            .pane(pane)
            .await
            .map_err(|error| anyhow::anyhow!("{}: {}", error.code, error.reason))?
            .context("fixture pane exists")?;
        assert_eq!(scope, workspace.to_string());
        assert_eq!(stored["id"], pane.to_string());
        assert_eq!(stored["tab_id"], tab.to_string());
        assert_eq!(stored["ref"], reference);
        assert_eq!(stored["terminal_id"], terminal.id.to_string());
        assert_eq!(stored["owns_terminal"], false);
    }

    let key = api_key_format::encode(&[91; 32]);
    let bearer = format!("Bearer {key}");
    let backend = common::refused_addr().await;
    let door_for = |terminal: &Terminal| {
        let effects = Arc::new(InventoryEffects {
            owner: Some(OWNER),
            detail: terminal.clone(),
            pages: Mutex::default(),
            queries: Mutex::default(),
        });
        let state = fixture_state_with_pool(effects, backend, &key, Some(Arc::clone(&pool)));
        FrontDoor::new(state.clone(), terminal_routes(&state, RouteBackend::Native))
    };
    let first_door = door_for(&first);
    let second_door = door_for(&second);
    assert!(!read_no_wakes(&first_door, first.id, &bearer).await);
    let host = NativeAttentionHost::new(Arc::clone(&pool), MACHINE, None, Arc::new(|_| {}));
    let late_mute = MuteAtWrite {
        host: &host,
        door: &first_door,
        terminal: first.id,
        bearer: &bearer,
    };
    let muted = LiveWake::Deferred(Some(WakeMethod::NextCallContext), "pane_no_wakes");
    assert_eq!(dispatch(&late_mute, session).await?, muted);
    assert!(read_no_wakes(&first_door, first.id, &bearer).await);
    let state = host
        .read_state(session)
        .await?
        .context("fixture wake state")?;
    assert!(state.unread, "fixture message must be queued");
    let wake = dispatch(&host, session).await?;
    assert!(matches!(
        wake,
        LiveWake::Deferred(Some(WakeMethod::NextCallContext), "pane_no_wakes")
    ));
    assert!(
        host.read_state(session)
            .await?
            .context("queued wake state")?
            .unread
    );
    let attempt = confirm_compact_continuation(&pool, session).await?;
    assert_eq!(
        host.read_state(session)
            .await?
            .context("confirmed compact continuation")?
            .handoff_attempt,
        Some(attempt)
    );
    let passthrough =
        LiveWake::Deferred(Some(WakeMethod::Terminal), "send_keys_target_unconfirmed");
    assert_eq!(dispatch(&host, session).await?, passthrough);

    let run = bind_spawned_run(&pool, session, first.id, project).await?;
    assert_eq!(dispatch(&host, session).await?, passthrough);
    pool.get()
        .await?
        .execute(
            "UPDATE agent_runs SET status = 'completed' WHERE id = $1",
            &[&run],
        )
        .await?;
    assert_eq!(
        dispatch(&host, session).await?,
        LiveWake::Deferred(Some(WakeMethod::NextCallContext), "pane_no_wakes")
    );
    drop(first_door);
    let reconnected = door_for(&first);
    assert!(read_no_wakes(&reconnected, first.id, &bearer).await);
    assert!(!read_no_wakes(&second_door, second.id, &bearer).await);
    set_no_wakes(&reconnected, first.id, &bearer, false).await?;
    assert!(!read_no_wakes(&reconnected, first.id, &bearer).await);
    set_no_wakes(&reconnected, first.id, &bearer, true).await?;
    set_no_wakes(&second_door, second.id, &bearer, true).await?;
    reset_wakes(&reconnected, &bearer, 2).await?;
    assert!(!read_no_wakes(&reconnected, first.id, &bearer).await);
    assert!(!read_no_wakes(&second_door, second.id, &bearer).await);
    reset_wakes(&reconnected, &bearer, 0).await?;
    Ok(())
}

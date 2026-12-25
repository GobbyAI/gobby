use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_ai::AiState;
use gobby_ai::llm::{TextGenerationRequest, TextGenerationService};
use gobby_core::family::{ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::grant::deployment_token;
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use gobby_sessions::SessionServices;
use gobby_sessions::end_status::{EndDisposition, EndStatusOutcome, end_session_status_in};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::hook_summary::HookSummaryOutcome;
use gobby_sessions::ports::{SummaryModelPort, SummaryModelRequest};
use gobby_sessions::transcript_service::TranscriptHost;
use serde_json::json;
use uuid::Uuid;

use super::serving_owner::with_hub;
use crate::serve::ai;

const CHILD: &str = "GOBBY_TEST_NATIVE_SUMMARY_CLI_CHILD";
const MARKDOWN: &str = "## Current State\n\nThe native Codex fixture summarized a synthetic transcript.\n\n## Next Steps\n\nContinue from the stored fixture summary.\n";

#[test]
fn native_install_summarizes_active_and_expired_rows_through_codex() -> Result<()> {
    if std::env::var_os(CHILD).is_some() {
        with_hub(async |pool, machine| summary_rows(pool, machine).await.unwrap());
        return Ok(());
    }
    let child = run_isolated("native_install_summarizes_active_and_expired_rows_through_codex")?;
    assert!(fixture_succeeded(&child), "{}", fixture_diagnostics(&child));
    Ok(())
}

#[test]
fn native_cli_slots_reopen_after_error_timeout_and_drop() -> Result<()> {
    if std::env::var_os(CHILD).is_some() {
        with_hub(async |pool, machine| gate_rows(pool, machine).await.unwrap());
        return Ok(());
    }
    let child = run_isolated("native_cli_slots_reopen_after_error_timeout_and_drop")?;
    assert!(fixture_succeeded(&child), "{}", fixture_diagnostics(&child));
    Ok(())
}

fn run_isolated(test: &str) -> Result<Output> {
    let database = gobby_test_support::hub_guard::database_url_for_tests()?;
    let home = tempfile::tempdir()?;
    let bin = home.path().join("bin");
    fs::create_dir(&bin)?;
    let provider = bin.join("codex");
    fs::write(
        &provider,
        format!(
            r#"#!/bin/sh
[ "$GOBBY_HOOKS_DISABLED" = 1 ] || exit 2
[ -z "${{GOBBY_AGENT_API_TOKEN+x}}" ] || exit 3
prompt=$(/bin/cat)
case "$prompt" in
    *fixture-gate-error)
        : > "$HOME/error-started"
        while [ ! -e "$HOME/fail-now" ]; do /bin/sleep 0.02; done
        exit 9
        ;;
    *fixture-gate-timeout|*fixture-gate-drop)
        : > "$HOME/${{prompt##*-}}-started"
        exec /bin/sleep 30
        ;;
    *fixture-gate-queued)
        : > "$HOME/queued-started"
        ;;
esac
while [ "$#" -gt 0 ]; do
    if [ "$1" = --output-last-message ]; then
        shift
        printf '%s' '{MARKDOWN}' > "$1"
        exit 0
    fi
    shift
done
exit 1
"#
        ),
    )?;
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700))?;
    let (_, module) = module_path!()
        .split_once("::")
        .context("test module path")?;
    Ok(Command::new(std::env::current_exe()?)
        .env_clear()
        .env(CHILD, "1")
        .env("DATABASE_URL", database)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("GOBBY_AGENT_API_TOKEN", "synthetic-token-must-be-stripped")
        .env("PATH", bin)
        .env("HOME", home.path())
        .env("TMPDIR", home.path())
        .current_dir(home.path())
        .arg("--exact")
        .arg(format!("{module}::{test}"))
        .output()?)
}

fn fixture_succeeded(child: &Output) -> bool {
    child.status.success()
        && String::from_utf8_lossy(&child.stdout).contains("test result: ok. 1 passed;")
}

fn fixture_diagnostics(child: &Output) -> String {
    format!(
        "native summary child failed\n{}\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    )
}

async fn summary_rows(pool: Arc<Pool>, machine: Uuid) -> Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path().canonicalize()?;
    let project = Uuid::new_v4();
    let precompact = Uuid::new_v4();
    let ended = Uuid::new_v4();
    let scope = HookMutationScope {
        machine_id: machine,
        project_id: project,
    };
    fs::write(home.join("machine_id"), machine.to_string())?;
    let token = deployment_token(&home);
    seed(&pool, &home, &token, scope, [precompact, ended]).await?;
    pool.rebind_fence(WriteFence::new(&token, 1));

    let context = native_context(&pool, home, machine).await?;
    let sessions = SessionServices::from_context(&context).context("native session services")?;
    let capture = pool.capture_fence();
    let ended_status = capture
        .clone()
        .scope(pool.transaction(None, async |transaction| -> Result<_> {
            Ok(end_session_status_in(
                transaction,
                ended,
                scope,
                EndDisposition::Ordinary,
                Arc::new(|_| {}),
            )
            .await?)
        }))
        .await?;
    assert!(
        matches!(ended_status, EndStatusOutcome::Applied(row) if row.status.as_deref() == Some("expired"))
    );

    let outcomes = capture
        .scope(tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                sessions.generate_hook_summary(precompact, scope),
                sessions.generate_owned_hook_summary(ended, scope),
            )
        }))
        .await?;
    if outcomes != (HookSummaryOutcome::Stored, HookSummaryOutcome::Stored) {
        let port = context
            .extension::<SummaryModelPort>()
            .context("native summary model port")?;
        let diagnostic = port
            .0
            .generate(SummaryModelRequest {
                prompt: "Summarize the synthetic fixture.".into(),
                system_prompt: "Write synthetic summary markdown.".into(),
                caller: "sessions.summary",
                feature: json!({"candidates": ["codex/fixture-model"]}),
            })
            .await;
        anyhow::bail!(
            "native summary outcomes for PreCompact and the end which won expiry: {outcomes:?}; same native model port: {diagnostic:?}"
        );
    }
    let db = pool.get().await?;
    for (session, status) in [(precompact, "active"), (ended, "expired")] {
        let row = db
            .query_one(
                "SELECT status, summary_markdown FROM sessions WHERE id = $1",
                &[&session],
            )
            .await?;
        assert_eq!(row.get::<_, String>(0), status);
        assert_eq!(
            row.get::<_, Option<String>>(1).as_deref().map(str::trim),
            Some(MARKDOWN.trim())
        );
    }
    Ok(())
}

async fn native_context(
    pool: &Arc<Pool>,
    home: std::path::PathBuf,
    machine: Uuid,
) -> Result<FamilyContext> {
    let mut extensions = Extensions::new();
    let source = ai::install_native(&mut extensions, pool, &home, Some(&machine.to_string()))?;
    let epoch = source.read().await?;
    assert_eq!(epoch.revision, 1, "the native configuration was read");
    extensions
        .insert(TranscriptHost::new(Arc::clone(pool), home.clone()).with_user_home(home.clone()));
    let (config_publisher, config) = config_channel(epoch);
    Ok(FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(pool)),
        config,
        home,
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    }))
}

async fn gate_rows(pool: Arc<Pool>, machine: Uuid) -> Result<()> {
    let daemon_home = tempfile::tempdir()?;
    let home = daemon_home.path().canonicalize()?;
    let scope = HookMutationScope {
        machine_id: machine,
        project_id: Uuid::new_v4(),
    };
    seed(&pool, &home, &deployment_token(&home), scope, []).await?;
    let context = native_context(&pool, home, machine).await?;
    let general = context
        .extension::<TextGenerationService>()
        .context("native generation service")?;
    let state = context
        .extension::<Arc<AiState>>()
        .context("native AI state")?;
    let second = TextGenerationService::new(Arc::clone(state.as_ref()));
    let marker_dir = std::env::current_dir()?;

    let owner = Arc::clone(&general);
    let error = tokio::spawn(async move { owner.generate_result(&cli_request("error")).await });
    wait_for_start(&marker_dir.join("error-started")).await?;
    let mut queued = cli_request("queued");
    queued.total_timeout_seconds = Some(0.3);
    let waiting_result = second.generate_result(&queued).await;
    fs::write(marker_dir.join("fail-now"), [])?;
    assert!(
        error.await?.is_err(),
        "the failing fixture releases its permit"
    );
    assert!(
        waiting_result.is_err(),
        "the second service times out while the first holds the sole permit"
    );
    assert!(
        !marker_dir.join("queued-started").exists(),
        "no waiting candidate process was started"
    );
    assert_cli_success(&second, "after-error").await?;

    let mut timeout = cli_request("timeout");
    timeout.cli_candidate_timeout_seconds = Some(1.0);
    assert!(general.generate_result(&timeout).await.is_err());
    assert!(marker_dir.join("timeout-started").exists());
    assert_cli_success(&second, "after-timeout").await?;

    let drop_call =
        tokio::spawn(async move { general.generate_result(&cli_request("drop")).await });
    wait_for_start(&marker_dir.join("drop-started")).await?;
    drop_call.abort();
    assert!(drop_call.await.unwrap_err().is_cancelled());
    assert_cli_success(&second, "after-drop").await?;
    Ok(())
}

async fn assert_cli_success(service: &TextGenerationService, fixture: &str) -> Result<()> {
    let result = service
        .generate_result(&cli_request(fixture))
        .await
        .map_err(|error| anyhow::anyhow!("generation {fixture} failed: {error:?}"))?;
    assert_eq!(result.text.trim(), MARKDOWN.trim());
    Ok(())
}

fn cli_request(fixture: &str) -> TextGenerationRequest {
    TextGenerationRequest {
        prompt: format!("fixture-gate-{fixture}"),
        candidates: vec![json!("codex/fixture-model")],
        total_timeout_seconds: Some(5.0),
        ..Default::default()
    }
}

async fn wait_for_start(marker: &Path) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    Ok(())
}

async fn seed(
    pool: &Pool,
    home: &Path,
    token: &str,
    scope: HookMutationScope,
    sessions: impl IntoIterator<Item = Uuid>,
) -> Result<()> {
    let client = pool.get().await?;
    let user = Uuid::new_v4();
    client.execute("INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'native-summary@example.invalid', 'Fixture', 'unused')", &[&user]).await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&scope.machine_id, &user],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'summary-fixture')",
            &[&scope.project_id],
        )
        .await?;
    client.execute("INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 1, 'fixture')", &[&token]).await?;
    let state = json!({
        "desired_values": {},
        "active_values": {
            "ai.generation.spawn_cold_max_concurrency": 1,
            "session_summary.candidates": ["codex/fixture-model"],
        },
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {},
    });
    client.execute("INSERT INTO config_active_state (deployment_token, revision, state) VALUES ($1, 1, $2::text::jsonb)", &[&token, &state.to_string()]).await?;
    let transcripts = home.join(".claude/projects");
    fs::create_dir_all(&transcripts)?;
    for session in sessions {
        let transcript = transcripts.join(format!("{session}.jsonl"));
        let user = json!({"type": "user", "uuid": "fixture-user", "timestamp": "2026-01-01T00:00:00Z", "message": {"role": "user", "content": "Summarize the fixture."}});
        let assistant = json!({"type": "assistant", "uuid": "fixture-assistant", "timestamp": "2026-01-01T00:00:01Z", "message": {"role": "assistant", "content": [{"type": "text", "text": "The fixture is complete."}]}});
        fs::write(&transcript, format!("{user}\n{assistant}\n"))?;
        client.execute("INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, transcript_path) VALUES ($1, $2, $3, 'claude', $4, 'active', $5)", &[&session, &session.to_string(), &scope.machine_id, &scope.project_id, &transcript.to_str().context("UTF-8 transcript path")?]).await?;
    }
    Ok(())
}

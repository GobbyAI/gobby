#[path = "support/handoff_python.rs"]
mod handoff_python;
mod support;

use std::sync::{Arc, Mutex};

use anyhow::Result;
use chrono::DateTime;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_lineage::current_run_session_id;
use gobby_sessions::clear_lineage::{ClearSuccessorClaims, bind_native_clear_successor};
use gobby_sessions::events::StatusEffects;
use gobby_sessions::hook_rows::{
    ContestedExpiryCause, HookContextUsage, HookExternalSession, HookLaunchBinding,
    HookLaunchRotation, HookLaunchRowKind, HookList, HookMutationScope, HookRegistration, HookRows,
    HookSessionPatch, HookUsage, RegistrationParent,
};
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::ports::TerminalBinding;
use gobby_sessions::usage_ledger::write_session_usage_in;
use serde_json::{Value, json};
use support::{MACHINE, MARKER, PROJECT, SESSION, with_fixture, with_session};
use tokio_postgres::error::SqlState;
use uuid::Uuid;

fn collect_effects() -> (StatusSink, Arc<Mutex<Vec<StatusEffects>>>) {
    let effects = Arc::new(Mutex::new(Vec::new()));
    let sink = {
        let effects = effects.clone();
        Arc::new(move |effect| effects.lock().expect("hook effects").push(effect))
    };
    (sink, effects)
}

#[test]
fn update_rejects_invalid_status_even_for_a_missing_session() -> Result<()> {
    with_session("active", async |pool| {
        let (sink, effects) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let id = Uuid::new_v4();
        let error = rows
            .update(
                id,
                HookSessionPatch {
                    status: Some("invalid-fixture-status"),
                    ..HookSessionPatch::default()
                },
            )
            .await
            .expect_err("invalid status must fail before returning a missing row");
        assert!(error.to_string().contains("Invalid session status"));
        assert!(effects.lock().expect("hook effects").is_empty());
        Ok(())
    })
}

#[test]
fn usage_metadata_preserves_nullable_counts_and_rejects_negative_usage() -> Result<()> {
    with_session("active", async |pool| {
        pool.transaction(None, async |tx| -> Result<()> {
            tx.execute(
                "UPDATE sessions SET usage_input_tokens = NULL, usage_output_tokens = 9,
                 usage_cache_creation_tokens = NULL, usage_cache_read_tokens = 4 WHERE id = $1",
                &[&SESSION],
            )
            .await?;
            assert_eq!(
                write_session_usage_in(tx, SESSION, None, Some(9832), None).await?,
                1
            );
            assert_eq!(
                write_session_usage_in(tx, SESSION, None, None, Some("fixture-model")).await?,
                1
            );
            let rejected = HookUsage {
                output_tokens: -1,
                ..HookUsage::default()
            };
            assert_eq!(
                write_session_usage_in(tx, SESSION, Some(&rejected), Some(1), Some("refused"))
                    .await?,
                0,
            );
            assert_eq!(
                write_session_usage_in(tx, SESSION, None, None, None).await?,
                0
            );
            Ok(())
        })
        .await?;
        let (sink, _) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let row = rows.get(SESSION).await?.expect("usage row");
        assert_eq!(row.usage_input_tokens, None);
        assert_eq!(row.usage_output_tokens, Some(9));
        assert_eq!(row.usage_cache_creation_tokens, None);
        assert_eq!(row.usage_cache_read_tokens, Some(4));
        assert_eq!(row.context_window, Some(9832));
        assert_eq!(row.model.as_deref(), Some("fixture-model"));

        rows.update_usage(SESSION, HookUsage::default()).await?;
        let row = rows.get(SESSION).await?.expect("usage row");
        assert_eq!(row.usage_input_tokens, Some(0));
        assert_eq!(row.usage_output_tokens, Some(0));
        assert_eq!(row.usage_cache_creation_tokens, Some(0));
        assert_eq!(row.usage_cache_read_tokens, Some(0));
        assert_eq!(row.context_window, Some(9832));
        assert_eq!(row.model.as_deref(), Some("fixture-model"));
        Ok(())
    })
}

fn launch_request(expected_external_id: &str) -> HookLaunchBinding<'_> {
    HookLaunchBinding {
        session_id: SESSION,
        scope: HookMutationScope {
            machine_id: MACHINE,
            project_id: PROJECT,
        },
        source: "codex",
        kind: HookLaunchRowKind::Terminal,
        expected_external_id,
        observed_external_id: "observed-launch",
    }
}

fn launch_lookup<'a>(external_id: &'a str, session_type: &'a str) -> HookExternalSession<'a> {
    HookExternalSession {
        external_id,
        source: "codex",
        project_id: Some(PROJECT),
        session_type: Some(session_type),
    }
}

#[test]
fn launch_bind_replaces_unbound_terminal_and_web_chat_mappings() -> Result<()> {
    with_session("active", async |pool| {
        let (sink, _) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let unbound = SESSION.to_string();
        for (session_type, kind) in [
            ("terminal", HookLaunchRowKind::Terminal),
            ("web_chat", HookLaunchRowKind::WebChat),
        ] {
            pool.get()
                .await?
                .execute(
                    "UPDATE sessions SET external_id = $2, session_type = $3 WHERE id = $1",
                    &[&SESSION, &unbound, &session_type],
                )
                .await?;
            let request = HookLaunchBinding {
                kind,
                ..launch_request(&unbound)
            };
            let old = launch_lookup(&unbound, session_type);
            let new = launch_lookup(request.observed_external_id, session_type);
            assert_eq!(rows.lookup_session_id(old).await?, Some(SESSION));
            assert_eq!(rows.get_session_id(new).await?, None);
            assert!(
                rows.bind_launch(request).await?,
                "bind unbound {session_type}"
            );
            assert_eq!(
                rows.get(SESSION).await?.expect("launch row").external_id,
                request.observed_external_id
            );
            assert_eq!(rows.get_session_id(old).await?, None);
            assert_eq!(rows.get_session_id(new).await?, Some(SESSION));
        }
        Ok(())
    })
}

#[test]
fn launch_bind_accepts_an_idempotent_current_binding() -> Result<()> {
    with_session("active", async |pool| {
        let (sink, _) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let request = HookLaunchBinding {
            observed_external_id: "fixture-session",
            ..launch_request("fixture-session")
        };
        let current = launch_lookup("fixture-session", "terminal");
        let before = rows.get(SESSION).await?.expect("launch row");
        assert_eq!(rows.get_session_id(current).await?, None);
        assert!(rows.bind_launch(request).await?, "accept current binding");
        let after = rows.get(SESSION).await?.expect("launch row");
        assert_eq!(after.external_id, before.external_id);
        assert_eq!(after.updated_at, before.updated_at);
        assert_eq!(rows.get_session_id(current).await?, Some(SESSION));
        Ok(())
    })
}

#[test]
fn launch_bind_rejects_missing_wrong_scope_or_changed_binding() -> Result<()> {
    with_session("active", async |pool| {
        let (sink, _) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let unbound = SESSION.to_string();
        let request = launch_request(&unbound);
        let foreign = Uuid::new_v4();
        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET external_id = $2 WHERE id = $1",
                &[&SESSION, &unbound],
            )
            .await?;
        let old = launch_lookup(&unbound, "terminal");
        let new = launch_lookup(request.observed_external_id, "terminal");
        let before = rows.get(SESSION).await?.expect("launch row");
        assert_eq!(rows.lookup_session_id(old).await?, Some(SESSION));
        assert_eq!(rows.get_session_id(new).await?, None);
        for (case, refusal) in [
            (
                "missing row",
                HookLaunchBinding {
                    session_id: foreign,
                    ..request
                },
            ),
            (
                "wrong project",
                HookLaunchBinding {
                    scope: HookMutationScope {
                        project_id: foreign,
                        ..request.scope
                    },
                    ..request
                },
            ),
            (
                "wrong machine",
                HookLaunchBinding {
                    scope: HookMutationScope {
                        machine_id: foreign,
                        ..request.scope
                    },
                    ..request
                },
            ),
            (
                "wrong source",
                HookLaunchBinding {
                    source: "claude",
                    ..request
                },
            ),
            (
                "wrong kind",
                HookLaunchBinding {
                    kind: HookLaunchRowKind::WebChat,
                    ..request
                },
            ),
            (
                "stale expected",
                HookLaunchBinding {
                    expected_external_id: request.observed_external_id,
                    ..request
                },
            ),
        ] {
            assert!(!rows.bind_launch(refusal).await?, "{case}");
            let after = rows.get(SESSION).await?.expect("launch row");
            assert_eq!(after.external_id, before.external_id, "{case}");
            assert_eq!(after.updated_at, before.updated_at, "{case}");
            assert_eq!(rows.get_session_id(old).await?, Some(SESSION), "{case}");
            assert_eq!(rows.get_session_id(new).await?, None, "{case}");
        }
        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET external_id = 'another-launch' WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        let occupied = launch_lookup("another-launch", "terminal");
        assert_eq!(rows.lookup_session_id(occupied).await?, Some(SESSION));
        for prior in [unbound.as_str(), "another-launch"] {
            assert!(
                !rows.bind_launch(launch_request(prior)).await?,
                "occupied binding with expectation {prior}"
            );
            assert_eq!(
                rows.get(SESSION).await?.expect("launch row").external_id,
                "another-launch"
            );
            assert_eq!(rows.get_session_id(occupied).await?, Some(SESSION));
            assert_eq!(rows.get_session_id(new).await?, None);
        }
        Ok(())
    })
}

#[test]
fn launch_bind_rejects_expired_and_deleted_rows() -> Result<()> {
    with_session("active", async |pool| {
        let (sink, _) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let unbound = SESSION.to_string();
        let request = launch_request(&unbound);
        let old = launch_lookup(&unbound, "terminal");
        let new = launch_lookup(request.observed_external_id, "terminal");
        for status in ["expired", "deleted"] {
            pool.get()
                .await?
                .execute(
                    "UPDATE sessions SET external_id = $2, status = $3 WHERE id = $1",
                    &[&SESSION, &unbound, &status],
                )
                .await?;
            assert_eq!(rows.get_session_id(old).await?, None);
            assert_eq!(rows.get_session_id(new).await?, None);
            assert!(!rows.bind_launch(request).await?, "{status}");
            let row = rows.get(SESSION).await?.expect("launch row");
            assert_eq!(row.external_id, unbound);
            assert_eq!(row.status.as_deref(), Some(status));
            assert_eq!(rows.get_session_id(old).await?, None);
            assert_eq!(rows.get_session_id(new).await?, None);
        }
        Ok(())
    })
}

async fn droid_launch_rotation(
    pool: &Pool,
    stored_external_id: &str,
) -> Result<HookLaunchRotation<'static>> {
    pool.get()
        .await?
        .execute(
            "UPDATE sessions SET source = 'droid', external_id = $2 WHERE id = $1",
            &[&SESSION, &stored_external_id],
        )
        .await?;
    Ok(HookLaunchRotation {
        session_id: SESSION,
        scope: HookMutationScope {
            machine_id: MACHINE,
            project_id: PROJECT,
        },
        source: "droid",
        kind: HookLaunchRowKind::Terminal,
        previous_external_id: "previous-droid",
        observed_external_id: "replacement-droid",
    })
}

fn droid_launch_lookup(external_id: &str) -> HookExternalSession<'_> {
    HookExternalSession {
        source: "droid",
        ..launch_lookup(external_id, "terminal")
    }
}

#[test]
fn launch_rotate_replaces_the_verified_previous_binding() -> Result<()> {
    with_session("active", async |pool| {
        let request = droid_launch_rotation(&pool, "previous-droid").await?;
        let (sink, _) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let old = droid_launch_lookup(request.previous_external_id);
        let new = droid_launch_lookup(request.observed_external_id);
        assert_eq!(rows.lookup_session_id(old).await?, Some(SESSION));
        assert_eq!(rows.get_session_id(new).await?, None);

        assert!(
            rows.rotate_launch(request).await?,
            "rotate verified previous binding"
        );

        assert_eq!(
            rows.get(SESSION).await?.expect("launch row").external_id,
            request.observed_external_id
        );
        assert_eq!(rows.get_session_id(old).await?, None);
        assert_eq!(rows.get_session_id(new).await?, Some(SESSION));
        Ok(())
    })
}

#[test]
fn launch_rotate_accepts_retry_after_the_replacement_committed() -> Result<()> {
    with_session("active", async |pool| {
        let request = droid_launch_rotation(&pool, "replacement-droid").await?;
        let (sink, _) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let current = droid_launch_lookup(request.observed_external_id);
        let before = rows.get(SESSION).await?.expect("launch row");
        assert_eq!(rows.get_session_id(current).await?, None);

        assert!(
            rows.rotate_launch(request).await?,
            "accept retry after replacement committed"
        );

        let after = rows.get(SESSION).await?.expect("launch row");
        assert_eq!(after.external_id, before.external_id);
        assert_eq!(after.updated_at, before.updated_at);
        assert_eq!(rows.get_session_id(current).await?, Some(SESSION));
        Ok(())
    })
}

#[test]
fn launch_rotate_refuses_ineligible_scope_and_unverified_previous_binding() -> Result<()> {
    with_session("active", async |pool| {
        let request = droid_launch_rotation(&pool, "previous-droid").await?;
        let (sink, _) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let foreign = Uuid::new_v4();
        let old = droid_launch_lookup(request.previous_external_id);
        let new = droid_launch_lookup(request.observed_external_id);
        let before = rows.get(SESSION).await?.expect("launch row");
        assert_eq!(rows.lookup_session_id(old).await?, Some(SESSION));
        assert_eq!(rows.get_session_id(new).await?, None);
        for (case, refusal) in [
            (
                "missing row",
                HookLaunchRotation {
                    session_id: foreign,
                    ..request
                },
            ),
            (
                "wrong project",
                HookLaunchRotation {
                    scope: HookMutationScope {
                        project_id: foreign,
                        ..request.scope
                    },
                    ..request
                },
            ),
            (
                "wrong machine",
                HookLaunchRotation {
                    scope: HookMutationScope {
                        machine_id: foreign,
                        ..request.scope
                    },
                    ..request
                },
            ),
            (
                "wrong source",
                HookLaunchRotation {
                    source: "codex",
                    ..request
                },
            ),
            (
                "wrong kind",
                HookLaunchRotation {
                    kind: HookLaunchRowKind::WebChat,
                    ..request
                },
            ),
            (
                "wrong previous ID",
                HookLaunchRotation {
                    previous_external_id: "another-droid",
                    ..request
                },
            ),
        ] {
            assert!(!rows.rotate_launch(refusal).await?, "{case}");
            let after = rows.get(SESSION).await?.expect("launch row");
            assert_eq!(after.external_id, before.external_id, "{case}");
            assert_eq!(after.updated_at, before.updated_at, "{case}");
            assert_eq!(rows.get_session_id(old).await?, Some(SESSION), "{case}");
            assert_eq!(rows.get_session_id(new).await?, None, "{case}");
        }

        for status in ["expired", "deleted"] {
            pool.get()
                .await?
                .execute(
                    "UPDATE sessions SET status = $2 WHERE id = $1",
                    &[&SESSION, &status],
                )
                .await?;
            assert_eq!(rows.get_session_id(old).await?, None, "{status}");
            assert_eq!(rows.get_session_id(new).await?, None, "{status}");
            assert!(!rows.rotate_launch(request).await?, "{status}");
            let after = rows.get(SESSION).await?.expect("launch row");
            assert_eq!(after.external_id, before.external_id, "{status}");
            assert_eq!(after.status.as_deref(), Some(status));
            assert_eq!(rows.get_session_id(old).await?, None, "{status}");
            assert_eq!(rows.get_session_id(new).await?, None, "{status}");
        }
        Ok(())
    })
}

#[test]
fn launch_rotate_rollback_preserves_the_previous_row_and_cache() -> Result<()> {
    with_session("active", async |pool| {
        let request = droid_launch_rotation(&pool, "previous-droid").await?;
        let (sink, _) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let old = droid_launch_lookup(request.previous_external_id);
        let new = droid_launch_lookup(request.observed_external_id);
        let before = rows.get(SESSION).await?.expect("launch row");
        assert_eq!(rows.lookup_session_id(old).await?, Some(SESSION));
        assert_eq!(rows.get_session_id(new).await?, None);

        let result = pool
            .transaction(None, async |tx| -> Result<()> {
                let _refresh = rows
                    .rotate_launch_in(tx, request)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("rotation in caller transaction was refused"))?;
                let staged: String = tx
                    .query_one(
                        "SELECT external_id FROM sessions WHERE id = $1",
                        &[&SESSION],
                    )
                    .await?
                    .try_get(0)?;
                assert_eq!(staged, request.observed_external_id);
                anyhow::bail!("rollback caller transaction");
            })
            .await;

        let after = rows.get(SESSION).await?.expect("launch row");
        assert_eq!(after.external_id, before.external_id);
        assert_eq!(after.updated_at, before.updated_at);
        assert_eq!(rows.get_session_id(old).await?, Some(SESSION));
        assert_eq!(rows.get_session_id(new).await?, None);
        assert_eq!(
            result.expect_err("transaction must roll back").to_string(),
            "rollback caller transaction"
        );
        Ok(())
    })
}

#[test]
fn launch_rotate_stale_refresh_preserves_the_newer_committed_mapping() -> Result<()> {
    with_session("active", async |pool| {
        let first = droid_launch_rotation(&pool, "previous-droid").await?;
        let (sink, _) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let refresh = pool
            .transaction(None, async |tx| -> Result<_> {
                Ok(rows.rotate_launch_in(tx, first).await?)
            })
            .await?
            .expect("first rotation returns cache refresh");
        let second = HookLaunchRotation {
            previous_external_id: first.observed_external_id,
            observed_external_id: "newer-droid",
            ..first
        };
        assert!(rows.rotate_launch(second).await?, "commit newer binding");
        let current = droid_launch_lookup(second.observed_external_id);
        let stale = droid_launch_lookup(first.observed_external_id);
        assert_eq!(rows.get_session_id(current).await?, Some(SESSION));
        assert_eq!(rows.get_session_id(stale).await?, None);

        rows.apply_cache_refresh(refresh).await;

        assert_eq!(rows.get_session_id(stale).await?, None);
        assert_eq!(rows.get_session_id(current).await?, Some(SESSION));
        assert_eq!(
            rows.get(SESSION).await?.expect("launch row").external_id,
            second.observed_external_id
        );
        Ok(())
    })
}

fn assert_session_updated(effects: &Mutex<Vec<StatusEffects>>, session_id: Uuid, project_id: Uuid) {
    let mut effects = effects.lock().expect("hook effects");
    assert_eq!(effects.len(), 1);
    let effect = effects.pop().expect("session update effect");
    assert_eq!(effect.session_id, session_id);
    assert_eq!(effect.project_id, project_id);
    assert_eq!(effect.event, "session_updated");
    assert!(effect.transition.is_none());
}

#[test]
fn active_hook_lookup_filters_before_newest_across_projects() -> Result<()> {
    with_session("awaiting_handoff", async |pool| {
        let other_project = Uuid::new_v4();
        let newer = Uuid::new_v4();
        let other_source = Uuid::new_v4();
        let web_chat = Uuid::new_v4();
        pool.transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'other-project')",
                &[&other_project],
            )
            .await?;
            tx.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                       status, session_type, updated_at)
                 VALUES ($1, 'fixture-session', $4, 'codex', $5, 10, 'closed', 'terminal',
                         now() + interval '2 seconds'),
                        ($2, 'fixture-session', $4, 'claude', $5, 11, 'active', 'terminal',
                         now() + interval '3 seconds'),
                        ($3, 'fixture-session', $4, 'codex', $5, 12, 'active', 'web_chat',
                         now() + interval '4 seconds')",
                &[&newer, &other_source, &web_chat, &MACHINE, &other_project],
            )
            .await?;
            Ok(())
        })
        .await?;
        let (sink, effects) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        assert_eq!(
            rows.find_active_by_external_id("fixture-session", "codex", "terminal")
                .await?
                .expect("older live terminal")
                .id,
            SESSION
        );
        assert_eq!(
            rows.find_by_external_id_any_project(
                "fixture-session",
                "codex",
                Some("terminal"),
                MACHINE
            )
            .await?
            .expect("newer closed terminal")
            .id,
            newer
        );
        pool.transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.execute(
                "UPDATE sessions SET status = 'idle', updated_at = now() + interval '2 seconds'
                 WHERE id = $1",
                &[&newer],
            )
            .await?;
            Ok(())
        })
        .await?;
        assert_eq!(
            rows.find_active_by_external_id("fixture-session", "codex", "terminal")
                .await?
                .expect("newest live terminal")
                .id,
            newer
        );
        pool.transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.execute(
                "UPDATE sessions SET status = 'completed' WHERE id = ANY($1)",
                &[&&[SESSION, newer][..]],
            )
            .await?;
            Ok(())
        })
        .await?;
        assert!(
            rows.find_active_by_external_id("fixture-session", "codex", "terminal")
                .await?
                .is_none()
        );
        assert!(effects.lock().expect("hook effects").is_empty());
        Ok(())
    })
}

async fn variables(pool: &Pool, id: Uuid) -> Result<Value> {
    Ok(pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            let row = tx
                .query_one(
                    "SELECT variables FROM session_variables WHERE session_id = $1",
                    &[&id],
                )
                .await?;
            Ok(row.try_get(0)?)
        })
        .await?)
}

#[test]
fn live_hook_lookup_matches_python() -> Result<()> {
    with_session("awaiting_handoff", async |pool| {
        let foreign_project = Uuid::new_v4();
        let foreign_session = Uuid::new_v4();
        let web_chat = Uuid::new_v4();
        pool.transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'other-project')",
                &[&foreign_project],
            )
            .await?;
            tx.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                       status, updated_at)
                 VALUES ($1, 'fixture-session', $2, 'codex', $3, 9, 'active',
                         now() + interval '1 second')",
                &[&foreign_session, &MACHINE, &foreign_project],
            )
            .await?;
            tx.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                       status, session_type)
                 VALUES ($1, 'fixture-session', $2, 'codex', $3, 10, 'active', 'web_chat')",
                &[&web_chat, &MACHINE, &PROJECT],
            )
            .await?;
            Ok(())
        })
        .await?;
        let (sink, _) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let matched = HookExternalSession {
            external_id: "fixture-session",
            source: "codex",
            project_id: Some(PROJECT),
            session_type: Some("terminal"),
        };
        assert_eq!(rows.get(SESSION).await?.expect("hook row").id, SESSION);
        assert!(rows.get(Uuid::new_v4()).await?.is_none());
        assert_eq!(
            rows.list(HookList {
                project_id: Some(PROJECT),
                source: Some("codex"),
                statuses: Some(&["idle", "awaiting_handoff"]),
                machine_id: Some(MACHINE),
                exclude_subagents: true,
                ..HookList::default()
            })
            .await?
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>(),
            [SESSION]
        );
        assert_eq!(
            rows.find_by_external_id(matched)
                .await?
                .expect("scoped identity")
                .id,
            SESSION
        );
        assert_eq!(
            rows.find_by_external_id_any_project(
                "fixture-session",
                "codex",
                Some("terminal"),
                MACHINE
            )
            .await?
            .expect("newest unscoped session")
            .id,
            foreign_session
        );
        assert_eq!(rows.get_session_id(matched).await?, None);
        assert_eq!(
            rows.lookup_session_id(HookExternalSession {
                session_type: None,
                ..matched
            })
            .await?,
            Some(SESSION)
        );
        assert_eq!(rows.lookup_session_id(matched).await?, Some(SESSION));
        assert_eq!(rows.get_session_id(matched).await?, Some(SESSION));
        assert_eq!(
            rows.find_parent(MACHINE, PROJECT, Some("codex"), "awaiting_handoff", 10)
                .await?
                .expect("same-project handoff parent")
                .id,
            SESSION
        );
        assert_eq!(
            rows.resolve_session_reference("#9", Some(PROJECT)).await?,
            SESSION
        );
        assert_eq!(
            rows.resolve_session_reference("other-project#9", Some(PROJECT))
                .await?,
            foreign_session
        );
        assert_eq!(
            rows.resolve_session_reference("unrecorded-ref", Some(PROJECT))
                .await
                .expect_err("unknown hook reference")
                .message(),
            "Session 'unrecorded-ref' not found"
        );
        let ambiguous = rows
            .resolve_session_reference("fixture-session", None)
            .await
            .expect_err("ambiguous hook reference");
        assert!(
            ambiguous
                .message()
                .starts_with("Ambiguous session prefix 'fixture-session'")
        );
        assert!(ambiguous.message().contains(&SESSION.to_string()));
        assert!(ambiguous.message().contains(&foreign_session.to_string()));
        let cross_source = HookExternalSession {
            source: "grok",
            ..matched
        };
        assert_eq!(
            rows.recover_session(cross_source)
                .await?
                .expect("cross-source recovery")
                .id,
            SESSION
        );
        assert_eq!(rows.get_session_id(cross_source).await?, None);
        assert!(
            rows.recover_session(HookExternalSession {
                project_id: None,
                ..cross_source
            })
            .await?
            .is_none()
        );

        let registration = HookRegistration {
            external_id: "hook-start-id",
            source: "codex",
            project_id: Some(PROJECT),
            machine_id: Some(MACHINE),
            parent: RegistrationParent::Explicit(Some(SESSION)),
            transcript_path: Some("/isolated/hook-start.jsonl"),
            git_branch: Some("fixture-branch"),
            project_path: None,
            terminal_context: None,
            workflow_name: Some("fixture-flow"),
            agent_depth: 1,
            sandbox_enabled: Some(false),
        };
        let id = rows
            .register_session(registration)
            .await?
            .expect("durable hook identity");
        let registered = rows.get(id).await?.expect("registered hook row");
        assert_eq!(
            rows.get_session_id(HookExternalSession {
                external_id: "hook-start-id",
                ..matched
            })
            .await?,
            Some(id)
        );
        assert_eq!(registered.parent_session_id, Some(SESSION));
        assert_eq!(registered.project_id, PROJECT);
        assert_eq!(registered.agent_depth, Some(1));
        assert_eq!(registered.git_branch.as_deref(), Some("fixture-branch"));
        assert_eq!(registered.workflow_name.as_deref(), Some("fixture-flow"));
        assert_eq!(
            registered.transcript_path.as_deref(),
            Some("/isolated/hook-start.jsonl")
        );

        let unscoped = HookExternalSession {
            project_id: None,
            ..matched
        };
        assert_eq!(rows.lookup_session_id(matched).await?, Some(SESSION));
        assert_eq!(rows.get_session_id(unscoped).await?, Some(SESSION));
        let foreign = HookExternalSession {
            project_id: Some(foreign_project),
            ..matched
        };
        assert_eq!(
            rows.lookup_session_id(foreign).await?,
            Some(foreign_session)
        );
        assert_eq!(rows.get_session_id(unscoped).await?, None);

        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET status = 'expired' WHERE id = $1",
                &[&foreign_session],
            )
            .await?;
        assert_eq!(rows.get_session_id(foreign).await?, None);
        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET status = 'active' WHERE id = $1",
                &[&foreign_session],
            )
            .await?;
        assert_eq!(rows.get_session_id(foreign).await?, None);
        assert_eq!(
            rows.recover_session(foreign)
                .await?
                .expect("same-source recovery")
                .id,
            foreign_session
        );
        assert_eq!(rows.get_session_id(foreign).await?, Some(foreign_session));
        Ok(())
    })
}

#[test]
fn hook_mutation_counters_match_storage() -> Result<()> {
    with_fixture("active", async |pool, database_url| {
        let seeded = handoff_python::run(database_url, PYTHON_SEED_USAGE, &Value::Null)?;
        assert_eq!(seeded, json!(true), "Python storage accepted the seed");
        pool.transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.execute(
                "UPDATE sessions SET transcript_processed = true, transcript_processing_failure_count = 2,
                   transcript_processing_last_error_code = 'provider_error'
                 WHERE id = $1",
                &[&SESSION],
            )
            .await?;
            Ok(())
        })
        .await?;
        let (sink, effects) = collect_effects();
        let (summary_sink, summary_effects) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let summaries = HookRows::new(&pool, &summary_sink, None, MACHINE);
        let (patched, summarized) = tokio::try_join!(
            rows.update(
                SESSION,
                HookSessionPatch {
                    transcript_path: Some(Some("/isolated/rollout.jsonl")),
                    reasoning_effort: Some(Some("medium")),
                    ..HookSessionPatch::default()
                }
            ),
            summaries.update_summary(
                SESSION,
                Some("/isolated/summary.md"),
                Some("Recorded summary")
            ),
        )?;
        assert!(patched.is_some());
        assert!(summarized.is_some());
        assert_session_updated(&effects, SESSION, PROJECT);
        assert_session_updated(&summary_effects, SESSION, PROJECT);
        assert!(rows.reset_transcript_processed(SESSION).await?.is_some());
        assert!(rows.mark_had_edits(SESSION).await?.is_some());
        assert!(
            rows.update_usage(
                SESSION,
                HookUsage {
                    input_tokens: 120,
                    output_tokens: 24,
                    cache_creation_tokens: 18,
                    cache_read_tokens: 6,
                    ..HookUsage::default()
                }
            )
            .await?
        );
        assert!(
            !rows
                .update_usage(
                    SESSION,
                    HookUsage {
                        input_tokens: -1,
                        ..HookUsage::default()
                    }
                )
                .await?
        );
        let timestamp = DateTime::parse_from_rfc3339("2026-11-03T14:05:06Z")?.to_utc();
        assert!(
            rows.update_context_usage(
                SESSION,
                HookContextUsage {
                    source: "codex",
                    confidence: "reported",
                    timestamp,
                    model: None,
                    context_window: None,
                    context_used_tokens: Some(250),
                    context_usage_ratio: Some(0.25),
                    raw_prompt_footprint: Some(250),
                    uncached_prompt_tokens: Some(200),
                    cache_read_tokens: Some(40),
                    cache_creation_tokens: Some(10),
                    output_tokens: Some(24),
                }
            )
            .await?
        );
        let row = rows.get(SESSION).await?.expect("persisted counter row");
        assert!(effects.lock().expect("hook effects").is_empty());
        assert_eq!(
            row.transcript_path.as_deref(),
            Some("/isolated/rollout.jsonl")
        );
        assert_eq!(row.reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(row.summary_path.as_deref(), Some("/isolated/summary.md"));
        assert_eq!(row.summary_markdown.as_deref(), Some("Recorded summary"));
        assert_eq!(row.transcript_processed, Some(false));
        assert_eq!(row.transcript_processing_failure_count, 0);
        assert!(row.transcript_processing_last_error_code.is_none());
        assert_eq!(row.had_edits, Some(true));
        assert_eq!(row.usage_input_tokens, Some(120));
        assert_eq!(row.usage_output_tokens, Some(24));
        assert_eq!(row.usage_cache_creation_tokens, Some(18));
        assert_eq!(row.usage_cache_read_tokens, Some(6));
        assert_eq!(row.model.as_deref(), Some("initial-model"));
        assert_eq!(row.context_window, Some(1000));
        assert_eq!(row.context_used_tokens, Some(250));
        assert_eq!(row.context_usage_ratio, Some(0.25));
        assert_eq!(row.context_usage_source.as_deref(), Some("codex"));
        assert_eq!(row.context_usage_confidence.as_deref(), Some("reported"));
        assert_eq!(row.context_usage_updated_at, Some(timestamp));
        assert_eq!(row.last_prompt_input_tokens, Some(250));
        assert_eq!(row.last_prompt_uncached_input_tokens, Some(200));
        assert_eq!(row.last_prompt_cache_read_tokens, Some(40));
        assert_eq!(row.last_prompt_cache_creation_tokens, Some(10));
        assert_eq!(row.last_completion_output_tokens, Some(24));
        Ok(())
    })
}

const PYTHON_SEED_USAGE: &str = r#"
import json
import os

from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.sessions import SessionManager

db = PostgresHubDatabase(os.environ["DATABASE_URL"])
try:
    db.open()
    manager = SessionManager(db)
    result = manager.update_usage(
        os.environ["SES2_FIXTURE_SESSION"], 90, 20, 2, 1,
        context_window=1000, model="initial-model",
    )
    print(json.dumps(result))
finally:
    db.close()
"#;

async fn move_hook_fixture_to_new_project(pool: &Pool) -> Result<HookMutationScope> {
    let project_id = Uuid::new_v4();
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        tx.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'reassigned-project')",
            &[&project_id],
        )
        .await?;
        tx.execute(
            "UPDATE sessions SET project_id = $2, terminal_context = $3 WHERE id = $1",
            &[&SESSION, &project_id, &json!({"cwd": "/fixture/old"})],
        )
        .await?;
        Ok(())
    })
    .await?;
    Ok(HookMutationScope {
        machine_id: MACHINE,
        project_id,
    })
}

#[test]
fn scoped_backfill_requires_the_current_session_project() -> Result<()> {
    with_session("expired", async |pool| {
        let (sink, effects) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let admitted = HookMutationScope {
            machine_id: MACHINE,
            project_id: PROJECT,
        };
        let current = move_hook_fixture_to_new_project(&pool).await?;
        let incoming = json!({"cwd": "/fixture/new"});
        let context = incoming.as_object();

        assert!(
            rows.backfill_terminal_context_in_scope(SESSION, admitted, context)
                .await?
                .is_none()
        );
        let row = rows.get(SESSION).await?.expect("reassigned session");
        assert_eq!(row.terminal_context, Some(json!({"cwd": "/fixture/old"})));
        assert!(effects.lock().expect("hook effects").is_empty());

        let updated = rows
            .backfill_terminal_context_in_scope(SESSION, current, context)
            .await?
            .and_then(|row| row.terminal_context);
        assert_eq!(updated, Some(incoming));
        assert_session_updated(&effects, SESSION, current.project_id);
        Ok(())
    })
}

#[test]
fn scoped_revival_requires_the_current_session_project() -> Result<()> {
    with_session("expired", async |pool| {
        let (sink, effects) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let admitted = HookMutationScope {
            machine_id: MACHINE,
            project_id: PROJECT,
        };
        let current = move_hook_fixture_to_new_project(&pool).await?;
        let before = variables(&pool, SESSION).await?;

        assert!(
            rows.revive_expired_terminal_session_in_scope(SESSION, admitted)
                .await?
                .is_none()
        );
        let row = rows.get(SESSION).await?.expect("reassigned session");
        assert_eq!(row.status.as_deref(), Some("expired"));
        assert_eq!(variables(&pool, SESSION).await?, before);
        assert!(effects.lock().expect("hook effects").is_empty());

        let status = rows
            .revive_expired_terminal_session_in_scope(SESSION, current)
            .await?
            .and_then(|row| row.status);
        assert_eq!(status.as_deref(), Some("active"));
        assert_eq!(variables(&pool, SESSION).await?, json!({"keep": true}));
        Ok(())
    })
}

#[test]
fn contested_expiry_and_revival_match_storage() -> Result<()> {
    with_session("active", async |pool| {
        let terminal = Uuid::new_v4();
        let stale = Uuid::new_v4();
        pool.transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.execute(
                "UPDATE sessions SET terminal_context = $2 WHERE id = $1",
                &[&SESSION, &json!({"gobby_terminal_id": terminal})],
            ).await?;
            tx.execute(
                "INSERT INTO sessions
                    (id, external_id, machine_id, source, project_id, seq_num, status, updated_at, last_activity)
                 VALUES ($1, 'stale-rollout', $2, 'codex', $3, 10, 'expired',
                         now() - interval '2 days', now() - interval '2 days')",
                &[&stale, &MACHINE, &PROJECT],
            ).await?;
            Ok(())
        }).await?;
        let (sink, effects) = collect_effects();
        let binding = FixtureTerminal::default();
        let rows = HookRows::new(&pool, &sink, Some(&binding), MACHINE);
        let paused = rows
            .update_status(SESSION, "paused")
            .await?
            .expect("paused row");
        assert_eq!(paused.status.as_deref(), Some("paused"));
        assert!(
            rows.mark_session_expired(SESSION, ContestedExpiryCause::ContextReuse)
                .await?
        );
        let expired = rows.get(SESSION).await?.expect("contested row");
        assert_eq!(expired.status.as_deref(), Some("expired"));
        let contested = variables(&pool, SESSION).await?;
        assert_eq!(contested[MARKER]["cause"], "context_reuse");
        assert_eq!(contested["keep"], true);
        assert!(
            rows.update_status_if_non_terminal(SESSION, "active")
                .await?
                .is_none()
        );
        assert_eq!(variables(&pool, SESSION).await?, contested);

        let revived = rows
            .revive_expired_terminal_session(SESSION, Some(&expired))
            .await?
            .expect("revival row");
        assert_eq!(revived.status.as_deref(), Some("active"));
        assert_eq!(revived.id, SESSION);
        assert_eq!(revived.created_at, expired.created_at);
        assert_eq!(revived.transcript_processed, Some(false));
        assert_eq!(variables(&pool, SESSION).await?, json!({"keep": true}));
        let stale = rows
            .revive_expired_terminal_session(stale, None)
            .await?
            .expect("stale row");
        assert_eq!(stale.status.as_deref(), Some("expired"));
        assert_eq!(
            *binding.0.lock().expect("terminal calls"),
            [(terminal.to_string(), SESSION, PROJECT)]
        );
        assert!(rows.update_session_status(SESSION, "idle", true).await?);
        let transitions = effects
            .lock()
            .expect("hook effects")
            .iter()
            .filter_map(|effect| effect.transition.as_ref().map(|item| item.status.clone()))
            .collect::<Vec<_>>();
        assert_eq!(transitions, ["paused", "expired", "active", "idle"]);
        Ok(())
    })
}

#[test]
fn hook_revival_refuses_other_owners_and_revives_before_handoff() -> Result<()> {
    with_session("expired", async |pool| {
        let pid = std::process::id();
        let process = gobby_core::process_identity::process_birth_identity(pid)
            .expect("the running test process has a birth timestamp");
        let terminal = Uuid::new_v4();
        let holder = Uuid::new_v4();
        let context = json!({
            "gobby_terminal_id": terminal,
            "parent_pid": pid,
            "parent_create_time": process.created_at,
        });
        let client = pool.get().await?;
        client
            .execute(
                "UPDATE sessions SET terminal_context = $2 WHERE id = $1",
                &[&SESSION, &context],
            )
            .await?;
        client
            .execute(
                "INSERT INTO sessions
                (id, external_id, machine_id, source, project_id, seq_num,
                 status, session_type, terminal_context, parent_session_id)
             VALUES ($1, 'live-cli-holder', $2, 'codex', $3, 10, 'active', 'terminal', $4, NULL)",
                &[&holder, &MACHINE, &PROJECT, &context],
            )
            .await?;

        let (sink, effects) = collect_effects();
        let binding = FixtureTerminal::default();
        let rows = HookRows::new(&pool, &sink, Some(&binding), MACHINE);
        let refused = rows
            .revive_expired_terminal_session(SESSION, None)
            .await?
            .expect("expired row with a live CLI holder");
        assert_eq!(refused.status.as_deref(), Some("expired"));
        assert!(binding.0.lock().expect("terminal calls").is_empty());
        assert!(effects.lock().expect("hook effects").is_empty());

        client
            .execute("DELETE FROM sessions WHERE id = $1", &[&holder])
            .await?;
        client
            .execute(
                "UPDATE session_variables
             SET variables = jsonb_set(variables, '{fresh_session_retired}', 'true')
             WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        let refused = rows
            .revive_expired_terminal_session(SESSION, None)
            .await?
            .expect("retired row");
        assert_eq!(refused.status.as_deref(), Some("expired"));
        assert!(binding.0.lock().expect("terminal calls").is_empty());
        assert!(effects.lock().expect("hook effects").is_empty());

        client
            .execute(
                "UPDATE session_variables SET variables = variables - 'fresh_session_retired'
             WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        drop(client);
        assert!(
            rows.update_session_status(SESSION, "awaiting_handoff", false)
                .await?
        );
        let row = rows.get(SESSION).await?.expect("revived handoff row");
        assert_eq!(row.status.as_deref(), Some("awaiting_handoff"));
        assert_eq!(variables(&pool, SESSION).await?, json!({"keep": true}));
        assert_eq!(
            *binding.0.lock().expect("terminal calls"),
            [(terminal.to_string(), SESSION, PROJECT)]
        );
        let observed = effects.lock().expect("hook effects");
        assert_eq!(observed.len(), 2);
        for (effect, status) in observed.iter().zip(["active", "awaiting_handoff"]) {
            assert_eq!(effect.session_id, SESSION);
            assert_eq!(effect.project_id, PROJECT);
            assert_eq!(effect.event, "session_updated");
            assert_eq!(
                effect
                    .transition
                    .as_ref()
                    .expect("status transition")
                    .status,
                status
            );
        }
        Ok(())
    })
}

#[derive(Default)]
struct FixtureTerminal(Mutex<Vec<(String, Uuid, Uuid)>>);

impl TerminalBinding for FixtureTerminal {
    fn bind_session<'a>(
        &'a self,
        terminal_id: &'a str,
        session_id: Uuid,
        project_id: Uuid,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.0.lock().expect("terminal calls").push((
                terminal_id.to_owned(),
                session_id,
                project_id,
            ));
        })
    }
}

struct ClearFixture {
    successor: Uuid,
    other_process: Uuid,
    released: Uuid,
    retained: Uuid,
    attempt: Uuid,
}

async fn seed_clear_successor(pool: &Pool) -> Result<ClearFixture> {
    let fixture = ClearFixture {
        successor: Uuid::new_v4(),
        other_process: Uuid::new_v4(),
        released: Uuid::new_v4(),
        retained: Uuid::new_v4(),
        attempt: Uuid::new_v4(),
    };
    let process =
        json!({"tty": "/dev/isolated-tty", "parent_pid": 410, "parent_create_time": 120.5});
    let other = json!({"tty": "/dev/isolated-tty", "parent_pid": 410, "parent_create_time": 140.5});
    let variables = json!({
        "set_handoff_pending": {"attempt_id": fixture.attempt, "clear_session": false},
        "handoff_pull_pending": true,
        "_handoff_turn_end_pending": true,
        "task_claimed": true,
        "active_task_id": fixture.released,
        "claimed_tasks": {
            (fixture.released.to_string()): {"claim_mode": "exclusive"},
            (fixture.retained.to_string()): {"claim_mode": "exclusive"}
        },
        "keep": true
    });
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        tx.execute(
            "UPDATE sessions SET terminal_context = $2, last_activity = now() - interval '1 minute'
             WHERE id = $1",
            &[&SESSION, &process],
        )
        .await?;
        tx.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, terminal_context)
             VALUES ($1, 'newer-other-process', $3, 'codex', $4, 10, 'idle', $5),
                    ($2, 'fresh-successor', $3, 'codex', $4, 11, 'active', $6)",
            &[
                &fixture.other_process, &fixture.successor, &MACHINE, &PROJECT, &other,
                &json!({"tty": "/dev/isolated-tty", "attach_state": "pending", "keep": 7}),
            ],
        )
        .await?;
        tx.execute(
            "UPDATE session_variables SET variables = $2 WHERE session_id = $1",
            &[&SESSION, &variables],
        )
        .await?;
        tx.execute(
            "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
             VALUES ($1, $3, 'released expected owner', 180, $4),
                    ($2, $3, 'retained by task owner', 181, $4)",
            &[&fixture.released, &fixture.retained, &PROJECT, &SESSION],
        )
        .await?;
        Ok(())
    })
    .await?;
    Ok(fixture)
}

struct ClaimOwner<'a> {
    pool: &'a Pool,
    released: Uuid,
    fail: bool,
    calls: Mutex<Vec<(Uuid, Uuid, Value)>>,
}

async fn match_successor_process(pool: &Pool, successor_id: Uuid) -> Result<()> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        tx.execute(
            "UPDATE sessions AS successor SET terminal_context = predecessor.terminal_context
             FROM sessions AS predecessor WHERE successor.id = $1 AND predecessor.id = $2",
            &[&successor_id, &SESSION],
        )
        .await?;
        Ok(())
    })
    .await?;
    Ok(())
}

impl ClearSuccessorClaims for ClaimOwner<'_> {
    fn release_if_owned(
        &self,
        task_id: Uuid,
        predecessor_id: Uuid,
    ) -> BoxFut<'_, Result<bool, DomainError>> {
        Box::pin(async move {
            let observed = self.pool.transaction(None, async |tx| -> Result<_, TransactionError> {
                let row = tx.query_one(
                    "SELECT s.status, v.variables FROM sessions s JOIN session_variables v
                     ON v.session_id = s.id WHERE s.id = $1",
                    &[&predecessor_id],
                ).await?;
                Ok(json!({"status": row.try_get::<_, String>(0)?, "variables": row.try_get::<_, Value>(1)?}))
            }).await.map_err(DomainError::internal)?;
            self.calls
                .lock()
                .expect("claim owner calls")
                .push((task_id, predecessor_id, observed));
            if self.fail {
                return Err(DomainError::new(
                    DomainErrorClass::Internal,
                    "claim owner failure",
                ));
            }
            if task_id != self.released {
                return Ok(false);
            }
            self.pool
                .transaction(None, async |tx| -> Result<_, TransactionError> {
                    let updated = tx
                        .execute(
                            "UPDATE tasks SET claimed_by_session_id = NULL
                     WHERE id = $1 AND claimed_by_session_id = $2 AND closed_at IS NULL",
                            &[&task_id, &predecessor_id],
                        )
                        .await?;
                    Ok(updated == 1)
                })
                .await
                .map_err(DomainError::internal)
        })
    }
}

#[test]
fn terminal_context_and_clear_successor_match_storage() -> Result<()> {
    with_session("active", async |pool| {
        let fixture = seed_clear_successor(&pool).await?;
        let (sink, effects) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let current = rows.get(fixture.successor).await?.expect("fresh row");
        let backfill = json!({"term_program": "fixture-terminal", "keep": null});
        let backfilled = rows
            .backfill_terminal_context(fixture.successor, backfill.as_object(), Some(&current))
            .await?
            .expect("backfilled row");
        assert_session_updated(&effects, fixture.successor, PROJECT);
        let terminal = Uuid::new_v4();
        assert_eq!(
            backfilled.terminal_context.as_ref().expect("context")["keep"],
            7
        );
        let settled = json!({
            "parent_pid": 410, "parent_create_time": 120.5, "gobby_terminal_id": terminal,
            "attach_state": "settled"
        });
        let settled = settled.as_object().expect("context object");
        let won = rows
            .settle_terminal_context(fixture.successor, settled, "attach_state", "pending")
            .await?
            .expect("pending settlement");
        assert_session_updated(&effects, fixture.successor, PROJECT);
        assert_eq!(
            won.terminal_context.expect("settled context")["gobby_terminal_id"],
            terminal.to_string()
        );
        assert!(
            rows.settle_terminal_context(fixture.successor, settled, "attach_state", "pending")
                .await?
                .is_none()
        );
        assert!(effects.lock().expect("hook effects").is_empty());
        let cleared = rows
            .clear_gobby_terminal_id(fixture.successor)
            .await?
            .expect("cleared row");
        assert_session_updated(&effects, fixture.successor, PROJECT);
        let context = cleared.terminal_context.expect("preserved process");
        assert!(context.get("gobby_terminal_id").is_none());
        assert_eq!(context["parent_pid"], 410);
        assert_eq!(context["term_program"], "fixture-terminal");

        let owner = ClaimOwner {
            pool: &pool,
            released: fixture.released,
            fail: false,
            calls: Mutex::default(),
        };
        let ended = bind_native_clear_successor(&pool, fixture.successor, &owner, &sink)
            .await?
            .expect("matching predecessor");
        assert_eq!(ended.id, SESSION);
        assert_eq!(ended.status.as_deref(), Some("expired"));
        let newer = rows.get(fixture.other_process).await?.expect("other CLI");
        assert_eq!(newer.status.as_deref(), Some("idle"));
        assert_eq!(
            rows.get(fixture.successor)
                .await?
                .expect("successor")
                .parent_session_id,
            None
        );
        let after = variables(&pool, SESSION).await?;
        assert_eq!(after["fresh_session_retired"], true);
        assert_eq!(
            after["failed_handoff_attempt"]["attempt_id"],
            fixture.attempt.to_string()
        );
        assert!(after.get("handoff_pull_pending").is_none());
        assert!(after.get("_handoff_turn_end_pending").is_none());
        assert!(
            after["claimed_tasks"]
                .get(fixture.released.to_string())
                .is_none()
        );
        assert!(
            after["claimed_tasks"]
                .get(fixture.retained.to_string())
                .is_some()
        );
        assert_eq!(after["active_task_id"], Value::Null);
        {
            let calls = owner.calls.lock().expect("claim owner calls");
            assert_eq!(calls.len(), 2);
            for (_, owner_id, seen) in calls.iter() {
                assert_eq!(*owner_id, SESSION);
                assert_eq!(seen["status"], "expired");
                assert_eq!(seen["variables"]["fresh_session_retired"], true);
                assert!(seen["variables"].get("set_handoff_pending").is_none());
            }
        }
        assert!(
            bind_native_clear_successor(&pool, fixture.successor, &owner, &sink)
                .await?
                .is_some()
        );
        let transitions = effects
            .lock()
            .expect("hook effects")
            .iter()
            .filter_map(|effect| effect.transition.as_ref())
            .filter(|effect| effect.session_id == SESSION && effect.status == "expired")
            .count();
        assert_eq!(transitions, 2);
        Ok(())
    })
}

#[test]
fn failed_clear_successor_claim_release_preserves_prior_commits_and_claim_variables() -> Result<()>
{
    with_session("awaiting_handoff", async |pool| {
        let fixture = seed_clear_successor(&pool).await?;
        let (sink, _) = collect_effects();
        match_successor_process(&pool, fixture.successor).await?;
        let owner = ClaimOwner {
            pool: &pool,
            released: fixture.released,
            fail: true,
            calls: Mutex::default(),
        };
        let error = bind_native_clear_successor(&pool, fixture.successor, &owner, &sink)
            .await
            .expect_err("upstream claim release failed");
        assert_eq!(error.message(), "claim owner failure");
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let predecessor = rows.get(SESSION).await?.expect("predecessor");
        assert_eq!(predecessor.status.as_deref(), Some("expired"));
        let after = variables(&pool, SESSION).await?;
        assert_eq!(after["fresh_session_retired"], true);
        assert!(after.get("set_handoff_pending").is_none());
        assert!(
            after["claimed_tasks"]
                .get(fixture.released.to_string())
                .is_some()
        );
        assert!(
            after["claimed_tasks"]
                .get(fixture.retained.to_string())
                .is_some()
        );
        assert_eq!(after["active_task_id"], fixture.released.to_string());
        assert_eq!(owner.calls.lock().expect("claim owner calls").len(), 1);
        Ok(())
    })
}

#[test]
fn clear_successor_respects_the_storage_candidate_bound() -> Result<()> {
    with_session("active", async |pool| {
        let fixture = seed_clear_successor(&pool).await?;
        match_successor_process(&pool, fixture.successor).await?;
        pool.transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                       status, terminal_context, created_at, last_activity)
                 SELECT gen_random_uuid(), 'other-cli-' || n, successor.machine_id, successor.source,
                        successor.project_id, n + 20, 'idle', other.terminal_context,
                        successor.created_at, successor.last_activity
                 FROM sessions AS successor, sessions AS other, generate_series(1, 249) AS n
                 WHERE successor.id = $1 AND other.id = $2",
                &[&fixture.successor, &fixture.other_process],
            ).await?;
            Ok(())
        }).await?;
        let (sink, effects) = collect_effects();
        let owner = ClaimOwner {
            pool: &pool,
            released: fixture.released,
            fail: false,
            calls: Mutex::default(),
        };
        assert!(
            bind_native_clear_successor(&pool, fixture.successor, &owner, &sink)
                .await?
                .is_none()
        );
        assert!(owner.calls.lock().expect("claim owner calls").is_empty());
        assert!(effects.lock().expect("hook effects").is_empty());
        let pending = variables(&pool, SESSION).await?;
        assert!(pending.get("fresh_session_retired").is_none());
        assert_eq!(
            pending["set_handoff_pending"]["attempt_id"],
            fixture.attempt.to_string()
        );
        Ok(())
    })
}

#[test]
fn current_run_lineage_reflects_owner_row() -> Result<()> {
    with_session("active", async |pool| {
        let run = Uuid::new_v4();
        let child = Uuid::new_v4();
        let successor = Uuid::new_v4();
        let other_project = Uuid::new_v4();
        let client = pool.get().await?;
        client.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, parent_session_id)
             VALUES ($1, 'run-child', $3, 'codex', $4, 10, 'active', $5),
                    ($2, 'run-successor', $3, 'codex', $4, 11, 'active', $5)",
            &[&child, &successor, &MACHINE, &PROJECT, &SESSION],
        ).await?;
        client.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, prompt)
             VALUES ($1, $2, $3, $4, 'codex', 'Fixture run')",
            &[&run, &MACHINE, &SESSION, &child],
        ).await?;
        client
            .execute(
                "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
                &[&run, &child],
            )
            .await?;

        assert_eq!(
            current_run_session_id(&pool, None, SESSION, PROJECT).await?,
            SESSION
        );
        assert_eq!(
            current_run_session_id(&pool, Some(Uuid::new_v4()), SESSION, PROJECT).await?,
            SESSION
        );
        assert_eq!(
            current_run_session_id(&pool, Some(run), SESSION, other_project).await?,
            SESSION
        );
        assert_eq!(
            current_run_session_id(&pool, Some(run), SESSION, PROJECT).await?,
            child
        );

        client
            .execute(
                "UPDATE agent_runs SET child_session_id = $2, status = 'running' WHERE id = $1",
                &[&run, &successor],
            )
            .await?;
        assert_eq!(
            current_run_session_id(&pool, Some(run), SESSION, PROJECT).await?,
            SESSION
        );
        client
            .execute(
                "UPDATE sessions SET agent_run_id = NULL WHERE id = $1",
                &[&child],
            )
            .await?;
        client
            .execute(
                "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
                &[&run, &successor],
            )
            .await?;
        assert_eq!(
            current_run_session_id(&pool, Some(run), SESSION, PROJECT).await?,
            successor
        );

        client
            .execute(
                "UPDATE agent_runs SET status = 'success' WHERE id = $1",
                &[&run],
            )
            .await?;
        assert_eq!(
            current_run_session_id(&pool, Some(run), SESSION, PROJECT).await?,
            SESSION
        );
        Ok(())
    })
}

#[test]
fn current_run_lineage_propagates_database_failure() -> Result<()> {
    with_fixture("active", async |pool, database_url| {
        let database_url = database_url.to_owned();
        tokio::task::spawn_blocking(move || -> Result<()> {
            connect_readwrite_without_grant(&database_url)?
                .batch_execute("ALTER TABLE agent_runs RENAME TO fixture_missing_agent_runs")?;
            Ok(())
        })
        .await??;

        assert_eq!(
            current_run_session_id(&pool, None, SESSION, PROJECT).await?,
            SESSION
        );
        let error = current_run_session_id(&pool, Some(Uuid::new_v4()), SESSION, PROJECT)
            .await
            .expect_err("a failed lookup must propagate an error");
        assert!(
            matches!(&error, TransactionError::Server(source) if source.code() == Some(&SqlState::UNDEFINED_TABLE)),
            "expected the database's undefined-table error, got {error:?}"
        );
        Ok(())
    })
}

/// Python's `register_session` passes an explicit machine through `require_local_machine_id`
/// before it writes anything (src/gobby/storage/sessions/_manager.py, workspace_machine_scope.py).
#[test]
fn hook_registration_refuses_a_foreign_machine() -> Result<()> {
    with_session("active", async |pool| {
        let (sink, effects) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        let registration = |external_id, machine_id| HookRegistration {
            external_id,
            source: "codex",
            project_id: Some(PROJECT),
            machine_id,
            parent: RegistrationParent::Infer,
            transcript_path: None,
            git_branch: None,
            project_path: None,
            terminal_context: None,
            workflow_name: None,
            agent_depth: 0,
            sandbox_enabled: None,
        };
        let lookup = |external_id| HookExternalSession {
            external_id,
            source: "codex",
            project_id: Some(PROJECT),
            session_type: Some("terminal"),
        };

        let foreign = Uuid::new_v4();
        let error = rows
            .register_session(registration("foreign-hook", Some(foreign)))
            .await
            .expect_err("a claim to another machine is refused");
        assert_eq!(error.class(), DomainErrorClass::Conflict);
        assert_eq!(
            error.message(),
            format!(
                "Session foreign-hook belongs to machine {foreign}, not current machine {MACHINE}"
            )
        );
        let written: i64 = pool
            .get()
            .await?
            .query_one(
                "SELECT count(*) FROM sessions WHERE external_id = 'foreign-hook'",
                &[],
            )
            .await?
            .try_get(0)?;
        assert_eq!(written, 0);
        assert!(effects.lock().expect("hook effects").is_empty());
        assert_eq!(rows.get_session_id(lookup("foreign-hook")).await?, None);

        for (external_id, machine_id) in [("local-hook", Some(MACHINE)), ("implicit-hook", None)] {
            let id = rows
                .register_session(registration(external_id, machine_id))
                .await?
                .expect("a local registration");
            assert_eq!(rows.get(id).await?.expect("hook row").machine_id, MACHINE);
            assert_eq!(rows.get_session_id(lookup(external_id)).await?, Some(id));
        }
        Ok(())
    })
}

/// Python's recovery after a failed registration returns any same-identity row
/// (src/gobby/storage/sessions/_manager.py:145-199), while its `register` refuses one another
/// machine owns (_crud.py:120-136). Native recovery applies the owner rule too, an accepted
/// difference.
#[test]
fn hook_registration_recovery_refuses_a_row_another_machine_owns() -> Result<()> {
    with_session("active", async |pool| {
        let (sink, effects) = collect_effects();
        // An unregistered local machine makes registration fail before its owner check, so
        // the call reaches recovery, which finds the fixture row owned by `MACHINE`.
        let local = Uuid::new_v4();
        let rows = HookRows::new(&pool, &sink, None, local);
        let error = rows
            .register_session(HookRegistration {
                external_id: "fixture-session",
                source: "codex",
                project_id: Some(PROJECT),
                machine_id: None,
                parent: RegistrationParent::Infer,
                transcript_path: None,
                git_branch: None,
                project_path: None,
                terminal_context: None,
                workflow_name: None,
                agent_depth: 0,
                sandbox_enabled: None,
            })
            .await
            .expect_err("a recovered row owned by another machine is refused");
        assert_eq!(error.class(), DomainErrorClass::Conflict);
        assert_eq!(
            error.message(),
            format!("Session {SESSION} belongs to machine {MACHINE}, not current machine {local}")
        );
        let lookup = HookExternalSession {
            external_id: "fixture-session",
            source: "codex",
            project_id: Some(PROJECT),
            session_type: Some("terminal"),
        };
        assert_eq!(rows.get_session_id(lookup).await?, None);
        assert!(effects.lock().expect("hook effects").is_empty());
        let owner = rows.get(SESSION).await?.expect("fixture row");
        assert_eq!(owner.machine_id, MACHINE);
        Ok(())
    })
}

/// Adds a terminal `fixture-session` row in a project of its own, updated `seconds` from now.
async fn add_collision(pool: &Pool, id: Uuid, machine: Uuid, seconds: f64) -> Result<()> {
    let project = Uuid::new_v4();
    let name = project.to_string();
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        tx.execute(
            "INSERT INTO machines (id, owner_user_id)
             SELECT $1::uuid, owner_user_id FROM machines WHERE id = $2
             ON CONFLICT (id) DO NOTHING",
            &[&machine, &MACHINE],
        )
        .await?;
        tx.execute(
            "INSERT INTO projects (id, name) VALUES ($1, $2)",
            &[&project, &name],
        )
        .await?;
        tx.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                                   session_type, updated_at)
             VALUES ($1, 'fixture-session', $2, 'codex', $3, 'active', 'terminal',
                     now() + make_interval(secs => $4))",
            &[&id, &machine, &project, &seconds],
        )
        .await?;
        Ok(())
    })
    .await?;
    Ok(())
}

async fn found_across_projects(pool: &Pool, machine: Uuid) -> Result<Option<Uuid>> {
    let (sink, _) = collect_effects();
    Ok(HookRows::new(pool, &sink, None, MACHINE)
        .find_by_external_id_any_project("fixture-session", "codex", Some("terminal"), machine)
        .await?
        .map(|row| row.id))
}

/// RED: the newer row of another machine hides the caller's own.
#[test]
fn cross_project_lookup_prefers_the_callers_machine_over_a_newer_row() -> Result<()> {
    with_session("active", async |pool| {
        add_collision(&pool, Uuid::new_v4(), Uuid::new_v4(), 60.0).await?;
        assert_eq!(found_across_projects(&pool, MACHINE).await?, Some(SESSION));
        Ok(())
    })
}

/// Control: the machine is a preference, so another machine's only row is still returned.
#[test]
fn cross_project_lookup_returns_another_machines_only_row() -> Result<()> {
    with_session("active", async |pool| {
        assert_eq!(
            found_across_projects(&pool, Uuid::new_v4()).await?,
            Some(SESSION)
        );
        Ok(())
    })
}

/// Control: between two rows of the caller's machine, the most recently updated wins.
#[test]
fn cross_project_lookup_takes_the_newest_row_of_the_callers_machine() -> Result<()> {
    with_session("active", async |pool| {
        let newer = Uuid::new_v4();
        add_collision(&pool, newer, MACHINE, 60.0).await?;
        assert_eq!(found_across_projects(&pool, MACHINE).await?, Some(newer));
        Ok(())
    })
}

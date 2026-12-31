//! What the hook door takes from the native communications owner when serve binds one, and that
//! nothing changes while none is bound.

use gobby_core::comms_mirror_read::{CommsMirrorRead, Unbound};

use super::*;
use crate::front_door::hook_execution::lanes::fixture_handles;
use crate::hold_open_interactions::question_tests::AttachedChat;
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::serve::admin_ports::tests::built;

/// The lanes read a session's Telegram attachment through the bound owner. What a stop does with
/// that read is proven over the real owner in the stop lane's `mirror_targets` rows.
#[tokio::test]
async fn the_lanes_take_the_bound_mirror_read() -> Result<()> {
    let home = tempfile::tempdir()?;
    fs::write(
        home.path().join("machine_id"),
        Uuid::from_u128(1).to_string(),
    )?;
    for bound in [false, true] {
        let inputs = test_inputs(home.path());
        let mut served = Extensions::default();
        let handles = fixture_handles(
            Arc::clone(&inputs.pool),
            FamilyContext::unconfigured().publisher(),
        );
        served.insert_shared(handles.worker_ops);
        served.insert_shared(handles.activity);
        served.insert_shared(handles.transcripts);
        served.insert_shared(handles.tools);
        served.insert_shared(handles.status);
        served.insert(handles.broker);
        served.insert(built(RunnerMode::Rust, home.path()).context("the lifecycle ports")?);
        let read: Arc<dyn CommsMirrorRead> = Arc::new(Unbound);
        if bound {
            served.insert(Arc::clone(&read));
        }
        let ctx = FamilyContext::new(serve_parts(home.path(), &inputs.pool, served));
        let parts = serve_parts(home.path(), &inputs.pool, Extensions::default());

        let lanes = lane_handles(&ctx, &parts, &inputs).context("every handle is served")?;
        match lanes.comms_mirror_read {
            Some(taken) => ensure!(bound && Arc::ptr_eq(&taken, &read)),
            None => ensure!(!bound, "the bound mirror read did not reach the lanes"),
        }
    }
    Ok(())
}

/// A terminal's question goes to the bound Telegram owner and its answer returns to the hook.
/// With none bound no question is sent and the terminal keeps its prompt. That a press for
/// another session answers nothing is `test_wrong_session_cannot_answer` in gcomms.
#[test]
fn a_terminal_question_is_asked_only_through_a_bound_owner() -> Result<()> {
    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;
        let (machine, user, project) = (Uuid::from_u128(1), Uuid::new_v4(), Uuid::from_u128(2));
        pool.transaction::<_, TransactionError, _>(None, async |tx| {
            tx.execute(
                "INSERT INTO deployment_runtime
                        (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')",
                &[&DEPLOYMENT],
            )
            .await?;
            tx.execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1, 'comms-handles@example.test', 'Fixture', 'unused')",
                &[&user],
            )
            .await?;
            tx.execute(
                "INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, 'test', $2)",
                &[&machine, &user],
            )
            .await?;
            tx.execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'comms-handles')",
                &[&project],
            )
            .await?;
            tx.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                        seq_num, session_type)
                 VALUES ($1, 'comms-handles', $2, 'claude', $3, 'active', 1, 'terminal')",
                &[&AttachedChat::SESSION, &machine, &project],
            )
            .await?;
            Ok(())
        })
        .await?;
        pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));

        for bound in [false, true] {
            let chat = AttachedChat::new();
            let mut served = Extensions::default();
            if bound {
                served.insert_shared(Arc::clone(&chat.controller));
            }
            let lookup: Arc<dyn ConversationLookup> = Arc::new(ChatRuntime::default());
            let (ctx, mut parts, registry) =
                hold_parts_with(home.path(), &pool, Some(lookup), served);
            let lane = interactions_with(&ctx, &mut parts, true)
                .await
                .context("an active cut binds the lane")?;
            let registrations = registry.freeze();
            let [start] = registrations.as_slice() else {
                anyhow::bail!("the start is the one registered step");
            };
            start
                .step
                .run(&ctx, start_input())
                .await
                .map_err(|error| anyhow::anyhow!("the start failed: {error:?}"))?;

            let (sent, answer) = chat.ask(lane.as_ref(), &pool).await?;
            ensure!(sent == usize::from(bound), "{sent} sent, bound: {bound}");
            let answers = answer.map(|answer| {
                answer["hookSpecificOutput"]["decision"]["updatedInput"]["answers"].clone()
            });
            ensure!(answers == bound.then(|| json!({"Which path?": "Right"})));
            ensure!(lane.pending_count(AttachedChat::SESSION).await? == 0);
        }
        Ok(())
    })
}

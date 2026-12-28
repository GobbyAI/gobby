//! B2 rows for an admitted run's completion: the end flushes the transcript before the run is
//! decided, and unregisters the session from the processor after settlement. The unregister
//! assertions alone would pass on the unbound services, so each row also checks the flush.
//! The door admits the run from its event, so each row ends the session through the door.

use gobby_ingress::adapter_execution::{AdapterExecution, AdapterExecutionError};

use super::super::{Worker, live_message};
use super::sweep::{Deliveries, hook_delivery};
use super::*;
use crate::front_door::hook_execution::lanes::LaneHandles;

/// Registers the session and appends one answer that no pass has read.
async fn unpolled_answer(
    fixture: &Fixture,
    worker: &Worker,
) -> anyhow::Result<(Arc<Processor>, LaneHandles)> {
    fixture
        .sql(&format!(
            "UPDATE agent_runs SET provider = 'claude' WHERE id = '{RUN}'"
        ))
        .await?;
    let handles = handles(Arc::clone(&fixture.pool), &fixture.homes);
    let processor = processor_with(&handles, worker.ops.clone()).context("the processor")?;
    live_message(&processor, &fixture.homes).await?;
    anyhow::ensure!(
        last_answer(fixture).await?.is_null(),
        "a pass already read the answer"
    );
    Ok((processor, handles))
}

async fn last_answer(fixture: &Fixture) -> anyhow::Result<Value> {
    fixture
        .json(
            "SELECT to_jsonb(last_assistant_content) FROM sessions WHERE id = $1",
            SESSION,
        )
        .await
}

async fn run_row(fixture: &Fixture) -> anyhow::Result<Value> {
    fixture
        .json(
            "SELECT jsonb_build_object('status', status, 'result', result, 'turns', turns_used)
             FROM agent_runs WHERE id = $1",
            RUN,
        )
        .await
}

/// Also static E3: the one row that completes an admitted run through the handler.
#[test]
fn an_ended_run_completes_with_its_last_unpolled_answer() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.seed_run().await?;
        let worker = worker(None)?;
        let (processor, handles) = unpolled_answer(&fixture, &worker).await?;
        let deliveries = Arc::new(Deliveries::default());
        let (door, delivery) =
            hook_delivery(&fixture, handles, Some(Arc::clone(&processor)), &deliveries)?;
        door.execute(delivery).await?;
        let row = run_row(&fixture).await?;
        assert_eq!(row["status"], "success");
        assert_eq!(
            row["result"], "After registration",
            "the flush stored the last answer before the run was decided"
        );
        assert_eq!(deliveries.runs(), [uuid(RUN)]);
        assert_eq!(processor.state(uuid(SESSION)), None);
        Ok(())
    })
}

/// A corrupt snapshot defers settlement. A fresh End settles after the snapshot is repaired.
#[test]
fn an_undecided_run_stays_open_until_the_end_can_be_retried() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.seed_run().await?;
        fixture
            .sql(&format!(
                "INSERT INTO agent_step_instances
                     (id, session_id, agent_name, current_step, snapshot_json)
                 VALUES (gen_random_uuid(), '{SESSION}', 'end-lane-fixture', 'polish',
                     '{{\"steps\": 7}}'::jsonb)"
            ))
            .await?;
        let worker = worker(None)?;
        let (processor, handles) = unpolled_answer(&fixture, &worker).await?;
        let deliveries = Arc::new(Deliveries::default());
        let (door, delivery) = hook_delivery(
            &fixture,
            handles.clone(),
            Some(Arc::clone(&processor)),
            &deliveries,
        )?;
        match door.execute(delivery).await {
            Err(AdapterExecutionError::Unavailable { message }) => assert_eq!(
                message,
                "seam unavailable: the session-end lane could not decide how the run ended"
            ),
            other => anyhow::bail!("expected the undecided end to be refused, got {other:?}"),
        }
        assert_eq!(run_row(&fixture).await?["status"], "running");
        assert!(deliveries.runs().is_empty());
        assert_eq!(
            last_answer(&fixture).await?,
            "After registration",
            "the flush ran first"
        );
        assert!(processor.state(uuid(SESSION)).is_some());

        fixture
            .sql(&format!(
                r#"UPDATE agent_step_instances
                   SET snapshot_json = '{{"steps": [{{"name": "polish"}}], "exit_condition": "vars.finished"}}'::jsonb
                   WHERE session_id = '{SESSION}'"#
            ))
            .await?;
        fixture.seed_variables(json!({"finished": true})).await?;
        let (door, retry) =
            hook_delivery(&fixture, handles, Some(Arc::clone(&processor)), &deliveries)?;
        door.execute(retry).await?;
        let row = run_row(&fixture).await?;
        assert_eq!(row["status"], "success");
        assert_eq!(row["result"], "After registration");
        assert_eq!(deliveries.runs(), [uuid(RUN)]);
        assert_eq!(processor.state(uuid(SESSION)), None);
        Ok(())
    })
}

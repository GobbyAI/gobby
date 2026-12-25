//! B2 rows for an admitted run's completion: the end flushes the transcript before the run is
//! decided, and unregisters the session from the processor however the decision goes. The
//! unregister asserts alone would pass on the unbound services, so each row also reads the flush.
//! The door admits the run from its event, so each row ends the session through the door.

use gobby_ingress::adapter_execution::AdapterExecution;
use uuid::Uuid;

use super::super::live_message;
use super::sweep::{Deliveries, hook_delivery};
use super::*;

/// Registers the session, appends one answer that no pass has read, and ends the managed run's
/// session through the door. Returns the processor and the runs the door handed off.
async fn end_with_unpolled_answer(
    fixture: &Fixture,
) -> anyhow::Result<(Arc<Processor>, Vec<Uuid>)> {
    fixture
        .sql(&format!(
            "UPDATE agent_runs SET provider = 'claude' WHERE id = '{RUN}'"
        ))
        .await?;
    let worker = worker(None)?;
    let handles = handles(Arc::clone(&fixture.pool), &fixture.homes);
    let processor = processor_with(&handles, worker.ops.clone()).context("the processor")?;
    live_message(&processor, &fixture.homes).await?;
    anyhow::ensure!(
        last_answer(fixture).await?.is_null(),
        "a pass already read the answer"
    );
    let deliveries = Arc::new(Deliveries::default());
    let (door, delivery) =
        hook_delivery(fixture, handles, Some(Arc::clone(&processor)), &deliveries)?;
    door.execute(delivery)
        .await
        .map_err(|error| anyhow::anyhow!("the managed end was refused: {error:?}"))?;
    Ok((processor, deliveries.runs()))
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
        let (processor, handed_off) = end_with_unpolled_answer(&fixture).await?;
        let row = run_row(&fixture).await?;
        assert_eq!(row["status"], "success");
        assert_eq!(
            row["result"], "After registration",
            "the flush stored the last answer before the run was decided"
        );
        assert_eq!(handed_off, [uuid(RUN)]);
        assert_eq!(processor.state(uuid(SESSION)), None);
        Ok(())
    })
}

/// A corrupt step snapshot leaves the run open. The flush still stored the answer, and the
/// processor still forgets the session.
#[test]
fn an_undecided_run_stays_open_and_its_session_is_unregistered() -> anyhow::Result<()> {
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
        let (processor, handed_off) = end_with_unpolled_answer(&fixture).await?;
        assert_eq!(run_row(&fixture).await?["status"], "running");
        assert_eq!(handed_off, Vec::<Uuid>::new());
        assert_eq!(
            last_answer(&fixture).await?,
            "After registration",
            "the flush ran first"
        );
        assert_eq!(processor.state(uuid(SESSION)), None);
        Ok(())
    })
}

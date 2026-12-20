//! B2 rows for an admitted run's completion: the end flushes the transcript before the run is
//! decided, and unregisters the session from the processor however the decision goes. The
//! unregister asserts alone would pass on the unbound services, so each row also reads the flush.

use super::super::live_message;
use super::*;

/// Registers the session and appends one answer that no pass has read.
async fn unpolled_answer(fixture: &Fixture, processor: &Processor) -> anyhow::Result<()> {
    live_message(processor, &fixture.homes).await?;
    let stored = fixture
        .json(
            "SELECT to_jsonb(last_assistant_content) FROM sessions WHERE id = $1",
            SESSION,
        )
        .await?;
    anyhow::ensure!(stored.is_null(), "a pass already read the answer");
    Ok(())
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
#[ignore = "Flip A activation gate (#26900): the door admits no run yet"]
fn an_ended_run_completes_with_its_last_unpolled_answer() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.seed_run().await?;
        let worker = worker(None)?;
        let handles = handles(Arc::clone(&fixture.pool), &fixture.homes);
        let processor = processor_with(&handles, worker.ops.clone()).context("the processor")?;
        unpolled_answer(&fixture, &processor).await?;
        fixture
            .end_admitted(
                Ended {
                    spawned: true,
                    ..Ended::new("exit")
                },
                &processor,
            )
            .await?;
        let row = run_row(&fixture).await?;
        assert_eq!(row["status"], "success");
        assert_eq!(
            row["result"], "After registration",
            "the flush stored the last answer before the run was decided"
        );
        assert_eq!(processor.state(uuid(SESSION)), None);
        Ok(())
    })
}

/// A corrupt step snapshot leaves the run open. The flush still stored the answer, and the
/// processor still forgets the session.
#[test]
#[ignore = "Flip A activation gate (#26900): the door admits no run yet"]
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
        let worker = worker(None)?;
        let handles = handles(Arc::clone(&fixture.pool), &fixture.homes);
        let processor = processor_with(&handles, worker.ops.clone()).context("the processor")?;
        unpolled_answer(&fixture, &processor).await?;
        fixture
            .end_admitted(
                Ended {
                    spawned: true,
                    ..Ended::new("exit")
                },
                &processor,
            )
            .await?;
        assert_eq!(run_row(&fixture).await?["status"], "running");
        let stored = fixture
            .json(
                "SELECT to_jsonb(last_assistant_content) FROM sessions WHERE id = $1",
                SESSION,
            )
            .await?;
        assert_eq!(stored, "After registration", "the flush ran first");
        assert_eq!(processor.state(uuid(SESSION)), None);
        Ok(())
    })
}

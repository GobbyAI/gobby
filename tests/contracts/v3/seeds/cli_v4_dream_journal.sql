CREATE OR REPLACE VIEW cli_v4_dream_journal AS
SELECT snapshot.run_id, snapshot.memory_id, snapshot.action, snapshot.applied,
       dream.status, dream.dry_run
FROM memory_dream_snapshots AS snapshot
JOIN memory_dream_runs AS dream ON dream.id = snapshot.run_id;

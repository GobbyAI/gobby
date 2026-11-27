-- Waits until the daemon's deferred startup has passed its cron scheduler phase, which follows
-- the session lifecycle start and with it the knowledge-graph queue's first pass. A case's
-- seeds can leave a memory pending while no rebuild runs: a created memory is marked pending
-- by its reconciliation, and a memory whose extraction page fails stays pending after the
-- rebuild ends and the background graph job resumes. A queue pass would extract such a memory
-- against the case's pinned pages. Waiting here starts each case's seeds after the daemon's
-- startup moment, in which the first pass runs; the next pass comes a queue interval (30
-- minutes by default) later. The memory dream system job is written in the cron scheduler
-- phase.
DO $$
BEGIN
  FOR attempt IN 1..1200 LOOP
    IF EXISTS (
      SELECT 1 FROM cron_jobs
      WHERE is_system AND name = 'gobby:memory-dream'
    ) THEN
      RETURN;
    END IF;
    PERFORM pg_sleep(0.05);
  END LOOP;
  RAISE EXCEPTION 'the daemon never reached its cron scheduler phase';
END
$$;

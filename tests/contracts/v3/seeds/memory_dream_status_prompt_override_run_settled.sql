-- Settle predicate: true once the case's dream run is terminal and its finally step has
-- written the project's daily report (or recorded why it could not), which lands after
-- the terminal status.
SELECT EXISTS (SELECT 1 FROM memory_dream_runs
    WHERE id = '0d2c524f-9877-577e-80f2-7a6926524664' AND status NOT IN ('running', 'started')
    AND (summary ->> 'report_path' IS NOT NULL
        OR summary ->> 'summary_file_error' IS NOT NULL));

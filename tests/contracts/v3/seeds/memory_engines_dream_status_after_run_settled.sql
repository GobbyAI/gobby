-- Settle predicate: true once the case's dream run is terminal and its finally step has
-- written the project's daily report (or recorded why it could not), which lands after
-- the terminal status.
SELECT EXISTS (SELECT 1 FROM memory_dream_runs
    WHERE id = 'a1e00000-0000-4000-8000-000000000500' AND status NOT IN ('running', 'started')
    AND (summary ->> 'report_path' IS NOT NULL
        OR summary ->> 'summary_file_error' IS NOT NULL));

-- Settle predicate: true once the case's dream run is terminal and its finally step has
-- written the project's daily report (or recorded why it could not), which lands after
-- the terminal status.
SELECT EXISTS (SELECT 1 FROM memory_dream_runs
    WHERE id = 'e9c61a83-9c77-516b-9614-30fdece0c0f4' AND status NOT IN ('running', 'started')
    AND (summary ->> 'report_path' IS NOT NULL
        OR summary ->> 'summary_file_error' IS NOT NULL));

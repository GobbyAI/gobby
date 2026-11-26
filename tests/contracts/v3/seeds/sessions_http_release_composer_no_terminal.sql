-- One local session with no terminal row, its composer released.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '3f193d76-7adf-51db-81c5-6dfa2257ed20', 'sessions_http_release_composer_no_terminal/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'd47cf4cf-1eaa-5256-a9bc-d00f88753b9c', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

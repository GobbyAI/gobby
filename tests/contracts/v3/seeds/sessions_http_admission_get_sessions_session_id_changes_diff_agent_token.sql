-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '697730e6-3ad3-5335-81d6-fde9f0899f76';
-- A session over a checkout with one modified file, diffed.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '6faa3ba3-a6d2-51ec-af76-4a55e9a599cf', 'sessions_http_admission_get_sessions_session_id_changes_diff_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'b6a7ce2a-5679-5e99-88b5-14ac68ff7685', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

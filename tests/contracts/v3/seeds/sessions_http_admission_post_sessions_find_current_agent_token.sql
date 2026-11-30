-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'dfe7ea41-4b13-5b87-ba62-8f3e7896f30d';
-- One local session found by its external id, source and project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '49cc8b39-6daa-57c3-a8d1-e1be88b94939', 'sessions_http_admission_post_sessions_find_current_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '437c30e3-e883-5bcc-bc88-081650908529', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

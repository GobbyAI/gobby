-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'c392642b-075d-59b7-b6b8-5c3a8ebe353d';
-- One active local session paused.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'b6ce4d3d-7cbc-50b8-b921-511ded43a8af', 'sessions_http_admission_post_sessions_update_status_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '7ca2cf55-1318-5cd8-9349-dbb4b4861657', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

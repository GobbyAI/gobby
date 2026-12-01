-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'e15ed15a-1374-5d9b-b248-eb0b523fa52c';
-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'ee63a88b-04ff-5b11-a8b5-1dbbe0a90e19', 'sessions_http_admission_post_sessions_session_id_acp_delete_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '728b5e12-040e-5475-8970-57bcccfa2ed5', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

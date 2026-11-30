-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'e693eb6b-3bef-5bf9-b518-16f536b15d4c';
-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'cee52d0f-c2a4-5b0f-ba34-54d72c1aa4a2', 'sessions_http_admission_post_sessions_session_id_acp_close_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'eb95e04a-86be-561b-8804-3fe0f7962792', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

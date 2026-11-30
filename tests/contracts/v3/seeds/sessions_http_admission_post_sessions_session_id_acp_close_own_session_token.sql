-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '8fc4762f-2603-5da7-9ee4-b06d817a6909';
-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'a675f6ba-250c-5f83-9b7f-e436d898ca8d', 'sessions_http_admission_post_sessions_session_id_acp_close_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '8fb7eb79-2424-5133-aaee-f977b92d7d7f', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

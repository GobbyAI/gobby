-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '8514d84b-ec3b-5491-b274-468ad41bff29';
-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '3c0c86b3-40c7-5693-985f-8c70f8f04c55', 'sessions_http_admission_post_sessions_session_id_acp_delete_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '7e81b56f-ef1f-5222-9282-bf38b97c8208', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

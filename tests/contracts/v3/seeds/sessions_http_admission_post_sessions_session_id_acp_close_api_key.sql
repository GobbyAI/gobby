-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '3a2e32a1-6f4b-5cae-8949-4b1f7252fea4', 'sessions_http_admission_post_sessions_session_id_acp_close_api_key/subject', '21000000-0000-4000-8000-000000000002', 'claude', '00e67da4-6671-5688-9f28-b75a0a5f0c41', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

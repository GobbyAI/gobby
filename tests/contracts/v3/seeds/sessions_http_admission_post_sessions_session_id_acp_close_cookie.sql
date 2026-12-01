-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'bb1c7750-7c45-5c68-8bf6-b04f616d2789', 'sessions_http_admission_post_sessions_session_id_acp_close_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'df1961e8-c94d-5904-a2a0-2d2e2bd59af8', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

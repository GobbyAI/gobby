-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '8c0eeb5a-875c-5089-b301-a4531ad2065e', 'sessions_http_admission_post_sessions_session_id_acp_delete_break_glass_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '8f1dfedb-ed6a-5fce-9664-10abddc9f321', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

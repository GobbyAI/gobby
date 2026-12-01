-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '2e8b806e-e5fc-5a2f-8932-2e33e7976b0c', 'sessions_http_admission_post_sessions_session_id_acp_delete_api_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'ff0ef81b-3ede-5ca8-9c7c-fb0b7d930bd3', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '1ab645af-2e21-5e98-ade9-08391114afc2', 'sessions_http_admission_post_sessions_session_id_acp_close_api_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '0c09c64c-47e0-5c8c-b242-560793c96242', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'cab6210f-a0d3-5bbf-9f85-42c03bf469f2', 'sessions_http_admission_post_sessions_session_id_acp_delete_machine_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '1d3b45c0-e792-5bf3-b686-199621327266', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

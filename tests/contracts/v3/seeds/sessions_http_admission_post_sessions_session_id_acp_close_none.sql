-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'cfc25a19-5465-5a00-9e2c-a599657f8f2f', 'sessions_http_admission_post_sessions_session_id_acp_close_none/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'a0bea5fa-94de-5c75-83b9-c2bb35fb601d', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

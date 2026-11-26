-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'd2389460-f8a2-51d1-af9a-037233e380cf', 'sessions_http_admission_post_sessions_session_id_acp_close_machine_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'adaf259a-07a2-5df6-b767-6f5849595477', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

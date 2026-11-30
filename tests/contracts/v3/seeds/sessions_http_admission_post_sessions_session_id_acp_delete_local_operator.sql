-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '031d601c-303f-561c-9af4-0bb1e45af6bb', 'sessions_http_admission_post_sessions_session_id_acp_delete_local_operator/subject', '21000000-0000-4000-8000-000000000002', 'claude', '98950be9-ab67-5fc3-b356-82df6234c0dd', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

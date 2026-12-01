-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'c8a4aa72-e7fc-5f3a-bea3-d7e4748ae8d3', 'sessions_http_admission_post_sessions_session_id_acp_delete_none/subject', '21000000-0000-4000-8000-000000000002', 'claude', '6c27e881-8ae0-55a0-a363-61bc54d7cd71', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

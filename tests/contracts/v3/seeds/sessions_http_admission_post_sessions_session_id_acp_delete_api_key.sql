-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '707a939f-3f76-54a4-b9f6-ac5d008be9fc', 'sessions_http_admission_post_sessions_session_id_acp_delete_api_key/subject', '21000000-0000-4000-8000-000000000002', 'claude', '073e428d-e77f-5ca1-b119-bf5852c885b9', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

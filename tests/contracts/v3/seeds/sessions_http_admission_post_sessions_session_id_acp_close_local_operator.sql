-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '09d41802-5662-5fb2-ab75-9807152b85f2', 'sessions_http_admission_post_sessions_session_id_acp_close_local_operator/subject', '21000000-0000-4000-8000-000000000002', 'claude', '2faad5f8-8c0a-5645-9ad8-bc820069dae5', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

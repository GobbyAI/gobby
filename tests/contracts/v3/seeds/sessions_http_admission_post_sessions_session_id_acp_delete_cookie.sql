-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '57512e41-8506-580d-bb96-a57ddda6e48b', 'sessions_http_admission_post_sessions_session_id_acp_delete_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'edf04460-a704-56b8-97db-757caeb0efce', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

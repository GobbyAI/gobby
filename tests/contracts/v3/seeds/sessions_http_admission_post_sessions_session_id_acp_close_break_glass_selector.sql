-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '6009fa2f-4dd8-5916-9cbb-cf5e65999737', 'sessions_http_admission_post_sessions_session_id_acp_close_break_glass_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '6c153cb7-e748-578b-807b-71c1a9254649', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

-- One local session given a summary path.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '852c429a-2ac4-5a9a-8130-ce9775cda75d', 'sessions_http_admission_post_sessions_update_summary_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'e0eea1c3-210d-5a4c-8b70-6b80d43cc49c', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

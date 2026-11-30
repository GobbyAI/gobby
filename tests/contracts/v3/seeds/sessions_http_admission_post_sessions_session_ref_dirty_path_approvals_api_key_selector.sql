-- One local session over a one-commit checkout; the operator approves one file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'cd266fc8-c61c-5fa3-a907-f35dee291d9c', 'sessions_http_admission_post_sessions_session_ref_dirty_path_approvals_api_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'e8106322-4917-55e4-a50d-8ed3c025f906', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

-- One local session given a summary path.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '2980c22a-56e1-5624-8e16-2c4b3396dfe3', 'sessions_http_admission_post_sessions_update_summary_local_operator/subject', '21000000-0000-4000-8000-000000000002', 'claude', '149a1bb7-7888-5b8d-a73d-4b590ab88b70', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

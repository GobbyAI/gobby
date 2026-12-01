-- One local session over a one-commit checkout; the operator approves one file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'f9609b19-ca14-5eaa-bcb1-7a6f2c750e83', 'sessions_http_admission_post_sessions_session_ref_dirty_path_approvals_break_glass_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '41fd0a5f-3e94-5048-a633-160fbfd774b1', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

-- One local session over a one-commit checkout; the operator approves one file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '9fc4e6c2-2d79-5385-b07c-ca701297daf8', 'sessions_http_admission_post_sessions_session_ref_dirty_path_approvals_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '59c840c3-bbcb-53b0-8920-7336aa4aa6ca', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

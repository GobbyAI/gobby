-- One local session over a one-commit checkout; the operator approves one file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '5815a174-01e9-51c9-94f5-c764a2ac4bab', 'sessions_http_admission_post_sessions_session_ref_dirty_path_approvals_forged_identity/subject', '21000000-0000-4000-8000-000000000002', 'claude', '22618209-77a0-5852-9308-8bf1907674f9', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

-- One local session over a one-commit checkout; the operator approves one file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '3002df94-b6d7-5acb-a14c-b44be81240b6', 'sessions_http_admission_post_sessions_session_ref_dirty_path_approvals_wrong_break_glass/subject', '21000000-0000-4000-8000-000000000002', 'claude', '38677c1c-bf74-5f79-bf78-5a42d8429c8a', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

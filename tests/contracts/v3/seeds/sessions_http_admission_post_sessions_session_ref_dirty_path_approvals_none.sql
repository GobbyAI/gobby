-- One local session over a one-commit checkout; the operator approves one file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '54abb4ac-535f-54c3-a3b3-de04669d379a', 'sessions_http_admission_post_sessions_session_ref_dirty_path_approvals_none/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'fa33414d-d1f7-5962-a969-f58a1c7d6ccb', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

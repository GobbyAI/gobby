-- One local session over a one-commit checkout; the operator approves one file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '0fc5573c-bf3f-5d98-9312-b73801dd7c4c', 'sessions_http_admission_post_sessions_session_ref_dirty_path_approvals_api_key/subject', '21000000-0000-4000-8000-000000000002', 'claude', '9dadd1ed-7d8a-5be5-92c4-c30b60cbb0c5', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

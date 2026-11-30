-- One local session over a one-commit checkout; the operator approves one file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'eb61bd88-b6b1-5596-9cb0-2c0dc842fe69', 'sessions_http_admission_post_sessions_session_ref_dirty_path_approvals_machine_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '59b3e215-8b56-5732-9f20-77b8f36feb49', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

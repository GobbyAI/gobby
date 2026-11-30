-- A session over a checkout with one modified file, diffed.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'dc5d70f2-3e25-5386-a25c-271bc73802da', 'sessions_http_admission_get_sessions_session_id_changes_diff_machine_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '4d25cce3-4890-5838-8f93-e23cab626f4c', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

-- A session over a checkout with one modified file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '4d95a6a8-a9f4-5bf0-bd3d-68f81e08057f', 'sessions_http_admission_get_sessions_session_id_changes_none/subject', '21000000-0000-4000-8000-000000000002', 'claude', '07fd4ba3-f40b-5076-b6a7-29fb9e08709a', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

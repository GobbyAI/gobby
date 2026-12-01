-- One active local session with no terminal context and no terminal row.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '34c17407-9873-57b8-b190-17c9d615004a', 'sessions_http_admission_post_sessions_session_id_expire_none/subject', '21000000-0000-4000-8000-000000000002', 'claude', '3a9ec410-cdc4-5efb-bdc3-834e3e0f0a7b', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

-- A session another machine owns, asked for a summary here.
INSERT INTO machines (id, owner_user_id)
SELECT '21000000-0000-4000-8000-0000000000a7', owner_user_id FROM machines WHERE id = '21000000-0000-4000-8000-000000000002'
ON CONFLICT (id) DO NOTHING;
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '764e9db2-7419-5960-8927-4d154ccf8b5d', 'sessions_http_summary_remote_owner/subject', '21000000-0000-4000-8000-0000000000a7', 'claude', 'f74b5874-d6d2-559d-aa9b-7a6ed8cc4796', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

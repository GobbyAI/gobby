-- A session another machine owns.
INSERT INTO machines (id, owner_user_id)
SELECT '21000000-0000-4000-8000-0000000000a7', owner_user_id FROM machines WHERE id = '21000000-0000-4000-8000-000000000002'
ON CONFLICT (id) DO NOTHING;
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '7e2a94ed-3237-5773-b7a2-8d315fd764d6', 'sessions_mcp_commits_remote_owner/subject', '21000000-0000-4000-8000-0000000000a7', 'claude', 'f1d9790b-8865-51df-974f-0db04c7ab310', 'expired', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';

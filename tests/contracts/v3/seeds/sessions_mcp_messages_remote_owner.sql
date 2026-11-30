-- A session another machine owns, with a transcript path in this checkout.
INSERT INTO machines (id, owner_user_id)
SELECT '21000000-0000-4000-8000-0000000000a7', owner_user_id FROM machines WHERE id = '21000000-0000-4000-8000-000000000002'
ON CONFLICT (id) DO NOTHING;
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, transcript_path)
SELECT '804b5a52-de07-580b-9b8e-6b645243d46f', 'sessions_mcp_messages_remote_owner/subject', '21000000-0000-4000-8000-0000000000a7', 'claude', 'bb702892-7488-5a77-93d1-f7b3ca85acb6', 'expired', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', (SELECT root_path || '/synthetic/transcript.jsonl' FROM project_checkouts WHERE project_id = 'bb702892-7488-5a77-93d1-f7b3ca85acb6' AND machine_id = '21000000-0000-4000-8000-000000000002');

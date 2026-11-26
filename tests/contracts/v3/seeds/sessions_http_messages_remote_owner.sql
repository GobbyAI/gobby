-- A session another machine owns, with a transcript path in this checkout.
INSERT INTO machines (id, owner_user_id)
SELECT '21000000-0000-4000-8000-0000000000a7', owner_user_id FROM machines WHERE id = '21000000-0000-4000-8000-000000000002'
ON CONFLICT (id) DO NOTHING;
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, transcript_path)
SELECT '7a9ac009-d6b5-5618-9e8a-90a42ce19dc3', 'sessions_http_messages_remote_owner/subject', '21000000-0000-4000-8000-0000000000a7', 'claude', '35eb7c2d-f49e-5ef6-a85e-6d9b6d5e870e', 'expired', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', (SELECT root_path || '/synthetic/transcript.jsonl' FROM project_checkouts WHERE project_id = '35eb7c2d-f49e-5ef6-a85e-6d9b6d5e870e' AND machine_id = '21000000-0000-4000-8000-000000000002');

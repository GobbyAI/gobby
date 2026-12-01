-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '8bdfac8a-de7c-5a8f-87c5-4279144abe02';
-- A local session whose transcript file is absent and has no archive.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, transcript_path)
SELECT '6a680d19-777b-56c5-b73a-9c4307f6e0eb', 'sessions_http_admission_post_sessions_session_id_restore_transcript_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '4522351c-d19e-59e1-881d-dacbce408ccb', 'expired', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', (SELECT root_path || '/synthetic/transcript.jsonl' FROM project_checkouts WHERE project_id = '4522351c-d19e-59e1-881d-dacbce408ccb' AND machine_id = '21000000-0000-4000-8000-000000000002');

-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'aa699180-a9b9-5699-baea-834aea9ddf40';
-- A local session with a two-message transcript in its checkout.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, transcript_path)
SELECT '08171d3f-0ffa-5a6d-bf42-0a099a0c5c63', 'sessions_http_admission_get_sessions_session_id_messages_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'f274d453-a8b2-5994-9672-42145e4d0b63', 'expired', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', (SELECT root_path || '/synthetic/transcript.jsonl' FROM project_checkouts WHERE project_id = 'f274d453-a8b2-5994-9672-42145e4d0b63' AND machine_id = '21000000-0000-4000-8000-000000000002');

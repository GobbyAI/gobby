-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'c71e32da-b178-5c92-a4ae-01c3dfc2e42f';
-- A local session whose transcript file is absent and has no archive.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, transcript_path)
SELECT '85113534-af23-5879-9074-0a13655b7348', 'sessions_http_admission_post_sessions_session_id_restore_transcript_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '65058de2-7e4d-5930-8d71-4d7f22ebd3bb', 'expired', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', (SELECT root_path || '/synthetic/transcript.jsonl' FROM project_checkouts WHERE project_id = '65058de2-7e4d-5930-8d71-4d7f22ebd3bb' AND machine_id = '21000000-0000-4000-8000-000000000002');

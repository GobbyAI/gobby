-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'c4f760f8-ebc2-5b5b-9706-e3c23f90831e';
-- A local session with a live transcript in its checkout.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, transcript_path)
SELECT '99bd9937-d96c-50de-926e-beb989dbdcae', 'sessions_http_admission_get_sessions_session_id_transcript_status_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '7bf39624-3001-5a5c-a1d7-3341d96b9a76', 'expired', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', (SELECT root_path || '/synthetic/transcript.jsonl' FROM project_checkouts WHERE project_id = '7bf39624-3001-5a5c-a1d7-3341d96b9a76' AND machine_id = '21000000-0000-4000-8000-000000000002');

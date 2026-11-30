-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '967050fd-ba32-52e5-a258-0aad577338db';
-- A local session with a live transcript in its checkout, downloaded.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, transcript_path)
SELECT 'fd711de8-09ee-5f55-8c5d-4082f4fe6f22', 'sessions_http_admission_get_sessions_session_id_transcript_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '3fcf5268-f574-5ce2-97c2-20b7becaf350', 'expired', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', (SELECT root_path || '/synthetic/transcript.jsonl' FROM project_checkouts WHERE project_id = '3fcf5268-f574-5ce2-97c2-20b7becaf350' AND machine_id = '21000000-0000-4000-8000-000000000002');

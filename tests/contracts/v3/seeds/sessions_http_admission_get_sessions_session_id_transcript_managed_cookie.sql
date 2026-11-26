-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '97e1e3a7-4188-5868-aa1d-8de6c02de35d';
-- A local session with a live transcript in its checkout, downloaded.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, transcript_path)
SELECT '189e6a14-3a3c-5d9c-a659-d65e866f6f75', 'sessions_http_admission_get_sessions_session_id_transcript_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '5cc2a103-3347-5500-acca-fbf6aef74a1c', 'expired', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', (SELECT root_path || '/synthetic/transcript.jsonl' FROM project_checkouts WHERE project_id = '5cc2a103-3347-5500-acca-fbf6aef74a1c' AND machine_id = '21000000-0000-4000-8000-000000000002');

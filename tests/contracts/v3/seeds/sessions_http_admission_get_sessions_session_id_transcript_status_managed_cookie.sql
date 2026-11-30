-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '69df5204-9882-5410-9182-4cb6a58e7f32';
-- A local session with a live transcript in its checkout.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, transcript_path)
SELECT '1d1aca50-7115-58e9-b4eb-abd27e90eb51', 'sessions_http_admission_get_sessions_session_id_transcript_status_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'cbc38f7a-0340-5309-bdec-d8ebc28381dc', 'expired', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', (SELECT root_path || '/synthetic/transcript.jsonl' FROM project_checkouts WHERE project_id = 'cbc38f7a-0340-5309-bdec-d8ebc28381dc' AND machine_id = '21000000-0000-4000-8000-000000000002');

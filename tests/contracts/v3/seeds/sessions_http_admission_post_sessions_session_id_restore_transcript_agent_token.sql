-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'd2867f09-607c-5d6a-ac6d-60e60d536a87';
-- A local session whose transcript file is absent and has no archive.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, transcript_path)
SELECT 'b2025cf2-e2e1-5758-96ab-ccd7fc83b74b', 'sessions_http_admission_post_sessions_session_id_restore_transcript_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '4b7842e0-4280-5f26-8834-6584435815b9', 'expired', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', (SELECT root_path || '/synthetic/transcript.jsonl' FROM project_checkouts WHERE project_id = '4b7842e0-4280-5f26-8834-6584435815b9' AND machine_id = '21000000-0000-4000-8000-000000000002');

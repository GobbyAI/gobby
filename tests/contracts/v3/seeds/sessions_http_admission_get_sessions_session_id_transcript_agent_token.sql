-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '1ffda98f-cd81-542e-bed5-75a604d4c77e';
-- A local session with a live transcript in its checkout, downloaded.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, transcript_path)
SELECT '6e588dd8-c2ea-5db3-8ba8-5ace57516f50', 'sessions_http_admission_get_sessions_session_id_transcript_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '009c2bdc-260b-5a7e-82bf-9f23c5c83b80', 'expired', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', (SELECT root_path || '/synthetic/transcript.jsonl' FROM project_checkouts WHERE project_id = '009c2bdc-260b-5a7e-82bf-9f23c5c83b80' AND machine_id = '21000000-0000-4000-8000-000000000002');

-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '5ab0b3da-91c8-5413-862f-c451d0cfdb63';
-- A local session with a two-message transcript in its checkout.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity, transcript_path)
SELECT 'ec143495-dd3d-52c7-bc1f-6e0187d4b041', 'sessions_http_admission_get_sessions_session_id_messages_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '20374b11-d9f5-5148-bd54-d3459fe63b67', 'expired', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', (SELECT root_path || '/synthetic/transcript.jsonl' FROM project_checkouts WHERE project_id = '20374b11-d9f5-5148-bd54-d3459fe63b67' AND machine_id = '21000000-0000-4000-8000-000000000002');

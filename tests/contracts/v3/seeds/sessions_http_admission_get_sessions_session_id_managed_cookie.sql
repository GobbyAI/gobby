-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '4704fa4a-9d89-5028-894b-784f8481b2cb';
-- One local session, read by id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'e016febe-0e65-5ff0-a63c-693f33227461', 'sessions_http_admission_get_sessions_session_id_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '593081b3-8f79-5dc4-8bc0-2b0aee4730b5', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

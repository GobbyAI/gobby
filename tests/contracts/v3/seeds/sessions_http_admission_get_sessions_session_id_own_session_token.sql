-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '6f968406-c76d-57a9-b534-44e50baeadcc';
-- One local session, read by id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '00b2a9fa-6527-5957-924f-8a01c40cfddc', 'sessions_http_admission_get_sessions_session_id_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'ba5e5031-f4e5-5d9d-ae7b-2b147f98d631', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '2aecdddf-cfdf-551b-8975-40318bd3761c';
-- A session over a checkout with one modified file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'd62a3cee-da20-538c-b4f4-9fae45f5d979', 'sessions_http_admission_get_sessions_session_id_changes_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'fa886e3b-163d-5344-bee1-7e00ffc29f9b', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

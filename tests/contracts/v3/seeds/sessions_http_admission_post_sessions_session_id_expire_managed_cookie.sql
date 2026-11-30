-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '0bec1e65-91b6-5885-bf44-8dc0bf865378';
-- One active local session with no terminal context and no terminal row.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '8e1fef78-ebc8-563e-bc2d-7a1f521dda7c', 'sessions_http_admission_post_sessions_session_id_expire_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'af3123f5-8b09-567c-bba1-46601d53aecc', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

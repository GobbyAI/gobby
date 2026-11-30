-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '315a77d2-bc80-5779-a10b-a9ff609382a2';
-- A session over a checkout with one modified file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '35fa9bc1-5814-57d0-ac7c-b7406eabbf3a', 'sessions_http_admission_get_sessions_session_id_changes_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '408a6a4d-73af-5d39-988e-0ce5066c1873', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

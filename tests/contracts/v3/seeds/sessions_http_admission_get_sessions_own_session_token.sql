-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '80eefc9c-310e-55e6-9eb8-9a18ece13efc';
-- Two sessions in the case project, listed by project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '0f745ed3-d01b-5abb-b233-36e708f93dc1', 'sessions_http_admission_get_sessions_own_session_token/first', '21000000-0000-4000-8000-000000000002', 'claude', '2c91d847-0115-50fc-b1ef-2d4dc990687a', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '5955c08b-de4f-5665-b661-08fa9d4fe639', 'sessions_http_admission_get_sessions_own_session_token/second', '21000000-0000-4000-8000-000000000002', 'claude', '2c91d847-0115-50fc-b1ef-2d4dc990687a', 'active', 2, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:01:00+00:00', '2026-01-01T00:01:00+00:00';

-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '9b02f6db-6372-5424-9354-4f2b2e20d657';
-- One moved session, one unknown id and one malformed id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '23667f11-392b-5682-b361-453197cf31fa', 'sessions_http_admission_post_sessions_bulk_move_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '88bbd09f-2770-560f-ad30-d8091c6e2bd7', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

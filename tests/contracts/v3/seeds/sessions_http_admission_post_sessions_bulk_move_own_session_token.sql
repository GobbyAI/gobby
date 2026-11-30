-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '3909d7e4-6db6-59fc-a2aa-7bca4a73a800';
-- One moved session, one unknown id and one malformed id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '7bc02719-2550-56ba-9965-4f8332c9d8b5', 'sessions_http_admission_post_sessions_bulk_move_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'ca6ce9b7-f95f-52c9-ac28-e162296bb8c0', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

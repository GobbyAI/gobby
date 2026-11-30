-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '9dbbb6c5-6ce2-5522-bbe8-7694ef38ea9c';
-- A session over a checkout with one modified file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'b29dc164-df17-5348-8f43-a8c6d1c60b32', 'sessions_http_admission_get_sessions_session_id_changes_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'ac4389e5-17b4-5445-b234-76bf01e93e76', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

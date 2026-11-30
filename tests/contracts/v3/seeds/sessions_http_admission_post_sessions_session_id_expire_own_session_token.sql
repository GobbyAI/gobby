-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'eee20467-676a-510d-8166-74a39361fc8a';
-- One active local session with no terminal context and no terminal row.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'e41e143c-334d-5aa6-a2d5-1ba1441c5e11', 'sessions_http_admission_post_sessions_session_id_expire_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '6f9285e4-aab0-52b8-a0a6-5a9bca19c5f6', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

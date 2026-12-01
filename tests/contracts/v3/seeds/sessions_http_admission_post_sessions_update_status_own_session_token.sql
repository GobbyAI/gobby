-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'bb5948ab-4214-5adf-8da1-7729b45b20d5';
-- One active local session paused.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '37e722de-8ebf-5330-9cc5-6003c0d415f9', 'sessions_http_admission_post_sessions_update_status_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', '73600133-1e46-53b5-bf09-a41dc1fdcaa4', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

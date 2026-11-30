-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '2466789e-d02e-58aa-a7e0-82e1726e2efd';
-- One active local session paused.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '0ced5d59-9f1a-5b93-af74-f4c19506b66e', 'sessions_http_admission_post_sessions_update_status_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '66859e1d-0c7c-51ca-b318-c8dc268a19a2', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

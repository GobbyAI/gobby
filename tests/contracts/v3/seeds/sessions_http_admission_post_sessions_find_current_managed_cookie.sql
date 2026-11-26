-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'b2a60a93-cf52-563c-88c7-0def27940a35';
-- One local session found by its external id, source and project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '84a7adbc-9204-5738-bc4b-536e6017f8f8', 'sessions_http_admission_post_sessions_find_current_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '6415dd63-3414-5eb5-b5bb-36c7dd30ebc7', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

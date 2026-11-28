-- One active local session paused.
-- Its last activity is a fixed future time, so no expiry pass of the run daemon idles or expires it.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '94232653-a30b-5d32-be39-bce5c1c3be13', 'sessions_http_update_status/subject', '21000000-0000-4000-8000-000000000002', 'claude', '78d8fb71-9a2e-51b1-8ebb-475845fd71a9', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';

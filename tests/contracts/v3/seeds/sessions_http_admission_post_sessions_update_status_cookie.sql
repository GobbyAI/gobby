-- One active local session paused.
-- Its last activity is a fixed future time, so no expiry pass of the run daemon idles or expires it.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '2ad4de88-f176-5148-8352-5d135aa0c7db', 'sessions_http_admission_post_sessions_update_status_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'b45cc5e1-fb89-57b6-bda5-2a0283c19ffe', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';

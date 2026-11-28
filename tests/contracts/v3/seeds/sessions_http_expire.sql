-- One active local session with no terminal context and no terminal row.
-- Its last activity is a fixed future time, so no expiry pass of the run daemon idles or expires it.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '8ccc080a-75de-58e6-b246-6b1aaefca656', 'sessions_http_expire/subject', '21000000-0000-4000-8000-000000000002', 'claude', '70c256f2-bf08-539f-8490-327cf8663b78', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';

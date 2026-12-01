-- One active local session paused.
-- Its last activity is a fixed future time, so no expiry pass of the run daemon idles or expires it.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '3fa4eb20-319a-5533-844b-40f6b534b69a', 'sessions_http_admission_post_sessions_update_status_api_key/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'fac2ff34-7df5-549b-b3f1-44d782bf7611', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';

-- One active local session paused.
-- Its last activity is a fixed future time, so no expiry pass of the run daemon idles or expires it.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '0fa27ec3-7ade-5fd2-870e-cb30a18bdd34', 'sessions_http_admission_post_sessions_update_status_local_operator/subject', '21000000-0000-4000-8000-000000000002', 'claude', '9dfab3b8-048d-5612-9e8f-55b2f525dac3', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';

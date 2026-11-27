-- One local session with no stop signal, signalled to stop.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '44964351-af0f-55b5-b64c-0aad70d7cf72', 'sessions_http_admission_post_sessions_session_id_stop_api_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'f3df3618-d1cc-5bdb-bd41-bb78028eaf87', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

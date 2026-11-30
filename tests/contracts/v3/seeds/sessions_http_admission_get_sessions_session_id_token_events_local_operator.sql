-- A session with no token events.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '8aa5a706-c497-547a-9bd5-8ea196a7fc03', 'sessions_http_admission_get_sessions_session_id_token_events_local_operator/subject', '21000000-0000-4000-8000-000000000002', 'claude', '01ed1dc2-7fe1-5d76-8ee6-56058b067538', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

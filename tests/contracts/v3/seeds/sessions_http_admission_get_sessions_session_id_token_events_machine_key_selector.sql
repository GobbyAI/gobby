-- A session with no token events.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '57d3614e-2a95-5036-bfeb-becae66c7258', 'sessions_http_admission_get_sessions_session_id_token_events_machine_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'e347778e-9b40-5a5e-b0f6-66ee48ad0422', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

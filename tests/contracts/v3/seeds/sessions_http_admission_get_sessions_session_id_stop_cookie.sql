-- A local session with one pending stop signal.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '7f5f282a-6d00-53b0-b9ac-ce6970a7cc59', 'sessions_http_admission_get_sessions_session_id_stop_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '2879e91b-5d5e-55fe-8bb0-266d69303dc9', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('7f5f282a-6d00-53b0-b9ac-ce6970a7cc59', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');

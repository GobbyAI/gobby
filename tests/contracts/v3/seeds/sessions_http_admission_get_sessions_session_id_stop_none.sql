-- A local session with one pending stop signal.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '5de8cee1-7d0f-5936-8a0c-57f01d06525c', 'sessions_http_admission_get_sessions_session_id_stop_none/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'ade9edee-2674-57c6-9948-0a6bb6fcdc9c', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('5de8cee1-7d0f-5936-8a0c-57f01d06525c', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');

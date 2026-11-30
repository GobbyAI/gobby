-- A local session with one pending stop signal.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '3ba2a9ae-d21d-5396-b848-7e890ec3c269', 'sessions_http_admission_get_sessions_session_id_stop_local_operator/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'da064a6d-9952-5e86-a3a0-591da4f850e1', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('3ba2a9ae-d21d-5396-b848-7e890ec3c269', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');

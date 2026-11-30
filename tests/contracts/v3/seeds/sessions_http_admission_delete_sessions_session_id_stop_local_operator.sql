-- One local session with one pending stop signal, cleared.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '3b0a3e35-495f-5579-a366-32cc86d3c10b', 'sessions_http_admission_delete_sessions_session_id_stop_local_operator/subject', '21000000-0000-4000-8000-000000000002', 'claude', '70d16a9d-d6e2-5d02-afa5-e229deb363bd', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('3b0a3e35-495f-5579-a366-32cc86d3c10b', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');

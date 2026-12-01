-- One local session with one pending stop signal, cleared.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '70eea93b-97e4-5271-bdc0-c676efd92b1b', 'sessions_http_admission_delete_sessions_session_id_stop_none/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'b8371b35-b574-5a62-a5c5-f3118c4ab476', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('70eea93b-97e4-5271-bdc0-c676efd92b1b', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');

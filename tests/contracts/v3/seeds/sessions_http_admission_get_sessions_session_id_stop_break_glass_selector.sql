-- A local session with one pending stop signal.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'a09f58a3-35a6-590f-adfa-166792ce69eb', 'sessions_http_admission_get_sessions_session_id_stop_break_glass_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '56791132-b7f7-5bb6-9f1b-1cb332c8edb0', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('a09f58a3-35a6-590f-adfa-166792ce69eb', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');

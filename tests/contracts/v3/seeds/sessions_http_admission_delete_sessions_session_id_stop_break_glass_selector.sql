-- One local session with one pending stop signal, cleared.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '0dd4560e-92ce-5dc3-a4d3-7394c6d872a9', 'sessions_http_admission_delete_sessions_session_id_stop_break_glass_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'f8729a72-59c2-5870-98be-c2385a9b329c', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('0dd4560e-92ce-5dc3-a4d3-7394c6d872a9', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');

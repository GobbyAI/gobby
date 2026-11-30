-- One local session with one pending stop signal, cleared.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'b9bf19a7-b279-5ee0-9118-a98fbc6b5579', 'sessions_http_stop_delete/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'fd302776-951b-5386-bbcd-244841635589', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('b9bf19a7-b279-5ee0-9118-a98fbc6b5579', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');

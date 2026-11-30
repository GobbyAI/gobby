-- A local session with one pending stop signal.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '2fc8f1b7-dd6f-5673-b9f0-de529260a34d', 'sessions_http_admission_get_sessions_session_id_stop_api_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'f688c891-698f-5cb1-9aae-cfae6aa7559b', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('2fc8f1b7-dd6f-5673-b9f0-de529260a34d', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');

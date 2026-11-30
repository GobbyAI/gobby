-- An expired session moved to an unknown status.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'dfa8963b-3e76-5538-aeba-43b83a770f85', 'sessions_http_update_status_invalid_transition/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'dd154bf5-cf21-552e-a214-5546f62a5468', 'expired', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

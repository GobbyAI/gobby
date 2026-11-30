-- One local session with no stop signal, signalled to stop.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '7b1baae5-7289-542d-babe-44869bc5161c', 'sessions_http_admission_post_sessions_session_id_stop_local_operator/subject', '21000000-0000-4000-8000-000000000002', 'claude', '1312571f-730d-5d63-bb3e-28dbdc9b2d8f', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

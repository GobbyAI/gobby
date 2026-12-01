-- One active local session with no terminal context and no terminal row.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '1ecf9d6f-75eb-5758-a39e-3c772e52c2d7', 'sessions_http_admission_post_sessions_session_id_expire_machine_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '66c74c56-255b-59e3-b144-dcb70630c130', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

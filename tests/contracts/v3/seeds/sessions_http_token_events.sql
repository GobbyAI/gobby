-- A session with no token events.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'fda14c34-df89-5b76-8401-ff463f189349', 'sessions_http_token_events/subject', '21000000-0000-4000-8000-000000000002', 'claude', '13362c07-8b94-558b-9f50-7021286020b3', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

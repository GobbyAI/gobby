-- One local Claude session; native repair is for Codex sessions only.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '1d4e061c-0474-5c57-b43c-0ee067af35c9', 'sessions_http_terminal_binding_not_codex/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'f4992ca9-0e03-5b38-bf46-91c5e49ac228', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

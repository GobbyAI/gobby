-- One local Codex terminal session; the operator bearer is not the recovery key.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '5362c696-6d25-52b2-9387-c91640fc6348', 'sessions_http_terminal_binding_operator/subject', '21000000-0000-4000-8000-000000000002', 'codex', 'bd6878e0-7949-5806-9a62-bd2312f2c1c5', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '8ec08337-2587-5902-8ffe-fb1339b078ee';
-- One local Codex terminal session; the selected terminal id names no row.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '4adb81f4-33f8-5664-9d6b-98e11691d1d7', 'sessions_http_admission_post_sessions_session_ref_native_terminal_binding_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'codex', '2f834360-31fc-5f23-95d5-274a95c58c23', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

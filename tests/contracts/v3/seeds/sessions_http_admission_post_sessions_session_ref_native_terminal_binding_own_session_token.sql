-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '25c4f14d-f0cf-5230-87b7-9d93d128c578';
-- One local Codex terminal session; the selected terminal id names no row.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '897e497a-b395-5b0e-b83a-631bf1245387', 'sessions_http_admission_post_sessions_session_ref_native_terminal_binding_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'codex', 'b703b115-0f08-514d-b53a-2f5aa316377d', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

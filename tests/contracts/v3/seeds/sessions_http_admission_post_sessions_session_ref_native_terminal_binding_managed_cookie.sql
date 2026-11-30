-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'a77ac66d-fa00-58db-bda5-b69c71c71d62';
-- One local Codex terminal session; the selected terminal id names no row.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '8b54a470-208b-55d9-b5be-05adef1858c0', 'sessions_http_admission_post_sessions_session_ref_native_terminal_binding_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'codex', 'fbc7574c-71a4-5008-b3ce-efb444240551', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

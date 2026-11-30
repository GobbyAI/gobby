-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '48bba939-ccab-5b75-9d6d-4c18fce06b69';
-- One local session holding one variable, read back by name.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '96706bbe-3152-58d1-810f-2e401e755fba', 'sessions_http_admission_post_sessions_variables_get_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'd5d48906-d634-5fb2-9ac8-6588d0a849c4', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_variables (session_id, variables)
VALUES ('96706bbe-3152-58d1-810f-2e401e755fba', '{"synthetic_flag": true}');

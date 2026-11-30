-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'ed8a50e2-6532-562e-90a6-969941fcd1f9';
-- One local session holding one variable, read back by name.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '968f5643-32e1-5efb-85db-2f09aebd87c5', 'sessions_http_admission_post_sessions_variables_get_agent_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'da070104-a6a3-5d8b-a2e7-48ac3db78a1e', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_variables (session_id, variables)
VALUES ('968f5643-32e1-5efb-85db-2f09aebd87c5', '{"synthetic_flag": true}');

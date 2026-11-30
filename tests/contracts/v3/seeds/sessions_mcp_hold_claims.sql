-- Another expired session on the caller's machine.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '284b7dfc-8d0c-51e0-a9a2-405b320143a5', 'sessions_mcp_hold_claims/subject', '21000000-0000-4000-8000-000000000002', 'claude', '0b6b98ba-782f-5435-ab12-615e52e96ddd', 'expired', 2, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';

-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '826e033e-e9e0-58ee-8e21-ce0f9c6a8981';
-- A completed run, read by its display names.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('6601ae49-1451-5571-b2f0-2cc97c0696ef', 'agents_http_admission_get_agents_runs_run_id_name_own_session_token/parent', '21000000-0000-4000-8000-000000000002', 'claude', '40b01fdc-057d-57ef-af61-7b70f5ce0302', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('461e9069-372e-5e9f-9230-da7769c964a3', '21000000-0000-4000-8000-000000000002', '6601ae49-1451-5571-b2f0-2cc97c0696ef', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

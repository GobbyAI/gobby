-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '8bc44327-6d11-50b5-83e0-a31b12b7e012';
-- A completed run whose resume metadata repeats the spawn prompt.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('0a6b05bc-eb1b-56ba-b3ef-99e250306671', 'agents_http_admission_get_agents_runs_run_id_managed_cookie/parent', '21000000-0000-4000-8000-000000000002', 'claude', '6cd1e3c7-3e8b-55eb-a250-ea2305128753', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('00f89bd9-9ade-5fd1-894f-15641686457a', '21000000-0000-4000-8000-000000000002', '0a6b05bc-eb1b-56ba-b3ef-99e250306671', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', 'Synthetic result.', '{"initial_variables": {"prompt": "Synthetic prompt.", "synthetic_flag": true}}', '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

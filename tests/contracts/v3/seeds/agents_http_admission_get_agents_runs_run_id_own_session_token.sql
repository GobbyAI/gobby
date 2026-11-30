-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '364cf794-a068-52e7-9cfc-2c2a425c97bb';
-- A completed run whose resume metadata repeats the spawn prompt.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('868fb6ae-522d-5205-94b7-e79c7fbb3c18', 'agents_http_admission_get_agents_runs_run_id_own_session_token/parent', '21000000-0000-4000-8000-000000000002', 'claude', '0d410a8d-1e9d-5342-9090-8ed164c08f0a', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('8eafddae-54a6-5004-a51f-49b5449c22b2', '21000000-0000-4000-8000-000000000002', '868fb6ae-522d-5205-94b7-e79c7fbb3c18', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', 'Synthetic result.', '{"initial_variables": {"prompt": "Synthetic prompt.", "synthetic_flag": true}}', '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

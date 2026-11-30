-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '5e42891a-7795-5c0b-a894-244b48ec0531';
-- A completed run whose resume metadata repeats the spawn prompt.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('3006a115-1f80-5951-89fd-83d0273af858', 'agents_http_admission_get_agents_runs_run_id_agent_token/parent', '21000000-0000-4000-8000-000000000002', 'claude', '8c43b520-e29b-5cbf-8ec7-d4d7e6437b5b', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('2871a52b-1986-5c06-82a4-e84ce6ecc015', '21000000-0000-4000-8000-000000000002', '3006a115-1f80-5951-89fd-83d0273af858', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', 'Synthetic result.', '{"initial_variables": {"prompt": "Synthetic prompt.", "synthetic_flag": true}}', '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

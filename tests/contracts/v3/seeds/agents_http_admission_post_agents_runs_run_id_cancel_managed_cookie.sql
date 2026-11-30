-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'd428693c-6463-5eb6-bb15-763c0c3266ad';
-- A completed run on this machine.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('e0dc7da4-2b82-5b8f-bf80-3104ecd0ee2d', 'agents_http_admission_post_agents_runs_run_id_cancel_managed_cookie/parent', '21000000-0000-4000-8000-000000000002', 'claude', '4f4b7112-5cb6-5423-8dae-80996c2f42d9', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('e4918737-bdda-5d93-a566-1e5d6d0d1c0e', '21000000-0000-4000-8000-000000000002', 'e0dc7da4-2b82-5b8f-bf80-3104ecd0ee2d', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

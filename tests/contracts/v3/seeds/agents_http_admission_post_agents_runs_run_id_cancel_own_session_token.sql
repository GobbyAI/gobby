-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'e9c47b15-dd48-5acb-8125-29ec74a3de49';
-- A completed run on this machine.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('d207caf8-d69e-53d3-a423-00fc1d11366a', 'agents_http_admission_post_agents_runs_run_id_cancel_own_session_token/parent', '21000000-0000-4000-8000-000000000002', 'claude', '2bdf004e-510e-5d74-a3cc-4bc6ba30653a', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('a8163058-3739-5465-a310-be84c3fd3fcf', '21000000-0000-4000-8000-000000000002', 'd207caf8-d69e-53d3-a423-00fc1d11366a', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

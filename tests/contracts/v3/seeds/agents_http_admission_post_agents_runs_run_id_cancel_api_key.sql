-- A completed run on this machine.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('068d872a-c691-5825-b33c-29d16327cf45', 'agents_http_admission_post_agents_runs_run_id_cancel_api_key/parent', '21000000-0000-4000-8000-000000000002', 'claude', 'cbce9f65-a05e-51c8-b1c1-04170d2e01a5', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('5116cc51-5ace-523a-a2d6-fbeb69a1cc7b', '21000000-0000-4000-8000-000000000002', '068d872a-c691-5825-b33c-29d16327cf45', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

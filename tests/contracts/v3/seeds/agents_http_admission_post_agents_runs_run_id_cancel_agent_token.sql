-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'fe99c872-1bca-5cb6-a740-6f71c9cc1df7';
-- A completed run on this machine.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('30fc3769-40e4-5cc1-9474-ca4b638b2b06', 'agents_http_admission_post_agents_runs_run_id_cancel_agent_token/parent', '21000000-0000-4000-8000-000000000002', 'claude', 'fc48f212-eedb-5fb5-ad01-cd61f1645d52', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('6f6ab99c-b0db-576b-9a25-e39d6c06dd10', '21000000-0000-4000-8000-000000000002', '30fc3769-40e4-5cc1-9474-ca4b638b2b06', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '216c2926-4d57-55d8-bb68-bd445c87e53a';
-- A completed and a failed run under the case project's parent session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('ee5d9e5f-33dd-5b03-a810-77dfb5d573d6', 'agents_http_admission_get_agents_runs_agent_token/parent', '21000000-0000-4000-8000-000000000002', 'claude', '00c2e70d-8264-5f24-8d85-8d6d6a7ea1aa', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('29677368-2fb7-5b46-9580-e52bcf6d3475', '21000000-0000-4000-8000-000000000002', 'ee5d9e5f-33dd-5b03-a810-77dfb5d573d6', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', 'Synthetic result.', NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('519a20e0-4c65-5134-84be-e6cf064f1b1d', '21000000-0000-4000-8000-000000000002', 'ee5d9e5f-33dd-5b03-a810-77dfb5d573d6', 'synthetic-runner', 'claude', 'failed', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:05:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:05:00+00:00');

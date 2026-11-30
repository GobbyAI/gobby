-- One running run with no pid or terminal, on a daemon of its own; its times
-- are pinned to 2100-01-01 so no stale sweep reaches it.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('2bc7048c-a9b2-5ca3-8b6a-92ea06ddb143', 'agents_http_running_listed/parent', '21000000-0000-4000-8000-000000000002', 'claude', '39929fbb-0daa-506f-ae23-14e3b60fffd8', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('8653a062-0bcd-5201-a532-5a5ef6709c16', '21000000-0000-4000-8000-000000000002', '2bc7048c-a9b2-5ca3-8b6a-92ea06ddb143', 'synthetic-runner', 'claude', 'running', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

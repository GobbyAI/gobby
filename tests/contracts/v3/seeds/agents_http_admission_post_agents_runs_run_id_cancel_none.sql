-- A completed run on this machine.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('a0ad1848-dbfc-561b-8048-c9a3175f627a', 'agents_http_admission_post_agents_runs_run_id_cancel_none/parent', '21000000-0000-4000-8000-000000000002', 'claude', '019ad7d6-5fc5-5d78-b362-e1aacd730393', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('e34b4aca-9c6f-5c38-b5c0-43a9b5f739b7', '21000000-0000-4000-8000-000000000002', 'a0ad1848-dbfc-561b-8048-c9a3175f627a', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

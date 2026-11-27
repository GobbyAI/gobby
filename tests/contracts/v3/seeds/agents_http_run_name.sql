-- A completed run, read by its display names.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('5eecd7df-02ed-52a1-987c-f0b7fa26468a', 'agents_http_run_name/parent', '21000000-0000-4000-8000-000000000002', 'claude', '348b434d-2625-53d9-8ba7-eae37b188c07', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('ce944055-3bea-5927-8a9b-1cd7512fa7b2', '21000000-0000-4000-8000-000000000002', '5eecd7df-02ed-52a1-987c-f0b7fa26468a', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

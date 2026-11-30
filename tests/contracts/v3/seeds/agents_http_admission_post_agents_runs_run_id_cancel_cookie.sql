-- A completed run on this machine.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('f639b72c-a58f-5991-9fa6-52ef5d7ede09', 'agents_http_admission_post_agents_runs_run_id_cancel_cookie/parent', '21000000-0000-4000-8000-000000000002', 'claude', '45b9538d-a947-59ed-bf50-786ac69189ba', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('73e4a387-1ec1-51af-8253-42b821b04142', '21000000-0000-4000-8000-000000000002', 'f639b72c-a58f-5991-9fa6-52ef5d7ede09', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

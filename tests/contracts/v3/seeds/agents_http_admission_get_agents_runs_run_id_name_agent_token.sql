-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '5368926e-6ff6-5950-b699-be087c11edcf';
-- A completed run, read by its display names.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('6cd0628d-da14-5895-a1af-d9991d26b3c2', 'agents_http_admission_get_agents_runs_run_id_name_agent_token/parent', '21000000-0000-4000-8000-000000000002', 'claude', 'fade8256-8a90-5ee9-9359-7b42a1b9c984', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('f3efe2b2-19e3-5b1f-bfea-688123a4bac4', '21000000-0000-4000-8000-000000000002', '6cd0628d-da14-5895-a1af-d9991d26b3c2', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

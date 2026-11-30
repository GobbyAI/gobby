-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'cf2031be-f2ff-594f-ae9e-ae276542b44b';
-- A completed run, read by its display names.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('8e6eedad-6b6a-5201-b3d2-1e45a8b48622', 'agents_http_admission_get_agents_runs_run_id_name_managed_cookie/parent', '21000000-0000-4000-8000-000000000002', 'claude', '389ec641-1af3-51f1-97e2-1217a24763d1', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('f1c9ace1-8d78-5fcb-baf1-f635f9c5d130', '21000000-0000-4000-8000-000000000002', '8e6eedad-6b6a-5201-b3d2-1e45a8b48622', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

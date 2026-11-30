-- A completed run on this machine.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('9fc815f3-eb5b-5d29-95d1-316737689728', 'agents_http_cancel_inactive/parent', '21000000-0000-4000-8000-000000000002', 'claude', '12372d32-6a0f-5a16-9cb2-0d05a82da8c7', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('80a8db9d-1063-56ec-9a29-f80ac9558d46', '21000000-0000-4000-8000-000000000002', '9fc815f3-eb5b-5d29-95d1-316737689728', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

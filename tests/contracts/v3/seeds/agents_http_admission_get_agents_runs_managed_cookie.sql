-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '26888372-885c-50d5-b386-3d5c78fe5eef';
-- A completed and a failed run under the case project's parent session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('5df93be3-0b41-5352-a1c3-a442b6563f3e', 'agents_http_admission_get_agents_runs_managed_cookie/parent', '21000000-0000-4000-8000-000000000002', 'claude', '61b1fd87-1275-55b8-995c-75718e27d3e0', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('84a61f23-c544-53fd-9bef-8aac1a439bac', '21000000-0000-4000-8000-000000000002', '5df93be3-0b41-5352-a1c3-a442b6563f3e', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', 'Synthetic result.', NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('81d0be6a-8207-576a-b934-20a4b35ecc0f', '21000000-0000-4000-8000-000000000002', '5df93be3-0b41-5352-a1c3-a442b6563f3e', 'synthetic-runner', 'claude', 'failed', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:05:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:05:00+00:00');

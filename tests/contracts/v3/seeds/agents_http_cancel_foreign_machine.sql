-- A completed run on a machine another user owns; were the ownership check
-- passed, the inactive-run refusal would answer, so nothing is signalled.
INSERT INTO users (id, email, name, password_hash, created_at, updated_at)
VALUES ('21000000-0000-4000-8000-0000000000e7', 'synthetic-owner@example.invalid', 'Synthetic owner', '!', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO machines (id, owner_user_id, first_seen, last_seen)
VALUES ('21000000-0000-4000-8000-0000000000f7', '21000000-0000-4000-8000-0000000000e7', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('6feffbf6-2e1c-5374-bf6d-ac6fc1c25c83', 'agents_http_cancel_foreign_machine/parent', '21000000-0000-4000-8000-000000000002', 'claude', '7fc4c334-0ee1-5638-a8d1-0f8f22a516e8', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('036d8917-a6d0-5368-afcf-fb478e2148d7', '21000000-0000-4000-8000-0000000000f7', '6feffbf6-2e1c-5374-bf6d-ac6fc1c25c83', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');

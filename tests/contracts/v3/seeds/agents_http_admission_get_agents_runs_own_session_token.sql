-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '707339aa-bfa3-536d-8b75-ee8b67a436ab';
-- A completed and a failed run under the case project's parent session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('177a7d8e-4127-562d-a07c-108f6feb6b9d', 'agents_http_admission_get_agents_runs_own_session_token/parent', '21000000-0000-4000-8000-000000000002', 'claude', '88a81b06-e8c6-515f-85fb-81b4712fe85e', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('325cd8d9-859b-5a27-9661-11a8bed8d210', '21000000-0000-4000-8000-000000000002', '177a7d8e-4127-562d-a07c-108f6feb6b9d', 'synthetic-runner', 'claude', 'completed', 'Synthetic prompt.', 'Synthetic result.', NULL, '2100-01-01T00:00:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider, status, prompt, result, resume_metadata_json, started_at, completed_at, created_at, updated_at)
VALUES ('c2161a4b-3acc-5906-9fb8-0f2475bea311', '21000000-0000-4000-8000-000000000002', '177a7d8e-4127-562d-a07c-108f6feb6b9d', 'synthetic-runner', 'claude', 'failed', 'Synthetic prompt.', NULL, NULL, '2100-01-01T00:05:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:05:00+00:00', '2100-01-01T00:05:00+00:00');

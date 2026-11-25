-- A second open task of the case project, outside the team's admission, claimed by the worker
-- seat; the worker records evidence on it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
SELECT '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bb311', 'cd2acd6b-d97a-5145-814b-cc49b760686b', 'Synthetic task outside the team', 2, 'task', 'pending', 'code', 0, 2, '2', w.id, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM sessions w
WHERE w.external_id = 'tasks_mcp_record_attestation_claim_flow_refusal_1/worker';

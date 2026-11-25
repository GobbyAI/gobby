-- An open task carrying the root_all_attestations label, plus the closer's older
-- rejected implementation attestation under a fixed id; the next seed step records its
-- correction, so the history holds two records and only the correction is current.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b00a0', 'e0f38118-5d51-5f25-af27-72670bf885d3', 'Synthetic closure vector task', NULL, 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-root_all_attestations"]', NULL, NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_comments (id, task_id, author, author_type, body, created_at, updated_at)
SELECT 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b5f01', 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b00a0', s.id, 'task_attestation',
  jsonb_build_object(
    'kind', 'synthetic-implementation', 'result', 'rejected',
    'summary', 'Synthetic implementation recorded.', 'evidence', '{}'::jsonb,
    'reference', NULL, 'supersedes_id', NULL, 'idempotency_key', NULL,
    'id', 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b5f01', 'task_id', 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b00a0', 'sequence', 1,
    'session_id', s.id, 'agent_definition', 'synthetic-closer',
    'agent_definition_hash', 'synthetic-definition-hash',
    'agent_capabilities', jsonb_build_array('land_tasks', 'direct_integration_commit'),
    'created_at', '2026-01-01T00:00:00+00:00'
  )::text,
  '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM sessions s WHERE s.external_id = 'closure_root_all_attestations_blocked/closer';

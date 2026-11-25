-- An author session of the case project with a fixed id (seq 2), one open task, and one
-- attestation by that author stored as its task comment; the seeded reader lists the history.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, had_edits, message_count, turn_count, tool_call_count)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e06', 'synthetic-author', (SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_list_attestations_ok/reader'), 'claude', 'c5ea7dd0-e6c4-5a8a-b779-cd2924f6f2f1', 'active', 2, FALSE, 0, 0, 0);
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c02', 'c5ea7dd0-e6c4-5a8a-b779-cd2924f6f2f1', 'Synthetic attested task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_comments (id, task_id, author, author_type, body, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e11', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c02', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e06', 'task_attestation',
   jsonb_build_object(
     'id', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e11',
     'task_id', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c02',
     'sequence', 1,
     'session_id', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e06',
     'agent_definition', 'synthetic-plain',
     'agent_definition_hash', '5e1f2a3b5e115e1f2a3b5e115e1f2a3b5e115e1f2a3b5e115e1f2a3b5e115e11',
     'agent_capabilities', '[]'::jsonb,
     'kind', 'synthetic-implementation',
     'result', 'approved',
     'summary', 'Synthetic implementation recorded.',
     'evidence', '{}'::jsonb,
     'reference', NULL,
     'supersedes_id', NULL,
     'idempotency_key', NULL,
     'created_at', '2026-01-01T00:00:00+00:00'
   )::text,
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

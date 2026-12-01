-- Two never-dreamed memories of the case project, a restart-interrupted run whose options
-- are the seeded trigger's, so the trigger reopens it under its fixed id, and a project
-- override of the dream prompt holding a conditional block, which the planner renders.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action, graph_processed, graph_status) VALUES
('677fe0d5-97bb-57d7-9ea1-1e89960c02c4', 'fddce8fb-fe9a-553d-86b2-d8df5661706a', false, 'fact', 'The corpus dream run keeps this durable memory.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:02+00', '2026-01-01 00:00:02+00', NULL, NULL, true, 'completed'),
('decad110-2fda-5e39-86a0-41cafa776ab9', 'fddce8fb-fe9a-553d-86b2-d8df5661706a', false, 'fact', 'The corpus dream run deletes this stale memory.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:01+00', '2026-01-01 00:00:01+00', NULL, NULL, true, 'completed');
INSERT INTO memory_dream_runs (id, project_id, status, dry_run, options, error, started_at, completed_at, created_at, updated_at) VALUES ('e9c61a83-9c77-516b-9614-30fdece0c0f4', 'fddce8fb-fe9a-553d-86b2-d8df5661706a', 'interrupted', false, '{"dry_run": false, "skip_consolidation": false, "memory_type": null, "project_id": "fddce8fb-fe9a-553d-86b2-d8df5661706a", "global_only": false, "include_global": null, "full_sweep": false, "_restart_resume_pending": true}'::jsonb, 'Interrupted: daemon restarted while the dream run was in progress', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00');
INSERT INTO prompts (id, name, description, content, scope, project_id) VALUES ('244b559c-e2ec-526e-9278-64eb3daa8287', 'memory/dream', 'Corpus override', 'Corpus dream planner override.
{% if candidates %}Candidates: {{ candidates }}{% else %}No candidates.{% endif %}
Truth digest: {{ truth_digest }}
Delete only with confidence at least {{ min_delete_confidence }}, act only with confidence at least {{ min_action_confidence }}, promote only with confidence at least {{ min_rescope_confidence }}.
Return a JSON object holding a summary and an actions array.', 'project', 'fddce8fb-fe9a-553d-86b2-d8df5661706a');

-- Two never-dreamed memories of the case project, a restart-interrupted run whose options
-- are the seeded trigger's, so the trigger reopens it under its fixed id, and a project
-- override of the dream prompt holding a conditional block, which the planner renders.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action, graph_processed, graph_status) VALUES
('f6090b2b-e551-53d0-9cef-5358fed6ef8d', 'e5bab395-9c52-53e9-ab58-93818b5a123d', false, 'fact', 'The corpus dream run keeps this durable memory.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:02+00', '2026-01-01 00:00:02+00', NULL, NULL, true, 'completed'),
('8c2e3526-3923-5d56-8e47-c0ae98e80d11', 'e5bab395-9c52-53e9-ab58-93818b5a123d', false, 'fact', 'The corpus dream run deletes this stale memory.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:01+00', '2026-01-01 00:00:01+00', NULL, NULL, true, 'completed');
INSERT INTO memory_dream_runs (id, project_id, status, dry_run, options, error, started_at, completed_at, created_at, updated_at) VALUES ('0d2c524f-9877-577e-80f2-7a6926524664', 'e5bab395-9c52-53e9-ab58-93818b5a123d', 'interrupted', false, '{"dry_run": false, "skip_consolidation": false, "memory_type": null, "project_id": "e5bab395-9c52-53e9-ab58-93818b5a123d", "global_only": false, "include_global": null, "full_sweep": false, "_restart_resume_pending": true}'::jsonb, 'Interrupted: daemon restarted while the dream run was in progress', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00');
INSERT INTO prompts (id, name, description, content, scope, project_id) VALUES ('bcdf65ac-ec0b-58a4-9cce-6e25d94f93d5', 'memory/dream', 'Corpus override', 'Corpus dream planner override.
{% if candidates %}Candidates: {{ candidates }}{% else %}No candidates.{% endif %}
Truth digest: {{ truth_digest }}
Delete only with confidence at least {{ min_delete_confidence }}, act only with confidence at least {{ min_action_confidence }}, promote only with confidence at least {{ min_rescope_confidence }}.
Return a JSON object holding a summary and an actions array.', 'project', 'e5bab395-9c52-53e9-ab58-93818b5a123d');

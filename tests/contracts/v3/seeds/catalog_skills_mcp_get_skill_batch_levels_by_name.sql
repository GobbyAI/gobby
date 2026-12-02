DELETE FROM skills
WHERE project_id IS NULL AND source = 'installed'
  AND name IN ('synthetic-batch-alpha', 'synthetic-batch-beta');

INSERT INTO skills (id, name, description, content, source_type, project_id, source, metadata, enabled, deleted_at, created_at, updated_at)
VALUES ('0e2d8dd9-7289-51b7-a711-000000000051', 'synthetic-batch-alpha', 'Synthetic skills fixture.', 'Synthetic alpha body.
', 'local', NULL, 'installed', '{"gobby":{"default_level":"quick","levels":["quick","deep"]}}'::jsonb, true, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skills (id, name, description, content, source_type, project_id, source, metadata, enabled, deleted_at, created_at, updated_at)
VALUES ('0e2d8dd9-7289-51b7-a711-000000000052', 'synthetic-batch-beta', 'Synthetic skills fixture.', 'Synthetic beta body.
', 'local', NULL, 'installed', '{"gobby":{"default_level":"quick","levels":["quick","deep"]}}'::jsonb, true, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

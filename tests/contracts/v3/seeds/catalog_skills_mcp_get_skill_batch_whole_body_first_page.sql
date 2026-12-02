DELETE FROM skills
WHERE project_id IS NULL AND source = 'installed'
  AND name IN ('synthetic-batch-alpha', 'synthetic-batch-beta');

INSERT INTO skills (id, name, description, content, source_type, project_id, source, metadata, enabled, deleted_at, created_at, updated_at)
VALUES ('0e2d8dd9-7289-51b7-a711-000000000011', 'synthetic-batch-alpha', 'Synthetic skills fixture.', repeat(repeat('alpha row ', 10) || chr(10), 85), 'local', NULL, 'installed', NULL, true, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skills (id, name, description, content, source_type, project_id, source, metadata, enabled, deleted_at, created_at, updated_at)
VALUES ('0e2d8dd9-7289-51b7-a711-000000000012', 'synthetic-batch-beta', 'Synthetic skills fixture.', repeat(repeat('bravo row ', 10) || chr(10), 85), 'local', NULL, 'installed', NULL, true, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

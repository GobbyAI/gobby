DELETE FROM skills
WHERE project_id IS NULL AND source = 'installed'
  AND name IN ('synthetic-batch-alpha', 'synthetic-batch-beta');

INSERT INTO skills (id, name, description, content, source_type, project_id, source, metadata, enabled, deleted_at, created_at, updated_at)
VALUES ('0e2d8dd9-7289-51b7-a711-000000000001', 'synthetic-batch-alpha', 'Synthetic skills fixture.', 'Synthetic alpha body.
', 'local', NULL, 'installed', NULL, true, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skills (id, name, description, content, source_type, project_id, source, metadata, enabled, deleted_at, created_at, updated_at)
VALUES ('0e2d8dd9-7289-51b7-a711-000000000002', 'synthetic-batch-beta', 'Synthetic skills fixture.', 'Synthetic beta body.
', 'local', NULL, 'installed', NULL, true, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at)
VALUES ('0e2d8dd9-7289-51b7-a711-000000000004', '0e2d8dd9-7289-51b7-a711-000000000001', 'references/guide.md', 'reference', 'Synthetic companion.', '7b99022c12d9a22c9e054e4e1815261f240d4838310b659370dec2c9b7154408', 20, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

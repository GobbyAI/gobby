INSERT INTO skills (id, name, description, content, version, metadata, source_type, enabled,
                    always_apply, injection_format, project_id, source, created_at, updated_at)
VALUES
  ('c3233bc1-51de-5dfb-ba2c-078419423a3c', 'synscope-files-list-peer', 'Synthetic scope skill', '# Synthetic scope skill', '1.0.0',
   '{"category":"synthetic-scope-files-list-peer"}'::jsonb, 'local', TRUE, FALSE, 'summary', '53916efd-21a6-5ee5-99d4-8b7a1383e379', 'project',
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at)
VALUES ('dfdf078c-24a7-517c-bf13-f2b7784e1cbd', 'c3233bc1-51de-5dfb-ba2c-078419423a3c', 'guide.md', 'reference', '# Guide

Read me.
', '59b182de1d2f5d386513db1cf94ea313295b7ff54b7e334601c7425251d19505', 18, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

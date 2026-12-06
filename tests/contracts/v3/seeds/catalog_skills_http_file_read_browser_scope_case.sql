INSERT INTO skills (id, name, description, content, version, metadata, source_type, enabled,
                    always_apply, injection_format, project_id, source, created_at, updated_at)
VALUES
  ('92470860-8730-5f04-8a63-5e639059298d', 'synscope-file-read-peer', 'Synthetic scope skill', '# Synthetic scope skill', '1.0.0',
   '{"category":"synthetic-scope-file-read-peer"}'::jsonb, 'local', TRUE, FALSE, 'summary', '834cfa99-07cf-5414-87f8-9848c6d40375', 'project',
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at)
VALUES ('51c5f4d1-84cd-53da-92b4-ab6748e8f7c9', '92470860-8730-5f04-8a63-5e639059298d', 'guide.md', 'reference', '# Guide

Read me.
', '59b182de1d2f5d386513db1cf94ea313295b7ff54b7e334601c7425251d19505', 18, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

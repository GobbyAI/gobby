INSERT INTO skills (id, name, description, content, version, metadata, source_type, enabled,
                    always_apply, injection_format, project_id, source, created_at, updated_at)
VALUES
  ('d03ea49b-01a8-5189-8a8f-54e7401c8421', 'synscope-list-caller', 'Synthetic scope skill', '# Synthetic scope skill', '1.0.0',
   '{"category":"synthetic-scope-list-match"}'::jsonb, 'local', TRUE, FALSE, 'summary', 'e187c0f8-77f2-504c-bc38-b1606b6e96cb', 'project',
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('200fd97c-d728-55cc-971e-9b539ca6bf63', 'synscope-list-global', 'Synthetic scope skill', '# Synthetic scope skill', '1.0.0',
   '{"category":"synthetic-scope-list-match"}'::jsonb, 'local', TRUE, FALSE, 'summary', NULL, 'installed',
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('0834cafa-546d-5a64-ac2d-3d3e25fdc8c9', 'synscope-list-peer', 'Synthetic scope skill', '# Synthetic scope skill', '1.0.0',
   '{"category":"synthetic-scope-list-match"}'::jsonb, 'local', TRUE, FALSE, 'summary', '58543551-feab-5553-892f-624f0db2bf93', 'project',
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

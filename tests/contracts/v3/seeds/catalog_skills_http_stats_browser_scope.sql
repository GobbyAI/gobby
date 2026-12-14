INSERT INTO skills (id, name, description, content, version, metadata, source_type, enabled,
                    always_apply, injection_format, project_id, source, created_at, updated_at)
VALUES
  ('103e209b-666e-5fdf-a2b9-45064cb06d14', 'synscope-stats-caller', 'Synthetic scope skill', '# Synthetic scope skill', '1.0.0',
   '{"category":"synthetic-scope-stats-caller"}'::jsonb, 'local', TRUE, FALSE, 'summary', '432cab5c-10de-5ecd-b50d-5b8f7d4329cc', 'project',
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('5fdc0c17-3e1f-5a47-89f3-242097f9b5cb', 'synscope-stats-global', 'Synthetic scope skill', '# Synthetic scope skill', '1.0.0',
   '{"category":"synthetic-scope-stats-global"}'::jsonb, 'local', TRUE, FALSE, 'summary', NULL, 'installed',
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('9802980b-14ef-5b3c-af0f-1d9c1927daa5', 'synscope-stats-peer', 'Synthetic scope skill', '# Synthetic scope skill', '1.0.0',
   '{"category":"synthetic-scope-stats-peer"}'::jsonb, 'local', TRUE, FALSE, 'summary', '2b1251ad-dd01-532d-bad6-147b0dabc4f5', 'project',
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

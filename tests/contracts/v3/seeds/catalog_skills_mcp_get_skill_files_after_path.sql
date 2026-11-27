INSERT INTO skills (id, name, description, content, version, license, compatibility, allowed_tools, metadata, source_path, source_type, enabled, always_apply, injection_format, project_id, source, deleted_at, created_at, updated_at) VALUES ('9eabdb7b-19eb-5998-b45b-f1c4aa4f73b8', 'syn-a-1b4bb9ec7b', 'Synthetic skill a for a corpus case.', '# Synthetic a

Step one.
', '1.0.0', NULL, NULL, NULL, NULL, NULL, 'local', true, false, 'summary', NULL, 'installed', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) VALUES ('901c332e-492c-5454-be1a-bd041775b84a', '9eabdb7b-19eb-5998-b45b-f1c4aa4f73b8', 'references/guide.md', 'reference', '# Guide

Read me.
', '59b182de1d2f5d386513db1cf94ea313295b7ff54b7e334601c7425251d19505', 18, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) VALUES ('afc3e748-9bf8-546e-9a3d-36c055064fb2', '9eabdb7b-19eb-5998-b45b-f1c4aa4f73b8', 'references/zeta.md', 'reference', '# Zeta
', '128e1fbe9883cbc61fb305d0cda88a0bfc538962be27f72e4bdad74100b3bb69', 7, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

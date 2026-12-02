INSERT INTO skills (id, name, description, content, version, license, compatibility, allowed_tools, metadata, source_path, source_type, enabled, always_apply, injection_format, project_id, source, deleted_at, created_at, updated_at) VALUES ('4438d7f8-abf2-58cd-8942-0cb7688d8325', 'syn-a-ce7f16b537', 'Synthetic skill a for a corpus case.', '# Synthetic a

Step one.
', '1.0.0', NULL, NULL, NULL, NULL, NULL, 'local', true, false, 'summary', NULL, 'installed', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) SELECT md5('34315f56-40a0-5eb4-a5f2-890a17412ad0' || n::text)::uuid, '4438d7f8-abf2-58cd-8942-0cb7688d8325', 'references/page-' || lpad(n::text, 3, '0') || '.md', 'reference', 'Page.', encode(sha256('Page.'::bytea), 'hex'), 5, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z' FROM generate_series(1, 105) AS n;

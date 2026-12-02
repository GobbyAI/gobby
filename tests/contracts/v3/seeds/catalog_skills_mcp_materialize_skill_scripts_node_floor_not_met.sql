INSERT INTO skills (id, name, description, content, version, license, compatibility, allowed_tools, metadata, source_path, source_type, enabled, always_apply, injection_format, project_id, source, deleted_at, created_at, updated_at) VALUES ('6f46f1bd-2df1-5349-a6f0-fc0fed208547', 'syn-a-58e6393796', 'Synthetic skill a for a corpus case.', '# Synthetic a

Step one.
', '1.0.0', NULL, NULL, NULL, '{"gobby": {"runtime": {"node": ">=99.0.0"}}}'::jsonb, NULL, 'local', true, false, 'summary', NULL, 'installed', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) VALUES ('cb822f5f-c455-5890-843a-3ff2ba920b98', '6f46f1bd-2df1-5349-a6f0-fc0fed208547', 'scripts/run.js', 'script', 'console.log(''ok'');
', '467ca0720ed2b19bc8810fa4b67f1afa14c81dee32defafdd2b827cb36edf734', 19, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

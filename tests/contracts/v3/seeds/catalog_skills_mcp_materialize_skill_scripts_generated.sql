INSERT INTO skills (id, name, description, content, version, license, compatibility, allowed_tools, metadata, source_path, source_type, enabled, always_apply, injection_format, project_id, source, deleted_at, created_at, updated_at) VALUES ('96a29db7-4b0a-5379-9e81-8b4e8e465996', 'syn-a-273aebfe7c', 'Synthetic skill a for a corpus case.', '# Synthetic a

Step one.
', '1.0.0', NULL, NULL, NULL, NULL, NULL, 'local', true, false, 'summary', NULL, 'installed', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) VALUES ('1abf74d6-dcec-52da-8ff2-c78cf82e07cf', '96a29db7-4b0a-5379-9e81-8b4e8e465996', 'scripts/run.js', 'script', 'console.log(''ok'');
', '467ca0720ed2b19bc8810fa4b67f1afa14c81dee32defafdd2b827cb36edf734', 19, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

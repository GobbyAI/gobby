INSERT INTO skills (id, name, description, content, version, license, compatibility, allowed_tools, metadata, source_path, source_type, enabled, always_apply, injection_format, project_id, source, deleted_at, created_at, updated_at) VALUES ('214020f0-ce57-5db6-afc9-df7c5c800c4d', 'syn-a-30d535c3b5', 'Synthetic skill a for a corpus case.', '# Synthetic a

Step one.
', '1.0.0', NULL, NULL, NULL, NULL, NULL, 'local', true, false, 'summary', NULL, 'installed', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) VALUES ('5dc86e2c-0d22-5293-8572-e57132009f12', '214020f0-ce57-5db6-afc9-df7c5c800c4d', 'guide.md', 'reference', '# Guide

Read me.
', '59b182de1d2f5d386513db1cf94ea313295b7ff54b7e334601c7425251d19505', 18, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

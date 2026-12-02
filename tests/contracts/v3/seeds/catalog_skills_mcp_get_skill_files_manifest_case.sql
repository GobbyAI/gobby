INSERT INTO skills (id, name, description, content, version, license, compatibility, allowed_tools, metadata, source_path, source_type, enabled, always_apply, injection_format, project_id, source, deleted_at, created_at, updated_at) VALUES ('f067f357-d8df-520b-b1dd-bbba358c41ed', 'syn-a-3dbdb69c68', 'Synthetic skill a for a corpus case.', '# Synthetic a

Step one.
', '1.0.0', NULL, NULL, NULL, NULL, NULL, 'local', true, false, 'summary', NULL, 'installed', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) VALUES ('2079b817-2ad3-50c9-b9eb-934984ffdde6', 'f067f357-d8df-520b-b1dd-bbba358c41ed', 'references/guide.md', 'reference', '# Guide

Read me.
', '59b182de1d2f5d386513db1cf94ea313295b7ff54b7e334601c7425251d19505', 18, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) VALUES ('b7c1dd0e-3fcb-5543-bba7-8f045b609c6e', 'f067f357-d8df-520b-b1dd-bbba358c41ed', 'scripts/run.sh', 'script', 'printf ok
', 'b151dd3720f96d90767dc2a706c2418ca379bcb8a839a32711984502f55f1457', 10, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

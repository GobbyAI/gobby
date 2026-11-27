INSERT INTO skills (id, name, description, content, version, license, compatibility, allowed_tools, metadata, source_path, source_type, enabled, always_apply, injection_format, project_id, source, deleted_at, created_at, updated_at) VALUES ('38082ab4-de8a-5c25-a57b-8aacc612a4c0', 'syn-a-cfc9f613c1', 'Synthetic skill a for a corpus case.', '# Synthetic a

Step one.
', '1.0.0', NULL, NULL, NULL, NULL, NULL, 'local', true, false, 'summary', NULL, 'installed', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) VALUES ('0e8ad51f-cca6-5e25-9531-092c4aa0f117', '38082ab4-de8a-5c25-a57b-8aacc612a4c0', 'guide.md', 'reference', '# Guide

Read me.
', '59b182de1d2f5d386513db1cf94ea313295b7ff54b7e334601c7425251d19505', 18, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) VALUES ('867872a5-2547-5fea-984b-f5d2d0eadd24', '38082ab4-de8a-5c25-a57b-8aacc612a4c0', 'scripts/run.sh', 'script', 'printf ok
', 'b151dd3720f96d90767dc2a706c2418ca379bcb8a839a32711984502f55f1457', 10, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

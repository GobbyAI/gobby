INSERT INTO skills (id, name, description, content, version, license, compatibility, allowed_tools, metadata, source_path, source_type, enabled, always_apply, injection_format, project_id, source, deleted_at, created_at, updated_at) VALUES ('5b274b0b-11f7-51eb-9ae6-1e5ffb3dc63a', 'syn-a-9fc61874a5', 'Synthetic skill a for a corpus case.', '# Synthetic a

Step one.
', '1.0.0', NULL, NULL, NULL, NULL, NULL, 'local', true, false, 'summary', NULL, 'installed', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) VALUES ('03af95ba-7b45-5451-8a02-d237a803c52f', '5b274b0b-11f7-51eb-9ae6-1e5ffb3dc63a', 'references/guide.md', 'reference', '# Guide

Read me.
', '59b182de1d2f5d386513db1cf94ea313295b7ff54b7e334601c7425251d19505', 18, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes, created_at, updated_at) VALUES ('36dcd318-305e-510e-b65d-838367e78c8b', '5b274b0b-11f7-51eb-9ae6-1e5ffb3dc63a', 'scripts/run.sh', 'script', 'printf ok
', 'b151dd3720f96d90767dc2a706c2418ca379bcb8a839a32711984502f55f1457', 10, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

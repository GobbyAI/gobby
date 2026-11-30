-- Two sessions in the case project, listed by project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '210e6ab0-04e0-5071-a087-2829597d49cd', 'sessions_http_admission_get_sessions_api_key_selector/first', '21000000-0000-4000-8000-000000000002', 'claude', '50ea356e-f0e0-562e-bc3c-730bd1e96929', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '53a4ca65-50c7-5ad4-85a8-46e8a5d28574', 'sessions_http_admission_get_sessions_api_key_selector/second', '21000000-0000-4000-8000-000000000002', 'claude', '50ea356e-f0e0-562e-bc3c-730bd1e96929', 'active', 2, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:01:00+00:00', '2026-01-01T00:01:00+00:00';

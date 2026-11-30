-- One local session given a summary path.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'e297c0ef-7d36-521a-9b8c-2e4a1aea9f47', 'sessions_http_admission_post_sessions_update_summary_none/subject', '21000000-0000-4000-8000-000000000002', 'claude', '59b5175f-5ffd-5010-934e-20424e41da92', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

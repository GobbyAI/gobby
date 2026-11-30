-- One expired local session, expired again.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '55da289d-bee9-5f5d-b9ef-3a5200e9875a', 'sessions_http_expire_already_expired/subject', '21000000-0000-4000-8000-000000000002', 'claude', '0b5c536b-51ab-5c96-b0ad-64f805c428ab', 'expired', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

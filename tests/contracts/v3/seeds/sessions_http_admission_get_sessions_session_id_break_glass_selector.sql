-- One local session, read by id.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '5855646a-7d5b-5077-8d49-121f29afda47', 'sessions_http_admission_get_sessions_session_id_break_glass_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'fe156cff-e7ba-5467-a464-af68beacc6fe', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

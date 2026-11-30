-- One expired local session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '419b473c-643e-589d-891e-83abc067acc7', 'sessions_mcp_mark_loop_complete/subject', '21000000-0000-4000-8000-000000000002', 'claude', '25f96354-c8ac-5c1b-b4e0-c956768fa846', 'expired', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';

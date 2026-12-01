-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '9fdd0058-8798-5d23-9302-a6d3e593f938';
-- One local session with no stop signal, signalled to stop.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'bf02a30a-d65a-58c0-bfcc-c36e28fc1a62', 'sessions_http_admission_post_sessions_session_id_stop_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'fcc97a4f-8e3b-5d3d-85fc-1b320dc3a7cb', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'be150425-de90-5449-be2f-4377e96dced5';
-- A session with no token events.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'd663a1de-6043-546d-819d-61af4fe06826', 'sessions_http_admission_get_sessions_session_id_token_events_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'ae8a894c-80b8-51aa-9119-2070f91f70c1', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

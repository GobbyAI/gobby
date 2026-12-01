-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'e0cd479c-74c5-578b-9b2d-372f3fda7053';
-- One local session with no terminal row, its composer released.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '07e20e14-9971-547d-9af3-2458bcc1c30e', 'sessions_http_admission_post_sessions_session_id_release_composer_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', '1c72b397-687e-5c21-8cea-76a73f622060', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

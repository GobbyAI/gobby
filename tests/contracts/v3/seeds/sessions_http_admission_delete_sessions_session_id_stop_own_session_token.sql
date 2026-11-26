-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'ae8eb127-ee73-599e-b151-f79b38935264';
-- One local session with one pending stop signal, cleared.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '6a12193e-76bf-5455-a5be-2fa2319d9e8f', 'sessions_http_admission_delete_sessions_session_id_stop_own_session_token/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'f12bce48-88b2-57f7-82ff-0a9513bb0aa7', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
VALUES ('6a12193e-76bf-5455-a5be-2fa2319d9e8f', 'synthetic', 'Synthetic stop.', '2026-01-01T00:00:00+00:00');

-- One active local session with no terminal context and no terminal row.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '38caf12e-6b3b-5c0e-82d0-032612dbd126', 'sessions_http_admission_post_sessions_session_id_expire_break_glass_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '0c6094da-1e73-5f7c-9101-625589b68866', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';

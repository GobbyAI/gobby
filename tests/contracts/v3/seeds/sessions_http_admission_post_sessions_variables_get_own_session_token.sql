-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '8a536ddf-aa4b-589e-b402-7c241c6ad316';
-- The caller's own session holds the variable the row reads back.
UPDATE session_variables SET variables = '{"_agent_type": "synthetic-caller", "synthetic_flag": true}' WHERE session_id = '8a536ddf-aa4b-589e-b402-7c241c6ad316';

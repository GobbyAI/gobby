-- A live and a revoked API key of the machine owner, listed through the owner's session cookie.
-- The key hashes are the sha256 of labels, not of keys: no plaintext key exists for these rows.
INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label, created_at, revoked_at)
VALUES
  ('6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0301', '20000000-0000-4000-8000-000000000001', '21000000-0000-4000-8000-000000000002', '2245eacf8859a2aa8b4c8ed07ea17fa9a5ee17528c63cfe4f0e2c6ff9d45485e', 'liv1', 'Synthetic live key', '2026-01-01T00:00:00Z', NULL),
  ('6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0302', '20000000-0000-4000-8000-000000000001', '21000000-0000-4000-8000-000000000002', '75e84c7eac474b8bf2c22b7839b0de95b5977234caa67365b8c054a0a11b702e', 'rvd1', 'Synthetic revoked key', '2026-01-01T00:00:01Z', '2026-01-02T00:00:00Z');

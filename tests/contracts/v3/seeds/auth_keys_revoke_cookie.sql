-- One live API key of the machine owner, revoked through the owner's signed-in session cookie.
-- The key hash is the sha256 of a label, not of a key: no plaintext key exists for this row.
INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label, created_at)
VALUES
  ('6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0101', '20000000-0000-4000-8000-000000000001', '21000000-0000-4000-8000-000000000002', '070e937996aeb5aaf9cd57005630a68919f644498da487ad278a41d5ad564bc7', 'rvk1', 'Synthetic revoked-by-owner key', '2026-01-01T00:00:00Z');

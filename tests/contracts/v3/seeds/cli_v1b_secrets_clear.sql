-- The cli_v1b secrets fixture with no family secret. The envelope key material stays as the
-- family daemon wrapped it at start: the sealed CLI home holds that daemon's envelope key, so a
-- CLI verb that stores or re-wraps unwraps the daemon's own envelope.
DELETE FROM secrets WHERE name LIKE 'cli\_v1b\_%';

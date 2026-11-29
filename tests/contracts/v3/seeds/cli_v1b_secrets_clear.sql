-- The cli_v1b secrets fixture with no family secret and no envelope key material. The family
-- daemon wraps its envelope with the key file in its own home, which the CLI home does not
-- hold, so a CLI verb that stores or re-wraps starts from a hub whose envelope it initializes
-- itself, as on a first install.
DELETE FROM secrets WHERE name LIKE 'cli\_v1b\_%';
DELETE FROM secret_key_material;

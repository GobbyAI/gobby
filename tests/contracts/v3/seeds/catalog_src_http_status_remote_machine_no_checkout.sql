-- A second machine owned by the seeding machine's owner.
INSERT INTO machines (id, owner_user_id)
SELECT 'db4f36f2-db3b-5c79-8afa-dc0376aae51e', owner_user_id FROM machines
WHERE id = (SELECT machine_id FROM project_checkouts WHERE project_id = '9f5f1ab2-9ff7-55b5-9186-dbf74e8da8af');

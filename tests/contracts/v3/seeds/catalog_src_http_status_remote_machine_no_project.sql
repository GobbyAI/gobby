-- A second machine owned by the seeding machine's owner.
INSERT INTO machines (id, owner_user_id)
SELECT '69a93bdf-02f4-5003-be6b-59ebc9c9dfae', owner_user_id FROM machines
WHERE id = (SELECT machine_id FROM project_checkouts WHERE project_id = 'd332b2b0-d3f5-522b-8f3f-6858590addd3');

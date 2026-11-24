"""Worker side of the Rust periodic driver (R4-20, R4-21, R4-45).

``runtime`` holds the per-generation ``AttemptRunner`` and the three ``periodic.*`` op
functions, ``schedule`` the first-run rules and segment plans, and ``steps`` the group table.
"""

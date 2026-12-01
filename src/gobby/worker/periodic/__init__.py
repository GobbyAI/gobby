"""Worker side of the Rust periodic driver.

``runtime`` holds the per-generation ``AttemptRunner`` and the three ``periodic.*`` op
functions, ``schedule`` the first-run rules and segment plans, and ``steps`` the group table.
"""

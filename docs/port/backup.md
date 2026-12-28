# Cutover backup: one hub dump, restore-tested (ruling 36)

Ruling 36 replaces the rollback guarantee with one hard requirement: tasks and memories are never
lost. Josh, 2026-11-23: "A full Postgres hub dump is sufficient to back up tasks and memories."

**Owner:** the port session (gobby#22918). It is the only session that cuts over.
**When:** step (4) of every cutover, before the cut's first restart. It runs again before any
later schema step in the same cut.
**Rule:** a cut whose restore test fails does not start, and a later schema step in it does not
run.

No new code is needed. Every command below already exists. `gobby hub-backup` stays each cut's
all-store backup (Qdrant, FalkorDB, files_home and volumes). Its own restore check runs in a
disposable container and never on 127.0.0.1:60892.

## Worktree code-index collections

Hub backup omits logical Qdrant snapshots for code-index collections owned by registered
worktrees. The manifest lists them by name and reason under `stores.qdrant.details.skipped_collections`.
It records unresolved code collections under `unresolved_code_collections` and snapshots
and verifies those collections along with registered project and non-code collections.
The cold volume archive still contains the full Qdrant volume.

Recover PostgreSQL only through `gobby hub-backup restore`, which also restores the hub's files.
Cold PostgreSQL archives retain source password verifiers. See the
[disaster recovery guide](../guides/cli-commands.md#hub-backup-disaster-recovery).

To recover the cold Qdrant and FalkorDB volumes, unpack their `volumes/*.tar.gz` archives into
empty target volumes with the target services stopped. The complete Qdrant volume includes
worktree collections. For logical Qdrant recovery, upload the snapshots listed in
`stores.qdrant.details.collections` to the destination collections using Qdrant's snapshot
recovery endpoint, as the verifier does with disposable collections. For logical FalkorDB
recovery, stage `falkordb/dump.rdb` as `dump.rdb` in the target data directory before starting
FalkorDB so it loads the saved graphs.

If logical Qdrant recovery leaves a worktree collection missing, rebuild it with
`gcode vector rebuild --full --project <worktree-path>`. If PostgreSQL lacks the worktree's
index facts, run `gcode index --full --project <worktree-path>` first.

## Backup verification failures

A verification failure exits nonzero and reports the retained path beside the requested
output directory. The directory name includes `unverified` and the failed check. Use
`manifest.unverified.json` to identify the checks that passed and find the source facts
and checksums for inspecting the staged artifacts or verifying them again.

## Names

- `TS`: the UTC time at the start, as `YYYYMMDDTHHMMSSZ`.
- `D`: `~/.gobby/backups/cutover/$TS/`, created with mode 700. It sits beside the cut's
  hub-backup output and is kept.
- `S`: the scratch database `gobby_cutover_restore_$TS` on the isolated test server
  127.0.0.1:60892 (container `gobby-postgres-test-1`). It never collides with the test
  harness's swept names (`gobby_test_*`, `gobby_harness_*`, `gobby_gcode_test_v*`).
- `S` is never `gobby_test`, which workers' pytest runs use. No restore test ever targets the
  daemon's hub on 60891.
- The five tables: `tasks`, `task_dependencies`, `task_comments`, `memories` and
  `memory_crossrefs`.

## Procedure

0. **Preflight.**
   - Run `docker compose -f docker-compose.test.yml up -d --wait`.
   - Run `docker exec gobby-postgres-test-1 df -B1 /var/lib/postgresql` and record the free
     space. The server keeps its data on a 3 GB tmpfs (`docker-compose.test.yml:26-27`).
     Workers' test databases share it, so stop if less than 1.5 GB is free.
1. **Snapshot.** Open one repeatable-read transaction on the live hub and export its snapshot.
   The daemon stays up.
   - Run, in the background, `{ echo "BEGIN ISOLATION LEVEL REPEATABLE READ;"; echo "SELECT
     pg_export_snapshot();"; sleep 1800; } | docker exec -i gobby-postgres psql -U gobby -d gobby
     -At > $D/snapshot.txt`. Keep it running until step 3 ends: the snapshot lives only while
     this transaction is open.
   - Once `$D/snapshot.txt` holds one id after the `BEGIN` line, set `SNAP` to that id.
2. **Counts at dump time.** Read the five counts in the same snapshot: `docker exec
   gobby-postgres psql -U gobby -d gobby -At -c "BEGIN ISOLATION LEVEL REPEATABLE READ" -c "SET
   TRANSACTION SNAPSHOT '$SNAP'" -c "SELECT (SELECT count(*) FROM tasks), (SELECT count(*) FROM
   task_dependencies), (SELECT count(*) FROM task_comments), (SELECT count(*) FROM memories),
   (SELECT count(*) FROM memory_crossrefs)" -c "COMMIT" > $D/counts.live`.
3. **Dump.**
   - Run `docker exec gobby-postgres pg_dump -U gobby -d gobby -Fc --no-owner --snapshot=$SNAP >
     $D/gobby.dump`. Apart from `--snapshot`, this is the command `gobby postgres backup` runs
     (`src/gobby/cli/postgres_backup.py:196-223`).
   - The dump and the counts of step 2 read the same snapshot, so they describe the same rows.
   - Then end the step 1 transaction (stop its background job), and run `shasum -a 256
     $D/gobby.dump > $D/SHA256SUMS`.
4. **Table of contents.**
   - Run `docker cp $D/gobby.dump gobby-postgres-test-1:/tmp/cut.dump`. `-L` needs a seekable
     file, so copy the dump rather than piping it.
   - Run `docker exec gobby-postgres-test-1 pg_restore --list /tmp/cut.dump > $D/toc.full`.
   - Write `$D/toc.sel` from it:
     - comment out every `TABLE DATA` line except those for the five tables;
     - comment out every `FK CONSTRAINT`, `POLICY` and `ROW SECURITY` line.
   - Every other schema object stays, including functions that generated columns need, such
     as `memories_tags_to_text`.
   - When the preflight free space exceeds twice the dump's restored size, use `toc.full`
     unchanged and restore the whole dump.
   - `docker cp` the chosen file to `/tmp/cut.toc`.
5. **Restore.**
   - Run `docker exec gobby-postgres-test-1 createdb -U gobby_test $S`.
   - Then run `docker exec -e PGOPTIONS='-c event_triggers=off' gobby-postgres-test-1
     pg_restore -U gobby_test -d $S --no-owner --no-acl --exit-on-error -L /tmp/cut.toc
     /tmp/cut.dump`.
   - The `PGOPTIONS` value matches `src/gobby/cli/postgres_backup.py:44`.
6. **Compare.** Read the five counts in `$S`. The test passes when:
   - every step exited 0;
   - each restored count equals that table's count in `$D/counts.live` (step 2).
7. **Clean up.**
   - Run `docker exec gobby-postgres-test-1 dropdb -U gobby_test --force $S`.
   - Remove `/tmp/cut.dump` and `/tmp/cut.toc` in the container.
   - Confirm that `$S` is gone and that the tmpfs free space is back to its preflight value.
8. **Record.**
   - Write `$D/RESULT.txt` with:
     - `TS`;
     - the dump's size and sha256;
     - `SNAP`, and the live and restored counts;
     - which table of contents was used;
     - PASS or FAIL.
   - Name the result in the cut's step (4) report.

On a FAIL, rerun from step 1 once. A second FAIL is real, and the cut does not start. If step 1's
transaction ended before the dump finished, `pg_dump --snapshot` fails, and that is a FAIL too.

## Known gates

- **Database-write rule.** The bundled rule `direct-database-write-authority` refuses `psql`,
  `createdb`, `pg_restore` and `dropdb` unless the caller is the operator's terminal or holds
  `write_database_directly`. That includes calls through `docker exec`. `pg_dump` is not
  refused. Before step 1, the owner checks the installed rule row (AGENTS.md rule 8), then
  either holds that capability or toggles the rule off for steps 1-7 and back on after.
- **First run.** The `toc.sel` filter has not been run yet. It needs one dry run, off-cut,
  before CP-RUNNER-CUT. The dry run checks:
  - whether other entry types, such as event triggers or publications, also need commenting
    out;
  - how much tmpfs space the selected data takes;
  - how long the procedure runs.
- **Restoring for real.** A restore of this dump into the live hub is an unrehearsed recovery.
  It runs only on Josh's word (ruling 36). See the next section: a restore alone would undo
  every task and memory change made after the dump. Its steps 2-7 write only staging
  databases, so the same dry run can rehearse them with this dump as `D1` and a later dump as
  `D2`, if the hub server has the space.

## Recovery that keeps tasks and memories

The hub goes back to the cut's dump (`D1`) for every table except the five, which take their
state at the moment of the failure. Inserts, updates and deletes made to tasks and memories
after `D1` all survive. Nothing here has been rehearsed. It runs only on Josh's word.

The recovered hub is built and verified in a staging database first. The live `gobby` database
is not written until step 8, and then only by a rename. Each refusal below stops the recovery
with the daemon stopped and `D1`, `D2` and the live hub kept as they are.

Two staging databases sit on the hub's own server (container `gobby-postgres`), beside `gobby`:
- `R`, `gobby_recovery_$TS`, which becomes the recovered hub;
- `R2`, `gobby_recovery_d2_$TS`, a full restore of `D2`.

1. **Dump the hub as it stands.** Stop the daemon. Take `D2` by steps 1-3 into a new
   directory; with the daemon stopped, nothing writes during it. If the hub cannot be dumped,
   a lossless recovery is not possible: stop and tell Josh.
2. **Check space.** Run `docker exec gobby-postgres df -B1 /var/lib/postgresql/data`, and read
   `SELECT pg_database_size('gobby')`. Go on only when the free space exceeds twice that size.
3. **Restore `D2` into `R2` and fingerprint it.**
   - Copy `D2` into the container as `/tmp/d2.dump`. Run `createdb -U gobby $R2`, then
     `pg_restore -U gobby -d $R2 --no-owner --no-acl --exit-on-error /tmp/d2.dump`, with
     `PGOPTIONS='-c event_triggers=off'` as in step 5.
   - In `R2`, the five counts must equal `D2`'s `counts.live`.
   - Record for each of the five tables
     `SELECT count(*), md5(string_agg(t::text, E'\n' ORDER BY t::text)) FROM <table> t`.
   - `R2` is only read from, so it needs no owners or grants.
4. **Restore `D1` into `R` with its owners and grants.** `R` becomes the production database,
   and the schema carries runtime grants, for example `USAGE` on schema `gobby_agent_auth` for
   `gobby_daemon_runtime` (`crates/gcore/assets/schema/baseline.sql:5990`).
   - Create `R` with the live hub's owner: `createdb -O <owner of gobby> $R`.
   - Copy the database-level state from `gobby` to `R`. A dump without `--create` does not
     carry it. For each row of `pg_db_role_setting` for `gobby`, run the matching `ALTER
     DATABASE $R SET ...` or `ALTER ROLE <role> IN DATABASE $R SET ...`. For each grant in
     `gobby`'s `datacl`, run the matching `GRANT ... ON DATABASE $R`.
   - Run `pg_restore -d $R --exit-on-error /tmp/d1.dump`, with `PGOPTIONS='-c
     event_triggers=off'`. Leave out `--no-owner` and `--no-acl`, so every owner, grant and `PUBLIC`
     revocation (`baseline.sql:5988-6004`) is restored, and run it as a role that may set every owner, such as the server's superuser.
     The dry run names that role.
   - Before an owner-preserving restore of schema 516 or later onto a new PostgreSQL server,
     create `gobby_code_fence_reader` with `NOLOGIN NOSUPERUSER NOINHERIT NOCREATEROLE
     NOCREATEDB NOREPLICATION NOBYPASSRLS` and no role memberships in either direction.
5. **Replace the five tables' data in `R` with `D2`'s, in one transaction.**
   - Render the selected data to a file first, and nothing else yet: `docker exec
     gobby-postgres pg_restore --data-only -t tasks -t task_dependencies -t task_comments -t
     memories -t memory_crossrefs <-t for each sequence those tables own> -f /tmp/d2-data.sql
     /tmp/d2.dump`. The dry run lists the owned sequences.
   - Go on only when that command exited 0 and `/tmp/d2-data.sql` holds one `COPY` block for
     each of the five tables.
   - Write `/tmp/d2-apply.sql` in the container: the line `SET session_replication_role =
     replica;`, then `DELETE FROM memory_crossrefs; DELETE FROM memories; DELETE FROM
     task_comments; DELETE FROM task_dependencies; DELETE FROM tasks;`, then `\i
     /tmp/d2-data.sql`.
   - Run `docker exec gobby-postgres psql -X -U gobby -d $R -1 -v ON_ERROR_STOP=1 -f
     /tmp/d2-apply.sql`. Any error rolls the deletes and the table data back together; that
     includes a column mismatch when the cut's schema step changed one of the five tables.
     The sequences' `setval` calls are not transactional, but they only advance, and a rerun
     sets them again.
6. **Reconcile references across the boundary, in `R`, in one `psql -1 -v ON_ERROR_STOP=1`
   transaction.** `replica` mode skipped foreign-key checks, so rows on either side of the
   boundary can now point at a missing row. List every foreign key of `R` (`pg_constraint`,
   `contype = 'f'`) whose table or referenced table is one of the five, and treat its orphans
   by direction:
   - **Outward**, where a row of the five references another table (for example
     `tasks.created_in_session_id` to `sessions`, or `memories.project_id` to `projects`). The
     missing parent was created after `D1`, so it is copied from `R2`, together with every
     missing row it needs in turn (a missing session can need a missing project).
     - Stage first: for each parent table, stream `R2`'s table with `COPY (SELECT * FROM
       <parent>) TO STDOUT` into a temporary table `CREATE TEMP TABLE rec_<parent> (LIKE
       <parent>)` in `R`.
     - Compute the whole missing-parent set from those staged copies: the referenced rows
       that `R` lacks, then the rows those rows reference that `R` lacks, until a pass adds
       nothing. `D2` was consistent, so every such parent exists in `R2`.
     - Insert the set only after it is complete, parents before children: order its tables
       by the foreign keys among them, after `SET CONSTRAINTS ALL DEFERRED`. Most baseline
       foreign keys are `DEFERRABLE`, and the parents-first order covers the 39 that are not
       (for example `agent_runs_machine_id_fkey`). A cycle among non-deferrable keys refuses.
   - **Inbound**, where another table's row references one of the five (for example
     `agent_runs.task_id` to `tasks`). The missing parent was deleted after `D1`. Apply that
     foreign key's own `ON DELETE` action, as the live hub did:
     - `SET NULL` sets the column to null (`agent_runs.task_id`, `worktrees.task_id`);
     - `CASCADE` deletes the child rows (`session_tasks`, `checkpoints`), and their own
       cascades follow;
     - `NO ACTION` or `RESTRICT` refuses.
   - Foreign keys between two of the five need nothing: `D2` holds them consistent.
   - Record the rows each action copied, nulled or deleted.
7. **Verify `R`.**
   - The five counts and fingerprints in `R` must equal `R2`'s from step 3. Step 6 writes no
     row of the five: an outward fix inserts parents in other tables, and an inbound fix
     changes only other tables' rows.
   - For every foreign key in `R`, count the child rows with no parent row. Every count must
     be 0.
   - Grants match. For every role named in an owner or ACL of `gobby`, and every table,
     sequence, function and schema present in both `gobby` and `R`, the results of
     `has_table_privilege`, `has_sequence_privilege`, `has_function_privilege` and
     `has_schema_privilege` for each privilege must be equal in the two databases. So must
     their `pg_db_role_setting` rows and `datacl`. A difference is allowed only on an object
     the cut's own schema step changed, and each one is listed.
   - It works for the daemon's role, without writing `R`. No daemon starts on `R` before the
     swap, because daemon startup opens a read-write connection and applies the schema
     (`crates/gdaemon/src/startup/hub.rs:271-297`). Instead, connect to `R` as the role the
     live daemon connects as, and in one `BEGIN READ ONLY` transaction read one row of each of
     the five tables, `sessions` and `projects`. Then `ROLLBACK`. Every read must succeed.
     Schemas the role reaches only through functions, such as `gobby_agent_auth` (`USAGE`
     and `EXECUTE`, with no table `SELECT`), are covered by the privilege matrix above.
   - These checks are the last access to `R` before the swap. If anything writes `R` after
     them, run all of step 7 again.
   - Any failure is reported to Josh, the live hub stays as it is, and the daemon stays
     stopped until he rules.
8. **Swap.** On database `postgres`, end any connection to `gobby` or `$R` with
   `pg_terminate_backend`. Then run both renames in one transaction, so that a failure of
   the second leaves the name `gobby` on the original database: `psql -X -d postgres -1 -v
   ON_ERROR_STOP=1 -c "ALTER DATABASE gobby RENAME TO gobby_failed_$TS; ALTER DATABASE $R
   RENAME TO gobby;"`. The failed hub is kept until Josh says to drop it.
9. **Serve.** Start only a daemon generation whose schema matches `R`, which is `D1`'s
   schema: the generation installed before the cut, as Josh's recovery order names it. A
   later generation would apply the cut's schema step to the recovered hub at startup. Then
   drop `R2`, and report the five counts of `D1`, `D2` and
   the hub, and the row counts that step 6 recorded.

Post-dump writes to the other tables (sessions, messages, runs) go back to `D1`, except the
parent rows that step 6 copies so that tasks and memories keep their references. Ruling 36
calls them recoverable or replaceable, and the rest are not re-applied.

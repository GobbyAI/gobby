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
     - comment out every `FK CONSTRAINT` line.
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
  every task and memory change made after the dump.

## Recovery that keeps tasks and memories

The hub goes back to the cut's dump (`D1`) for every table except the five, which take their
state at the moment of the failure. Inserts, updates and deletes made to tasks and memories
after `D1` all survive. Nothing here has been rehearsed. It runs only on Josh's word, and each
refusal below stops it with the daemon stopped, `D1`, `D2` and the hub kept as they are.

1. **Dump the hub as it stands.** Stop the daemon. Take `D2` by steps 1-3 into a new
   directory; with the daemon stopped, nothing writes during it. If the hub cannot be dumped,
   a lossless recovery is not possible: stop and tell Josh.
2. **Test `D2` and fingerprint it.** Run steps 4-6 for `D2` into scratch database `S2`, and
   keep `S2` (skip step 7). In `S2`, record for each of the five tables
   `SELECT count(*), md5(string_agg(t::text, E'\n' ORDER BY t::text)) FROM <table> t`.
3. **Restore `D1`** into the live hub, as Josh's recovery order says.
4. **Replace the five tables' data with `D2`'s, in one transaction.**
   - Copy `D2` into the hub container as `/tmp/d2.dump`.
   - Render the selected data to a file first, and nothing else yet: `docker exec
     gobby-postgres pg_restore --data-only -t tasks -t task_dependencies -t task_comments -t
     memories -t memory_crossrefs <-t for each sequence those tables own> -f /tmp/d2-data.sql
     /tmp/d2.dump`. The dry run lists the owned sequences.
   - Go on only when that command exited 0 and `/tmp/d2-data.sql` holds one `COPY` block for
     each of the five tables. A failed or truncated render stops here, before any row is
     deleted.
   - Write `/tmp/d2-apply.sql` in the container: the line `SET session_replication_role =
     replica;`, then `DELETE FROM memory_crossrefs; DELETE FROM memories; DELETE FROM
     task_comments; DELETE FROM task_dependencies; DELETE FROM tasks;`, then `\i
     /tmp/d2-data.sql`.
   - Run `docker exec gobby-postgres psql -X -U gobby -d gobby -1 -v ON_ERROR_STOP=1 -f
     /tmp/d2-apply.sql`. Any error rolls the deletes and the table data back together; that
     includes a column mismatch when the cut's schema step changed one of the five tables.
   - The sequences' `setval` calls are not transactional, so a rollback leaves them at `D2`'s
     values. Sequences only advance, so `D2`'s values are at least `D1`'s and no restored id
     can collide; a rerun sets them again.
5. **Verify before the daemon serves.**
   - On the hub, the five counts and fingerprints of step 2 must match exactly.
   - `session_replication_role = replica` skipped foreign-key checks, so check them now: for
     every foreign key whose table or referenced table is one of the five (`pg_constraint`,
     `contype = 'f'`), count the child rows with no parent row. Every count must be 0. Nonzero
     counts are reported to Josh, and the daemon stays stopped until he rules.
6. **Serve.** Start the daemon only after step 5 passes. Then drop `S2`, and report the five
   counts of `D1`, `D2` and the hub.

Post-dump writes to the other tables (sessions, messages, runs) go back to `D1`. Ruling 36
calls them recoverable or replaceable, and they are not re-applied.

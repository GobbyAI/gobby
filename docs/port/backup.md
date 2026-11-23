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
1. **Counts before.** Read `count(*)` of each of the five tables on the live hub. The daemon
   stays up.
2. **Dump.**
   - Run `docker exec gobby-postgres pg_dump -U gobby -d gobby -Fc --no-owner > $D/gobby.dump`.
     This is the command `gobby postgres backup` runs (`src/gobby/cli/postgres_backup.py:196-223`).
   - The dump is one MVCC snapshot, so it is safe with the daemon running.
   - Then run `shasum -a 256 $D/gobby.dump > $D/SHA256SUMS`.
3. **Counts after.** Read the five counts again.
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
   - each restored count lies between that table's count from step 1 and its count from
     step 3. Writes continue while the dump runs, so exact equality is not required.
7. **Clean up.**
   - Run `docker exec gobby-postgres-test-1 dropdb -U gobby_test --force $S`.
   - Remove `/tmp/cut.dump` and `/tmp/cut.toc` in the container.
   - Confirm that `$S` is gone and that the tmpfs free space is back to its preflight value.
8. **Record.**
   - Write `$D/RESULT.txt` with:
     - `TS`;
     - the dump's size and sha256;
     - the three sets of counts;
     - which table of contents was used;
     - PASS or FAIL.
   - Name the result in the cut's step (4) report.

On a FAIL, rerun from step 1 once. A second FAIL is real, and the cut does not start.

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
  It runs only on Josh's word (ruling 36). Every write after the dump is lost.

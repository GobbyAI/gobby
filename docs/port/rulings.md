# Operator decisions for the 1.0 chunk map (2026-11-03, Josh, session gobby#19401)

Source: AskUserQuestion answers and chat messages in session gobby#19401.

1. No gobby-plan and no plan mode. The deliverable is a chunk map that ultracode can execute:
   each chunk is one Gobby task whose description is a self-contained brief.
2. Order: migrate away from the Python daemon first (runner-first; Rust owns the daemon
   process), so route families become libraries of the Rust daemon. Hub/node stays in scope.
3. Chunk sessions run locally with the hub, as default Gobby agents (the `default`
   definition), so runbook policies do not restrict them while they work.
4. Port branch: Josh will "probably start branch 0.9.0 when all the friction work is done";
   Claude creates a worktree off 0.9.0. Chunks land on 0.9.0, not 0.5.0.
5. One approval for the whole chunk map. Each chunk's workflow runs its own
   debt-not-to-port pass and adversarial design and code review (replaces the 10-24
   per-family approval stop for this port).
6. Before the port starts: wrap up #24238 (decision classifier adapter), #23591 (provider
   quota and usage ledger), #24821 (terminal and client), #24820 (code index), and the
   current worktrees (22 open on 2026-11-03). After the start, Python changes are limited
   to bug fixes and friction work.
7. Tests are rewritten from contracts, not translated (heavy test debt).
8. The tmux purge (#25486) is happening now on 0.5.0. It belongs to the start gate, so no
   0.9.0 chunk carries tmux.
9. R7 and other transitional mechanism: "I just want to get this done/away from python as
   efficiently and correctly as possible." Keep transitional machinery only where it is
   the cheapest way to keep correctness evidence at each chunk boundary.
10. Coordinator gobby#19309 relayed Josh's ruling (2026-11-03): no new tasks or scope
    additions until the friction queue is done. The chunk map is designed now, read-only;
    creating chunk tasks waits for Josh's map approval and his word on that ruling.

11. Cutover ownership (Josh, 2026-11-03 ~18:00 CT): "we're not building this with runbook
    agents, so a default agent (like you) would handle it". The cutover and any promotion are
    chunk work for a default-agent session, not the Release Manager seat (memory 928706b3 is
    about the runbook fleet).
12. Comms (Josh): "I don't know if those work. The goal is to have a unified gobby-comms
    interface that works with Telegram, Slack, Teams, email, SMS, iMessage, etc. Not sure what
    gobby_chat is or how it's used currently. Might be legacy code." The Rust target is one
    adapter contract for every channel. Whether each Python adapter works is unknown, so each
    one is verified before it can serve as an oracle.
13. Discord (Josh): "Discord if we can make it work, otherwise defer to after 1.0."
14. Deletion, checkpoints and rollback (Josh): "Yes, it can be deleted in one go, or we can
    strangler fig it. Setting checkpoints during development is probably a good idea, especially
    after we port the daemon runner, the mcp proxy, and the first family. My idea was that each
    route family would be its own rust binary or library, with gcore being the main library.
    Take gtask for example: Suppose we make an update to gtask that breaks it. We should have the
    previous version as a backup binary that we can roll back to and fix if needed."
    - FINAL (Josh, ~18:35-18:45 CT, three messages): "By checkpoints I mean we pause and check
      that we're going in the right direction. Once we build one route family that will serve as
      the template for others, for example." Then: "Checkpoints are review pauses, then cutover
      as you described above." Then: "Not a single end-of-port cutover."
      - Each checkpoint is a review pause (a go/no-go direction check with Josh) followed by a
        live cutover of what that stage built: promote binaries built from 0.9.0 (generation
        kept), flip the stage's runner or families to native, restart outside quiet hours with a
        global announcement, a bounded live observation window with named rollback triggers,
        and a rehearsed rollback.
      - Named checkpoints: after the daemon runner, after the MCP proxy, and after the first
        route family (the template for the rest); later ones per wave as the map proposes.
      - Settled item 15 and the R7 row are revised: promotion happens at checkpoint cutovers.
        There is no merge into 0.5.0 (ruling 15).
      - Python deletion: in one go at the end, or strangler; both are acceptable.
    - Per-family rollback (the gtask example) is an architecture requirement for the cutover and
      later. Proposed D36: families are library crates on gcore inside one gdaemon; promotion
      keeps the previous binary generation; a rollback verb restores it. Neither exists today
      (bin_set_coherence.py:88-153 replaces in place). Per-family processes rejected for 1.0:
      hot paths would cross IPC, and single-owner state would need a distributed owner. Awaiting
      Josh at map approval.
15. Branching (Josh, ~18:36 CT): "we're not merging back into 0.5.0. 0.9.0 will become the new
    working branch we'll merge into, and you'll be working in a worktree like 0.9.0-rust".
    - 0.9.0 becomes the integration branch: project_policy's integration branch moves, and the
      main checkout sits on 0.9.0.
    - Port sessions work in worktrees off 0.9.0 (named like 0.9.0-rust) and land each chunk into
      0.9.0 with land_commit. Close gates and blocked_by readiness work unchanged.
    - D1 is resolved with no code change, so options A and B and the start-gate item drop. The
      0.5.0 merge-forward step drops too.
    - The consequence is lost isolation: the live Python daemon runs from the 0.9.0 main checkout,
      so every port chunk must keep it working. That means no template moves or edits until
      retirement, and port migrations or schema inputs must not break the restart and cutover
      preflight (schema identity, `gdaemon schema plan`, installed set); verify how that
      preflight treats checkout schema inputs newer than the installed gdaemon. CI triggers
      must cover 0.9.0 (ci.yml:3-5, rust-ci.yml), and Python edits stay inert under D4.

16. The runner is a firm switchover (Josh, 2026-11-03 ~19:15 CT, two messages): "I think the
    runner needs to be a firm switchover. Either it works, it works enough that we can debug it,
    or we roll back to python and reassess." Then: "When we move the runner off python I want to
    be off the python runner for the remainder of the build."
    - CP-RUNNER's cutover is one-way. Its window ends in one of three outcomes:
      - it works;
      - it works well enough to debug, so the session stays on the Rust runner and fixes forward;
      - or it rolls back to the Python runner (the pinned pre-cutover generation), and Josh
        reassesses before any retry.
    - The runner gets no dual mode and no runtime runner switch. Ruling 9 stands for the runner,
      and R1 stays reduced. Before CP-RUNNER, R0-R6 land dormant through code defaults, and
      CP-RUNNER-CUT's own commit activates the Rust runner.
    - Once the window closes with the first or second outcome, the Python runner is retired for
      the rest of the build. Its launch path is removed, and every later rollback target is a
      Rust-runner generation. Python domain services keep running as a worker under the Rust
      runner until their families port.
    - Consequence: CP-RUNNER must cover the whole runner before CP-MCP and the first family,
      because nothing can fall back to the Python runner afterward. The whole runner is R0-R6:
      startup, readiness, recovery, periodic work, service lifecycle, shutdown and restart.
      Dependencies that put R2-R6 after A1 or Stage 2 are moved; for example, R4's native
      rotate_due registration moves into A1-RUNTIME.
    - During fix-forward, the rollback target is the pinned pre-cutover generation, never only
      the previous generation, because fix-forward promotions would push the previous one out.
    - Claude's default, not part of the ruling: apply the same three-outcome window and pinned
      target to every checkpoint cutover. Prefer code-default dormancy plus generation rollback
      over runtime switches everywhere; this is the least mechanism, and it matches Josh's gtask
      example ("the previous version as a backup binary").

17. Database backup at every Rust cutover (Josh, 2026-11-03 ~19:20 CT): "each rust cutover should
    include a database backup, in case we're making changes that can't be easily rolled back (like
    removing a lot of dead tables/columns from the database found as tech debt during the port)".
    - Every cutover chunk takes a verified backup of the hub database, plus any other datastore its
      changes touch. The backup comes before any migration or activation, and the rehearsal proves
      the restore.
    - It also allows destructive schema cleanup during the port. Dead tables and columns found as
      port tech debt can be dropped at a cutover instead of waiting for a post-port cleanup.
    - Claude's reading, not Josh's words: "dead" means that nothing reads or writes the table or
      column in the new generation, in the pinned rollback generation, or in Python while Python
      exists. A drop like that keeps the generation rollback valid.
    - A change that the pinned generation cannot run on makes the backup restore the rollback, and
      that restore loses every write made after the backup. The cutover names such a change as an
      irreversible step, and Josh gives his go for it in the review.
    - D22 changes from "expand-only until after the final window" to:
      - expand-only by default;
      - drops of verified-dead tables and columns allowed at a cutover, under its backup;
      - any other destructive change named as an irreversible step in the review packet.

- CONFIRMED (Josh, ~19:25 CT, "I agree with those"). These are now rulings, not Claude's
  defaults:
  - every checkpoint cutover gets the three-outcome window and a pinned pre-cutover generation;
  - dormancy works through code defaults plus generation rollback, with no runtime switches;
  - ruling 17's reading: "dead" means unused in the new generation, the pinned generation and
    Python; any other destructive change is an irreversible step that needs Josh's go at its
    checkpoint review.

- Operator direction on friction #25639 (Josh, ~19:55 CT): "I talked to 19309 about your friction.
  We're working on it. Trying to make default agents fairly unrestricted and handoff should never
  apply to subagents."
  - Josh and coordinator gobby#19309 own #25639. This session does not work on it.
  - For the map: chunk sessions are default agents (ruling 3), so the protocol preamble states
    policy only (for example, gobby-managed worktrees off 0.9.0, land_commit, the code-reviewer
    seat). It must not encode workarounds for default-agent restrictions, because those
    restrictions are being removed.
  - The "no set_handoff while workflow agents run" rule holds only until #25639 lands. The doc
    names #25639 as a start-gate dependency and does not put the workaround in the briefs.

18. Port machine (Josh, 2026-11-03 ~23:20 CT, direction): "I think when the agents done with all
    these fixes to runbooks etc., I'm going to back up everything and move us to a separate machine
    so this can run without game-goblins. I'll be running two independent gobby installs. I'll
    figure out a way to have the agents communicate over tailscale."
    Consequences Claude raised with Josh (open until he answers; fold into map-v2 after the fix
    agent, as start-gate items plus a topology decision):
    - A restore of everything gives the port machine A's comms bot tokens, webhooks, cron jobs and
      external MCP OAuth (rotating refresh tokens). Scrub or disable them before its first start;
      the comms chunks use test channels there (generalizes lens finding COEX-M3).
    - Identity: the port machine gets a fresh machine id, and its task and session numbering is
      offset after the restore, so a ref such as #25650 or gobby#19309 never names two things.
    - Branch on machine A after the cut: does 0.5.0 freeze (ruling 15), or keep landing fixes that
      must be forward-ported to 0.9.0? Claude's default: freeze, except fixes A needs to keep
      running, each cherry-picked to 0.9.0.
    - Cross-machine agent messaging is hub-node scope (NODEHUB, S4-NODE); any tailscale link built
      before them is a stopgap the port replaces.
    Josh's answer (~23:30 CT): "yes, I'm talking about a stopgap. I'll fork 0.9.0 here under a
    different branch, like 0.9.0-gg. If I have to make any gobby changes here I'll push them to this
    remote branch and you can cherry pick."
    So: the port runs on the new machine on 0.9.0; this machine forks 0.9.0 as 0.9.0-gg at the cut
    (0.5.0 freezes); this machine's gobby fixes are pushed to origin/0.9.0-gg; the port
    cherry-picks them into 0.9.0. Claude's proposed mechanics for the map: cherry-pick with -x;
    every checkpoint review lists pending ones with `git cherry 0.9.0 origin/0.9.0-gg` and picks
    them before its cutover (and on Josh's request in between); a fix to Python that a chunk has
    already ported goes to the owning chunk to port or drop; 0.9.0-gg's own commit that points its
    project_policy integration branch at 0.9.0-gg is never cherry-picked.
    Josh, same exchange: "but that way I can start upgrading gobby on the other machine as your
    fixes go live". Claude's reading (stated back to Josh for correction): the flow is two-way.
    This machine (0.9.0-gg) takes each checkpoint once the port machine closes it with outcome 1.
    Map consequences: an outcome-1 CP-*-CUT tags its activated commit on 0.9.0; every cutover
    recipe is written to replay on any install (its own verified backup, the same migrations,
    promotion and activation); this machine adopts by merging the tag into 0.9.0-gg and replaying
    the recipe. Concern 1 (rollback vs migrations) applies to that replay too.
    Josh: "problem is my commits will collide with gobby tasks on the porting machine". Claude's
    fix (proposed): the auto-linker scans the whole message for [project-#N], project-#N and
    fixes/closes/refs project-#N, validating the project name (src/gobby/tasks/commits.py:578-585),
    and new task and session numbers are MAX(seq_num)+1 per project (storage/tasks/_creation.py:175,
    storage/sessions/_crud.py:262). So, once after the restore and before the port machine creates
    any task or session, an operator SQL update gives one row seq_num 99999 in each table; the port
    machine then numbers from #100000 and no ref from either machine names a task on the other, in
    either direction, merges included. The cherry-pick step also puts the port task's own ref in
    the subject and rewrites this machine's refs to gobby-gg-#N, which the linker skips.
    Josh (~23:45 CT): "why wouldn't I do the offset on the non-port (this machine)? that way we keep
    git continuity on the gobby commits and don't have a massive jump in task numbers?" Claude
    agreed: SETTLED DIRECTION, offset THIS machine (0.9.0-gg), so the port line that becomes 1.0
    keeps natural numbering. Condition: the offset (one row to seq_num 99999 in tasks and in
    sessions, here; SUPERSEDED by item 21: 999999 on placeholder rows, after the backup) runs in
    the same daemon-stop window as the backup that seeds the port machine,
    so nothing is numbered here in between. Cherry-picks still put the port task's ref in the
    subject; this machine's refs (#100000+) can never resolve on the port machine. Disjoint ranges
    also let this machine's tasks be imported into the port DB later.
19. Rollback vs migrations (Josh, 2026-11-03 ~23:57 CT, on concern 1): "We should probably figure
    out a workaround". DIRECTION: build one. Claude's proposal, to fold into map-v2 as a D22
    rewrite plus a small chunk that ships at the first cutover (Josh approves it with the map):
    - Facts checked in code: schema_migrations stores (version, filename, checksum)
      (crates/gcore/src/schema/runner.rs:329; resolve_pending_migrations in runner_plan.rs).
      Destructive migrations already carry the `-- gobby:destructive` directive
      (runner_plan.rs:281). An older binary refuses a newer hub in at least three places:
      gdaemon's start check (crates/gdaemon/src/main.rs:286-291), validate_lineage
      (runner_plan.rs:153-169) and resolve_pending_migrations ("receipt v{version} has no matching
      embedded schema asset"). The chunk inventories every other gate that compares a hub head
      with a binary or pin, the Python restart and cutover preflight included.
    - Expand window: a destructive migration's filename carries a marker as well as the
      directive, and a test enforces the pairing both ways. Every gate accepts a hub head newer
      than the code head when each receipt above the code head has a non-destructive filename and
      each receipt at or below it matches the embedded assets as today. A destructive receipt
      above the head still refuses and is named. No new column is needed.
    - Bootstrap: the tolerance carries no schema step of its own and ships at the first cutover
      (CP-RUNNER-CUT), so its rollback target never meets a newer hub. From then on every retained
      generation tolerates expand steps, so rollback across one is binary-only (plus the
      activation revert of COEX-B1). Drops stay at CP-FINAL-CUT and POST-CLEAN with Josh's go,
      where rollback is that cut's backup restore. The same holds when 0.9.0-gg replays a
      checkpoint.
20. Binary promotion (Josh, ~23:57 CT, on concern 2): "promote binaries on checkpoints right? we
    don't want to run a full rust recompile every time a binary is updated". RULED: promote only
    at checkpoint cutovers (ruling 14 stands). Consequences for map-v2: chunk sessions may be
    spawned agents (start_gate[13] goes); the fix agent's separate per-landing schema steps
    (D22, start_gate[9], the standing go for seven expand steps) fold into the checkpoint
    cutovers: a schema-carrying chunk lands in its checkpoint's cut, before activation and under
    that cut's backup, never between checkpoints and never in a post-activation window.
21. Project rename (Josh, ~23:55 CT): "Should we rename the project here too so commits tasks can
    never collide?" Claude's answer: no. The offset (item 18) already keeps new numbers disjoint
    in both directions; every task numbered before the backup is the same task on both machines,
    so a ref to one linking on both is correct. Rename costs: .gobby/project.json is tracked (name "gobby"),
    so the rename is a 0.9.0-gg commit every cherry-pick must skip and every adoption merge may
    conflict on; AGENTS.md and docs say `[gobby-#NNNNN]`. `gobby projects rename` exists
    (src/gobby/cli/projects.py:281). The port machine needs about 74,000 more tasks to reach
    #100000; for more margin, start this machine at #1000000 with the same one-row step.
    Josh (~00:05 CT 2026-11-04): "we've accumulated 25K over the last year, so 1000000 is probably
    correct". SETTLED: no rename; this machine numbers tasks and sessions from 1000000 (this
    supersedes item 18's 99999). Start-gate recipe, operator only, this machine only:
    1. While the daemon runs, create one placeholder task ("numbering offset marker", closed)
       and open and end one throwaway session. Never re-number an existing row: that changes a
       real task's or session's ref.
    2. Stop the daemon and take the backup that seeds the port machine. The placeholders travel
       with their natural numbers, which is harmless there.
    3. After the backup, set the two placeholders' seq_num to 999999 here. Never before the
       backup: the port machine would inherit the offset.
    4. Start the daemon and confirm MAX(seq_num) is 999999 in both tables for the project.
    Prerequisite on 0.5.0, before step 3 and before the fork so 0.9.0 and 0.9.0-gg both carry
    it (Claude's scan of src, crates and web/src for digit-capped regexes found exactly these):
    - src/gobby/memory/dream/related.py:52 `#(\d{3,6})`, used at :787 to pull task refs from
      memory text: a seven-digit ref is read as its first six digits, which names another task.
    - src/gobby/voice/text_normalizer.py:28 `#(?=\d{1,5}(?!\d))`: refs of six or more digits
      skip the spoken-number rewrite.
    MET (landed) 2026-11-04: #25649 at 82b3f2806d on 0.5.0, closed 00:37 CT by gobby#19309; its
    sweep found no other capped pattern. Live on A from its next daemon start. Recipe additions
    (parent, from code): the placeholder task is a root task and step 3 sets path_cache to
    '999999' with its seq_num; six MAX(seq_num)+1 sites, over tasks and sessions only.
22. Six decisions approved (Josh, Telegram msg 015ab2bb, 2026-11-04 ~14:07 CT, relayed by the
    Orchestrator gobby#19309, message 60fdfca9): "I'm good with your recommendations for the port as
    stated." APPROVED as recommended, in the form the Orchestrator showed him: D53 (gclient config
    get|set in 1.0, chunk V1A); D54 (one listing, gobby nodes list with --release, plus gobby nodes
    update); D55 (release-gclient.yml on gclient-v* tags, release.yml deleted at CP-PREDELETE-CUT
    commit B); D41 (interim Python worker op); D47 (build the fence's 3-file Python half, skip
    #25057's 26 files); D48 (keep /api/files/user-md as a second path until POST-CLEAN). NOT covered,
    still open for the map approval request: D60, D61, D76, D91, D86 (Josh saw D60, D61, D76 and D91
    only as unverified numbers, and D86 not at all), and the later D54 and D55 amendments. #25685 goes
    to the #25662 non-blocking queue under Josh's friction paradigm; #25629 does not act on it.
    Also from Josh via the Orchestrator: no further scratch repos; cherrytest and cpx-probe-tmp stay
    for Josh, because hooks refused the Orchestrator's delete.
23. Map approved (Josh, 2026-11-05 ~09:05 CT, through the Assistant, relayed by the Orchestrator
    gobby#19309, message 9a491ad0): "chunk map is approved, but we can't begin until all worktrees
    except 0.5.0 and wiki are resolved" and "and the tmux purge is complete." The relay names no
    row answered differently, so the approval takes every default (ruling 5). It widens ruling 6's
    worktree condition: every linked worktree counts except 0.5.0 and wiki, whenever it was opened.
    No port work starts and no chunk task is created until the start gate clears.
24. Cut, machines and the tmux purge (Josh, 2026-11-12, in session gobby#19401's own pane). At
    ~10:00 CT: "Ok, I think we're done with as much as we're going to change. Need to update the 1.0
    port plan, update the task list, and prep the backup so we can get everthing off this laptop".
    His answers that day, in order:
    - On the start gate work still open (#25603, #23591, #24821, #24820 and the worktree
      fix/root-review-ci-e2e-25833): "waived, I'm pushing right now, will be a minute".
    - On the tmux purge, which had not run: "I did want to remove the tmux stuff. I thought agents
      were done with that already." On running it as the first port work on 0.9.0: "yeah that's
      fine, we'll leave it as part of the port".
    - On the machines: "I think I'm going to copy to the machine at Game Goblins first, so it can
      run independently. Then I'm going to copy everything to my Omarchy linux box with an AMD 395+
      and 128GB of memory, but for now the plan is port work on this machine, and 0.5.0 with game
      goblins". Later: "the game goblins copy will not be making edits to gobby"; "I really just
      want to set up the port and get it done without it interfering with game goblins' daily
      responsibilities, and I really need to get this on a separate machine so i can just let the
      porting agents work and not get distracted by sidequests."; and "I'm not going to be working
      on game-goblins on the port machine, and I'm not going to be connected to an agent via
      telegram on the game-goblins machine."
    - On the cut: "last push happening now, that will be the version", and "once the push is done,
      I can copy everything over thunderbolt to the macbook pro here at game goblins". That push
      left origin's 0.5.0 at 0256724f1f.
    - On where the chunk tasks are created: "Here, before the backup".
    - On one more piece of port work: "File a task for removing /clear handoffs after we get the move done
      and are working on the port." and "add it to the port work". The task is #25935 (D130).
    The map author's reading, which Josh corrects where it is wrong. 0256724f1f is the cut SHA, and
    nothing lands on 0.5.0 after it, so the commits the start gate planned for 0.5.0 before the cut
    become 0.9.0's first commits. Start gate items 1 and 2 are waived, and ruling 23's worktree
    condition with them. Ruling 8's purge moves onto 0.9.0 as its first chunk, TMUX-PURGE (D129).
    Ruling 18's two machines stay with these roles: P, the port machine, is this laptop now and the
    Linux machine later (D128); A is the Game Goblins MacBook Pro, restored from P's backup, on
    0.5.0 at the cut SHA, where nobody edits gobby. So no 0.9.0-gg branch is forked, A gets no
    policy commit, nothing flows from A to P, and ruling 21's numbering offset is not run unless
    Josh asks (D40). Nothing is scrubbed on either machine; on A the gobby project's seat-launching
    cron jobs and its Telegram channel are disabled before its first daemon start. That evening, on
    the cut: "create branch 0.9.0", then "you push." and "I'd like you to fix the task list for the
    1.0 port before pushing to origin. you have the ability to push to origin on my authorization."
    So 0.9.0 was created at the cut SHA that evening, its first commits and the chunk tasks come
    before its push, and the backup that seeds A is taken after the push, as Josh first answered;
    A's restored hub holds the chunk tasks, idle. Later that evening, on the closure rule that
    refuses a superseded close while a commit is linked (D31): "rule off". The rule is switched off
    for the disposition pass and on again before the push.
25. CI does not gate the port (Josh, 2026-11-13 ~14:00 CT, in session gobby#19401's own pane). On
    the red CI that 0.9.0 inherited at the cut: "why do we care about python ci if we're porting? I
    want to avoid sidequests." Then, to the proposal that CI on 0.9.0 be advisory and a chunk's gate
    be its own local validation: "agreed, we don't worry about CI until we get near the end of the
    port when we're validating it". Then: "do we have a capture of what failed at CI so the porting
    agents can discern whether it's a bad test or bad behavior?" That capture is
    docs/port/ci-baseline-at-cut.md.
    The map author's reading, which Josh corrects where it is wrong. Until the port's final
    validation, a red CI run on 0.9.0 blocks no landing, no close and no cutover, and nobody fixes
    CI as a task of its own. This overrides the map and the protocol wherever they make CI a
    condition: start gate item 9's 'both workflows treated as required' and item 11's 'fixed on
    0.9.0 before the first chunk lands', D34's default, D85, protocol step 8's CI check and each
    cutover's refusal to activate a commit whose CI is red. Their text is not rewritten. A chunk's
    gate is protocol step 6's local validation. A failure listed in the baseline is old; a chunk
    that works in the code behind a listed failure fixes it as found work, and a failure that is
    not listed and that the chunk caused is that chunk's to fix. Josh says when the final
    validation begins.
    Note, 2026-11-15 (a fact, not a ruling). Task #26070 fixed the inherited failures and CI is
    green on 0.9.0 at 050479408a; docs/port/ci-baseline-at-cut.md opens with the runs. Josh pasted
    that task's report into this session and has not changed ruling 25, so it stands as written.
    No listed failure remains, so a red run after 050479408a is judged under the ruling's last
    case, a failure that is not listed.
26. A conversation resumed during a daemon outage (Josh, 2026-11-16 ~08:15 CT, in session
    gobby#19401's own pane). Task #26074 asked him to choose between leaving the behaviour and
    admitting the queued start, and he first agreed to leave it: "your recommendation is sound".
    Then: "Reconsidering. The issue is who or what is going to execute the 2nd resume? What's the
    DX user story there?" The answer was that nobody does and nothing tells the user to. Offered a
    plain line from ghook now and automatic re-registration in the port's hook front door, he
    chose: "let's go with your front-door idea."
    What happens at 7cf05eadb5, traced in the code and not reproduced against a stopped daemon. A
    user resumes a conversation whose row has expired while the daemon is down. The drain archives
    the queued start, because a queued hook never reopens an expired session
    (src/gobby/hooks/replay_fence.py:89-90). The CLI process is new, so ghook holds no session
    credential for it and sends its hooks under the machine key
    (crates/ghook/src/session_binding.rs:52-71). No start pinned it, so each hook is refused with
    403 session_startup_unpinned (src/gobby/hooks/session_claimant.py:397-399). ghook exits 1 with
    a "Daemon error" message on an ordinary hook, 0 for Antigravity, and 2 on a critical hook,
    which for Claude, Codex, Grok and Droid is session start, session end and pre-compact
    (crates/ghook/src/action.rs:314-394; crates/ghook/src/cli_config.rs:32-69). The conversation
    runs without rules, task gates, memory or tracking until that CLI sends another session start.
    The map author's reading, which Josh corrects where it is wrong. HOOK-3, which ports the hook
    claim, builds the recovery: a machine-key hook that is not a start, from a kernel-attested CLI
    that names a conversation with no live row and no pin and whose newest row is expired,
    re-registers that conversation to that CLI where Python refuses it. This is a deliberate
    difference from Python, so HOOK-3 records it as one in its parity evidence. Python and ghook
    are not changed for it before then, and no message is added to ghook. The replay fence keeps
    its policy. HOOK-3's design settles these before it builds:
    - why #25905 made a hook with no pin create nothing, and what the new case leaves of that;
    - the stored owner of the expired row: today only the same process brings a row back, and
      another process replaces an owner only after proving it dead;
    - a resume made inside a CLI that still stores another live row, which today reads as a CLI
      that left the conversation (#26072, #26073);
    - revival refuses a row whose recorded CLI has exited, and the take-over swaps only the pid
      and start time, so ownership and the rest of the terminal context move before the row
      comes back.
27. How the port runs (Josh, 2026-11-16 ~09:20 CT, in session gobby#19401's own pane). Earlier
    he had said "we're not bound by runbooks, and we have the snapshot of the database and the
    code is in github" and "so we can run with minimal friction if it gets the job done. I was
    thinking about letting Fable orchestrate and spawn haiku-5.5-xhigh agents with ultracode".
    Now: "I think I want an Assistant, a default agent running Fable 5.2, and that agent using
    Haiku 5.5 xhigh subagents with ultracode. I need to make sure there isn't any friction from
    runbooks affecting default agents or subagents." After the check below: "I don't need an
    assistant exactly, I just need a default session that isn't Fable that I can get status
    updates from and ask questions", then "over telegram". Then: "could we create a different
    project operating policy for the port based on our discussion?" and, shown its text, "ok
    proceed".
    The map author's reading, which Josh corrects where it is wrong. One default session on
    Fable 5.2 runs the port. It fans work out through the Workflow tool to Haiku 5.5 subagents
    at xhigh effort. A second default session on another model is registered with Telegram. It
    reads tasks, commits and the port session's status line, and passes Josh's questions and
    instructions to the port session with send_message. No runbook, pipeline or spawned seat
    takes part, and no Orchestrator, Triage, Consolidator or Assistant exists. This replaces
    the dispatcher and static seats that docs/port/protocol.md and D116 prescribe; their text
    is not rewritten. The general project operating policy
    (.gobby/workflows/rules/project-operating-policy.yaml, 5.0.0) says so to every default
    session, and its Friction line files nothing under #25603 or #25662 and launches no team.
    What the check found at 7b25460b0d:
    - read and observed: a session whose definition resolves evaluates the mandatory rules
      plus that definition's selectors (src/gobby/workflows/engine/rule_selection.py:110-139);
      the installed default row selects no runbook tag; session gobby#19401, itself default,
      lists none of the 24 runbook-tagged rules as active; the installed tags of two of the 24
      were read;
    - read: a native subagent shares its parent's session, so it meets the parent's rules, and
      the handoff tools are refused to it (rule block-subagent-session-handoff);
    - read: the three scheduled pipelines only wake one live seat of a named type or deliver
      an existing digest file; no seat was live and no session held the Telegram conversation;
    - read, not run: registering a default session with Telegram (the gobby skill's
      references/communications/routing.md), and the wildcard capability passing the
      Assistant's spawner check, which the comment in its definition disagrees with;
    - not observed: several subagents editing and committing in one checkout under one
      session, and the Workflow tool's worktree isolation. The port session tries each on one
      small leaf before fanning out.
28. The port session widens its own fan-out (Josh, 2026-11-18 ~22:35 CT, over Telegram to the port
    session gobby#22918). Asked whether to open several port sessions per wave so that more chunks
    run at once: "Happy to, but I thought you could do that yourself with ultra code."
    The port session's reading, which Josh corrects where it is wrong. The one port session of
    ruling 27 runs every unblocked chunk of a wave at once through the Workflow tool, each chunk in
    its own worktree. Subagents may make the red and green commits inside their chunk's worktree;
    the port session rules, validates and lands. No further port session is opened unless the port
    session asks for one. D23's cap on concurrent chunk sessions does not limit this fan-out; its
    text is not rewritten.
29. No version bump per landing (Josh, same exchange). Asked to drop the per-landing bump: "Yes. I
    thought we fixed that when I ruled that we only care about the version checks during CI."
    The port session's reading, which Josh corrects where it is wrong. A landing on 0.9.0 carries
    no managed-binary version bump, lockfile version entry or managed pin. Each changed managed
    binary is bumped once, in the cutover that promotes it, because the promotion guard needs a new
    version only at promotion. A local hook or land_commit check that still demands a bump per
    commit is friction to switch off or fix. This overrides D39's per-commit bump, protocol step
    8's "lands and bumps" and the protocol's "a landing bumps only gdaemon"; their text is not
    rewritten. AGENTS.md's Architecture Facts paragraph is corrected with this ruling.
30. No observation windows until final validation (Josh, same exchange): "We don't need observation
    windows until after we're done with the port. There are no users except me. We need to be
    agile." Also, ~22:20 CT, on node key storage and keypair ideas: "No side quests until after the
    port."
    The port session's reading, which Josh corrects where it is wrong. A cutover keeps its backup
    (ruling 17), its announcement, its promotion and its rollback recipe. It has no timed
    observation window and no landing freeze for one: work continues once the cutover's smoke
    checks pass. Windows return at the port's final validation, which Josh starts. This overrides
    the window text of rulings 16 and 17 and the map's window hours until he says otherwise; their
    text is not rewritten. Ideas that the port does not need are recorded as found-work lines and
    built after it.
31. Platforms (Josh, 2026-11-18, over Telegram to the port session). ~19:50 CT: "I'd like to be
    compatible with Linux and windows x64 and windows arm". ~19:55 CT: "End product, 1.0 needs to
    work on any os". ~20:00 CT: "Build it like we want compatibility but we can live smoke test
    after the port. Only macOS tests need to pass 100% right now".
    The port session's reading, which Josh corrects where it is wrong. The 1.0 product targets
    macOS, Linux, Windows x64 and Windows arm64. A chunk's gate is green macOS tests. Product code
    is written for the other platforms: no Unix-only assumption without a cfg branch, and every
    contract a chunk freezes is platform-neutral or carries a recorded line per platform. No chunk
    waits on a Linux container run or a Windows proof; each unproven leg is a record line for the
    smoke test after the port. This overrides the map wherever it says Windows is after 1.0
    (docs/port/map-v2.md:685, :3085, :3163); its text is not rewritten.
32. Python flaws and features (Josh, 2026-11-18, over Telegram to the port session). ~13:00 CT:
    "If it's broken python I don't want to spend a lot of time fixing it. I'd rather note the flaw
    and make sure it doesn't carry over to the rust port." ~16:20 CT: "to clarify, if it's a
    feature that doesn't work that doesn't mean cut the feature, it means don't port the bug".
    ~16:40 CT: "Yeah don't cut features without asking". ~17:25 CT: "The port is yours to handle.
    My admonition was on dropping features in gobby."
    The port session's reading, which Josh corrects where it is wrong. A flaw in Python that the
    port replaces is fixed only when the fix is cheap or the flaw is a regression the chunk made;
    otherwise it becomes a debt line that names the defect and what Rust must do. A broken feature
    is still ported, working. No Gobby product feature is dropped or narrowed without asking Josh.
    Port tooling, harness and process decisions are the port session's to rule on and report.
33. Worker and node credentials (Josh, 2026-11-18 ~21:38 to ~22:40 CT, over Telegram to the port
    session). He asked whether the API key is used after the worker handshake and what the hub and
    node do; the port session answered, and he replied "Ok just wanted confirmation". Later: "If I
    ever sell a cloud hosted option I will have nodes on machines I don't control."
    The port session's reading, which Josh corrects where it is wrong. The worker protocol's
    credential covers the handshake only, so R1 keeps the worker channel bound to one connection
    and private to the machine, or adds a per-command credential under a new protocol version.
    That trust model is never reused for a network link. A node sends its API key on every request
    to the hub in 1.0. No chunk freezes a contract that blocks replacing the node credential
    later: the hub derives identity from the credential at one front-door seam, never from the
    request body. Tenant-scoped keys, rotation, a public-CA certificate and keystore storage are
    record lines, built after the port (ruling 30).
34. Push at cutovers (Josh, 2026-11-18 ~14:15 CT, over Telegram to the port session): "we don't
    have to push every few commits. wait until cutovers".
    The port session's reading, which Josh corrects where it is wrong. A chunk lands on local
    0.9.0 with land_commit and is not pushed. 0.9.0 is pushed to origin at each cutover. This
    replaces the push in protocol step 8; its text is not rewritten.
35. Agent tiers and Codex review (Josh, 2026-11-19, over Telegram to the port session): "No, opus
    medium performs better" and "Are you using the codex code-reviewers?"
    The port session's reading, which Josh corrects where it is wrong. Implementer and fix
    agents run Opus 5.5 at medium effort; per-commit verifiers stay Haiku 5.5 at xhigh. Four
    Codex code-reviewer sessions that Josh opened (sol-6.2, medium effort) review every chunk's
    plan, its checkpoints and its final SHA, and no chunk lands before its Codex verdict on the
    final SHA. Implementers record an exact-SHA test attestation and an evidence file for each
    commit they make. This amends ruling 27's Haiku-only fan-out; its text is not rewritten.
36. Fix forward at cutovers (Josh, 2026-11-23 ~11:32 CT, over Telegram to the port session
    gobby#22918). Asked whether to fix forward at cutovers instead of guaranteeing a rollback,
    which drops the schema window and most Compare staging: "I think we fix forward. My biggest
    concern with the database is losing our tasks and memories. Everything else is recoverable
    or replaceable."
    The port session's reading, which Josh corrects where it is wrong.
    - No cutover guarantees, prepares or rehearses a rollback. A cutover that goes wrong is
      fixed forward. Retained generations still exist, because GEN-ROLLBACK landed and keeps
      them at no cost, and V1A still ports gobby rollback as a product verb (ruling 32). A
      restore of a retained generation or of a backup is an unrehearsed recovery that runs
      only on Josh's word. These are dropped from every cutover: the pinned pre-cutover
      generation; the prepared deactivation commit; the rollback rehearsal's restore and
      deactivation legs; outcome 3 as a prepared path; and the rollback recipe of step (9).
    - Kept because they serve more than rollback: GEN-ROLLBACK's hold and the owner-bound
      landing freeze. They serialize promotion and landing during a cut, so no other session
      can promote an activation commit early or land under it (D37). Also kept: the
      activation's forward rehearsal in an isolated home on a fresh database. It promotes the
      reviewed activated build, applies the cut's schema inputs, starts, serves, and reads back
      Python-written and Rust-written rows. Every parity proof, the corpus replay, D13's live
      Compare day and the dormancy proof all stay too.
    - The hard requirement that replaces the guarantee: tasks and memories are never lost.
      Josh, same day, on how: "A full Postgres hub dump is sufficient to back up tasks and
      memories."
      - Before every cutover and before every schema step, the port session takes one full
        pg_dump of the hub.
      - Before the cutover's first restart, it restore-tests that dump into a scratch database
        on the isolated test server 127.0.0.1:60892, and checks that the restored task and
        memory row counts match the live hub's counts at dump time.
      - The scratch database is never the gobby_test database that workers' pytest runs use,
        and no restore test runs against the daemon's hub.
      - That server keeps its data on a 3 GB tmpfs (docker-compose.test.yml:26-27). So the
        restore test keeps every schema object but restores only the task and memory tables'
        data whenever the full data set does not fit.
      - A cutover with a failed restore test does not start.
      - This dump is ruling 17's verified backup for tasks and memories. gobby hub-backup
        still covers the other stores.
      - docs/port/backup.md gives the commands.
    - SCHEMA-WINDOW is not built. Its task #25956 can be withdrawn. CP-RUNNER-REVIEW loses its
      edge to it.
    - Expand-only had two legs. The leg that served rollback goes: a pinned or retained
      generation no longer has to start on the hub. The leg that serves coexistence stays:
      while Python exists, a schema step must not break the live Python daemon, and rows Rust
      writes stay readable by Python (D19). So a destructive step is allowed at a cut, under
      that cut's backup, when nothing live reads the object it changes. Live means Python while
      it exists and the generation being promoted. Ruling 17's "dead" reading loses its
      pinned-generation clause. A destructive step on a table that holds tasks or memories
      still needs Josh's go in the review packet. Schema inputs still land only in a cut's
      step 6, because the installed-identity preflight refuses a checkout pin that differs
      from the installed generation (D22).
    - Compare staging shrinks to what parity needs. D13's live Compare day at CP-TEMPLATE-CUT
      stays. The three native stages after it, reads, writes and close, were staged only to
      keep each rollback small, so they become one cutover.
    - This overrides the following, and their text is not rewritten except where the map
      sweep of task #26118 edits it:
      - ruling 14's "rehearsed rollback", "named rollback triggers" and "generation kept" as a
        rollback target;
      - ruling 16's outcome 3 as a prepared path, and its pinned pre-cutover target;
      - ruling 17's statement that the rehearsal proves the restore, and the pinned
        generation in its "dead" reading, plus the matching clause in its CONFIRMED note;
      - ruling 19 whole: no expand window, no marker pairing and no hub-ahead tolerance;
      - ruling 30's "rollback recipe", which a cutover keeps no longer;
      - D22's expand-only-until-CP-FINAL-CUT, its deactivation commit, and its rollback across
        an expand step;
      - D36 and D38's restore paths as the plan for a broken checkpoint, and D38's statement
        that every retained generation accepts a hub ahead;
      - D37's "rollback restores the pinned generation". Its hold and freeze stay as
        serialization;
      - D19's reason "keeps every retained generation's Python able to start", and its
        deactivation ordering;
      - D129's statement that schema steps after the purge stay expand-only, as AGENTS.md rule
        10 states it;
      - the hold extensions and pins tied to a pinned window in docs/port/protocol.md and in
        every cutover's step (3), (5), (6), (8) and (9).
37. Parallel port sessions (Josh, 2026-11-23 ~11:30 CT, over Telegram to the port session).
    Asked whether to run four or five port sessions, one chunk each: "this one should have
    already been the default. when I started this request, I stated that I wasn't concerned
    about usage." On pace, the same morning: "Better than january. we need to work fast
    efficient correct without corner cutting". On models: "I closed all your fable workers.
    Don't use Fable or Astra. Use opus 5.5 medium for implementers and sol 6.2 med for
    reviewers". Then: "We should be able to parallelize the route family ports once we have
    the first done as a template right?"
    The port session's reading, which Josh corrects where it is wrong.
    - Every unblocked chunk runs at once. Each runs in its own default Claude Code session on
      Opus 5.5 at medium effort, which claims that chunk's task and runs the chunk's per-commit
      Workflow lanes in the chunk's worktree.
    - The port session gobby#22918 coordinates. It assigns chunks, rules on lane stops and
      reports to Josh. It alone restarts the daemon, promotes, cuts over and pushes. A worker
      session lands and closes its own chunk with land_commit after its Codex verdict.
    - Usage is not a constraint, and a lane is never parked to free a session-wide claim.
    - Reviewers are Codex sessions on GPT-6.2-Sol at medium effort. No Fable or Astra session
      or subagent runs.
    - After the template checkpoint (CP-TEMPLATE), a chunk is built as soon as the chunks whose
      code or corpus it needs have landed. A depends_on edge that only orders cutovers, batches
      a review or staged a rollback gates the cut that activates the chunk, never its build.
      Where a needed dependency is only a branch away, the chunk may build on a stacked branch
      and lands after it. Each wave's review and cutover order stays, and so does every
      review.
    - This overrides ruling 27's single port session on Fable 5.2 and ruling 28's last two
      sentences (no further port session unless the port session asks; D23 not limiting the
      fan-out). It also overrides D23's cap, which no longer applies, and D116's dispatcher,
      which ruling 27 had already replaced. Their text is not rewritten.
38. Per-commit verification stays, and all families are recorded (Josh, 2026-11-23 ~11:34 and
    ~11:38 CT, over Telegram to the port session). Asked whether to replace per-commit
    verification and red/green pairs with one implementer and one review per chunk: "No to
    this one". Asked whether to cut parity recording to fewer families: "Record all families".
    The port session's reading, which Josh corrects where it is wrong.
    - Every chunk keeps red-then-green commit pairs, and every commit gets an implementer, an
      independent verifier and one fix round. Each chunk also gets its Codex review on the
      final SHA (ruling 35). This cut is not proposed again.
    - All six remaining recording chunks are built in full: REC-PLATFORM, REC-CATALOG,
      REC-SESSIONS-AGENTS, REC-MEMORY-COMMS, REC-WORKFLOWS and REC-CLI. No parity recording is
      cut.
    - This overrides nothing. It confirms chunk protocol step 5, ruling 35 and the map's
      recording chunks.
39. Nothing bundled is hardcoded in Rust (Josh, 2026-11-24 ~13:50 to 16:30 CT, over Telegram to
    the port session). On definitions: "The problem is I’ve had to repeatedly explain to agents
    that 1) No agents, rules, workflows, pipelines, etc. should be hardcoded in python at all.
    These change, users will change and make their own, and they won’t have tests for their
    specific rules etc. 2) The only thing a test should do on these is validate that the yaml
    syntax is correct and that the yaml passes a dry run through the engine." And:
    "Rule/pipeline/agent/step workflows should only have synthetic tests and not use actual
    production yaml". On scope: "We just need to make sure these don’t carry over into rust
    rather than wasting time fixing the python we’re replacing."
    On completion requirements: "For a generic task, we only require an implementation and
    review attestation, and those can be done by the same agent. Code tasks we only require
    test, implement, and review. Runbooks can add new attestation requirements, but those
    should not be hardcoded. For example, our current runbooks require security-review
    attestations for specific file paths, but that’s a requirement of the runbook and not the
    code. The code just provides the customizable platform." And: "Test is only core for code
    tasks. The idea is a customizable task system that expects a task to be implemented and
    reviewed. That’s the idea: Any generic task, coding, baking, writing a novel, is going to
    at minimum have an implementation step and a review step. Some tasks, like writing code,
    we’re specifying a test step (either before or after or both, but that’s specific to the
    user. Our runbooks require TDD, so two test attestations one before one after). Otherwise
    everything is customizable by runbook."
    On role concepts, answering four questions from the port session: "1. No operator concept
    in code. 2. No team manager concept in code. 3. No plan-review or team-reviewer slots as
    code. 4. Hold labels are fine as project config, but again, that shouldn’t be hardcoded."
    On the exceptions: "The only exceptions are the default agent (which doesn’t get a runbook
    tag and has the least restrictions right now) and the core attestations." Then: "Expand-task
    is the only system pipeline, the rest are runbook specific. Expansion-qa is a system
    agent." Then: "You don’t have to delete them now, but you do need to make sure they aren’t
    hardcoded in code or tests. expand-task and expansion-qa should be black boxes. Any test
    related to them should be “do tasks expand” and not reliant on specific prose in the agent
    prompts." Then: "I think it’s fair to keep only task expand-task and expansion-qa as system
    (like default). The others don’t need tests or hardcoding." And last: "The delivery
    pipelines and feedback review should still work after the port. I was only saying they like
    all the runbook pipelines shouldn’t have code or tests hardcoded to them."
    The port session's reading, which Josh corrects where it is wrong.
    - No file under crates/ names a bundled agent definition, rule, step workflow or pipeline:
      not in logic, constants, comments, strings, log or error messages, or tests. The three
      system definitions are the exceptions: the `default` agent, the expand-task pipeline and
      the expansion-qa agent. Code may name and invoke those three.
    - No role concept is code. Rust has no operator, coordinator, team manager, plan-review
      seat or team-reviewer slot. Authority comes from grants a definition declares, and a seat
      slot is declared by runbook or definition data. The `default` definition's grants are
      data like any other's.
    - The completion floor in code is an implementation record and a review record for every
      task, which one agent may author, plus one test step for a code task. The test-before and
      test-after pair, security review, path-triggered requirements and every other
      attestation kind are declared by definition or runbook data.
    - Hold labels are project config. Josh did not rule on protected labels or landing paths;
      the port session applies the same principle to them, so no label or path literal decides
      authority in code.
    - Tests use synthetic definitions for behavior. Bundled YAML is read by one generic
      enumerator that checks syntax and an engine dry run over every bundled file. A test of
      expand-task or expansion-qa asserts the outcome, that a task expands, and never prompt
      text.
    - No feature is cut and no bundled file is deleted. Every bundled pipeline and agent,
      including the delivery pipelines and the feedback reviewer, keeps working after the port
      through the generic engine.
    - Python is not swept or fixed for this. Where Python hardcodes one of these, the parity
      recording keeps Python's answer and the Rust chunk implements the generic model as a
      declared divergence in its rulings file.
    - A gate over crates/ fails a bundled definition name outside the three exceptions, and a
      test that loads bundled YAML outside the generic enumerator. Reviewers treat either as
      blocking.
    - This extends AGENTS.md rule 16, whose only exception was `default`, with the two system
      definitions, and applies it to role concepts and completion requirements. It overrides
      any chunk goal in docs/port/map-v2.md that ports a Python role check, label literal or
      attestation list as code.
    Extended to skills and third-party MCP servers (Josh, 2026-11-26 ~13:58 to 18:19 CT, over
    Telegram to the port session): "Specific skills are another thing we shouldn’t have
    hardcoded tests for, since those change too" and "And any 3rd party mcp servers." On how
    a scan tells a bundled item from an ordinary word: "I think we need to be referencing
    items by file name, that would remove the differentiation problem." On why: "Again, the
    problem is that concepts like assistant and orchestrator are from runbooks." And: "I’m
    providing examples of how one would build a runbook. We’ve had like five cohorts so far
    and twice now I’ve had to explain that 1) these things change often, 2) they shouldn’t be
    hardcoded, 3) users will create their own runbooks, rules, pipelines, agents, step
    workflows, skills, mcp servers, 4) those won’t have tests or hardcoded behavior in gobby,
    and 5) the point of the system is to be extensible and configurable".
    The port session's reading of the extension, which Josh corrects where it is wrong.
    - Everything under src/gobby/install/shared is example content of the kind a user writes.
      The product is the engine that loads, validates and runs such content. Code and tests
      know kinds and mechanisms, never one bundled item.
    - No code, test or recording pins a bundled skill or a third-party MCP server: not its
      name, its text, its tool list or its tool text. Tests use a synthetic skill and the
      synthetic fixture server. Gobby's own internal servers are product code and stay
      nameable.
    - The scans identify a bundled item by its file, from one shared source
      (tests/fixtures/bundled_references.py) that reads the bundled files and keeps no hand
      list. A rule, agent or pipeline whose name has more than one word is matched by that
      name as a whole token. A single-word name is an ordinary word, so it is matched only as
      its file name. A skill is matched only as `skills/<directory>` and a server template
      only as its file name. The plain-word list is removed.
    - A role idea taken from an example runbook stays banned as a concept in code under the
      items above, whatever word spells it; no scan can find a concept, so review covers it.
      Review also covers a third-party server that is not a bundled template, which has no
      file to derive it from.
40. No new recorder lanes; a family is recorded just before it is ported (Josh, 2026-12-01
    ~19:50 CT, over Telegram to the port session). The port session asked for a yes or no on
    "starting no new recorder lanes (REC-WORKFLOWS, S3-FREEZE) and recording each family just
    before it is ported". Josh: "Yes to the first two open questions." (This was the second.)
    The port session's reading, which Josh corrects where it is wrong.
    - REC-WORKFLOWS and S3-FREEZE are not launched as standing recorder chunks. The chunk that
      ports a family records what it needs for that family first, with the existing recorder.
    - Recorder chunks already running or landed (REC-PLATFORM, REC-CATALOG, REC-SESSIONS-AGENTS,
      REC-MEMORY-COMMS, REC-CLI) finish as they are.
    - This amends ruling 38's second item for REC-WORKFLOWS only. Every family is still
      recorded before its Rust route is trusted; the recording moves into the porting chunk.
41. Load is Josh's call, and no session sets an arbitrary limit on the number of concurrent
    builds (Josh, 2026-12-01 ~19:50 and ~19:58 CT, over Telegram; narrowed by him on
    2026-12-03). "You should stop and alert me when load gets excessive. It should decrease
    dramatically once we're off the python runner." and "You can make temporary calls based
    on load if I'm unavailable, but they should persist as open questions."
    - Scope, in his words (2026-12-03 ~14:52 CT): "Remove the line about caps. You keep
      misinterpreting it. It's about setting arbitrary limitations on number of concurrent
      builds." This ruling covers nothing else. Timeouts, loop and test bounds, sizes, ported
      Python limits and native timers are judged on their merits and are never cited under
      this ruling. Earlier: "18 isn't high load on this machine".
    - When load is excessive the port session stops adding work and alerts Josh. If he is
      unavailable it may make a temporary call, which stays listed as an open question until
      he rules on it.
42. Reboot recovery of panes and CLI sessions is built in the Rust port (Josh, 2026-12-01
    ~11:50 CT, over Telegram): "24763 fix it in the rust port". #24763 "Restore
    operator-launched panes and CLI sessions after a reboot" gets no Python work. Both halves,
    the tab and CLI relaunch and the claim hold, belong to the Rust port.
43. One month for the entire port, with families built in parallel (Josh, 2026-12-02
    about 2:28 to 2:32 AM Central, over Telegram to the port coordinator, gobby#22918).
    Josh's words, verbatim and in order:
    - "Your timeline on the Claude design is ridiculous. I'll give it to a different agent if you keep saying February or March. You have a month."
    - "We're going to build the families in parallel."
    - "No, the entire port"
    - "one month"

    Coordinator's reading:
    - Ship the entire port through POST-CLEAN by 2027-01-02.
    - Prepare every chunk now. A chunk may be claimed and built when every CODE
      dependency whose symbols or wire it compiles or tests against has landed on
      `0.9.0` or is in flight on the branch it stacks on.
    - The coordinator reads Josh's words as lifting ruling 37's condition for
      preparation and build only; open with Josh. The condition was "after
      CP-TEMPLATE-CUT". An ORDER dependency gates the cut that activates the chunk.
      Josh retains ownership of activation order, reviews and cutovers. Existing
      review and cutover prerequisites and any explicit landing conditions still apply.
44. Hook decisions do not wait on the inbox queue, and a decision hook with no verdict denies
    on a spawned seat and warns on an unspawned one
    (Josh, 2026-12-02 about 2:40 to 5:40 PM Central, in the port coordinator's terminal and over
    Telegram to gobby#22918, and through his seat gobby#23087, which owns the fix under
    #26147). Josh's words, verbatim and in order:
    - "that sounds like the wrong design. hooks need to be fast. I don't care about whether a hook should have blocked but timed out because of the inbox if the core function of the hook is what we're sacrificing."
    - "I told 23087 not to preserve hooks since I'm the only user"
    - "spawned seats need to fail closed on hooks while the daemon is down. this isn't a spawned seat."
    - "and we're not hardcoding a session in code"
    - "In normal operation, after we've ported, we'll go back to runbooks. right now I'm not running them to remove friction while we're porting."
    - "I'm not as hardcore about the hook taking longer than 250ms. It's a goal not a hard requirement, as long as the daemon is stable."
    - "If we can improve latency great, otherwise good enough until the rust port is done is fine"
    - "why do we need a one second stop? some hooks take longer than 1s to process"
    - Asked whether to drop the one-second stop: "yeah fast as in not waiting on an inbox queue"
    - "if a hook fails due to a timeout, it should fail closed"
    - Asked which hooks that covers: "think about what we're trying to accomplish. what would a developer expect"
    - "How does post-tool issue a block? That doesn't make sense"
    - "Ok, I think we need to make a distinction between spawned seats and not spawned seats. spawned seats always need to fail closed on hook timeouts. seats that aren't spawned should fail open on timeouts with a warning."

    The contract the port carries:
    - A managed pre-tool request, and each provider's equivalent, goes straight to the daemon.
      Its decision does not wait on the hook inbox queue.
    - There is no one-second cutoff. The existing deadlines stay as they are: blocking effects,
      then workflow evaluation, then the daemon adapter, then the ghook transport, each longer
      than the one before. A p95 of 250 ms for an allowed call is a goal and gates nothing.
    - A hook that decides whether an action may happen is PreToolUse with each provider's
      equivalent, and PermissionRequest. When it gets no verdict by its deadline, the outcome
      keys on the spawned flag only. On a spawned seat the hook denies: the denial is
      host-native and says plainly that Gobby could not decide and the tool did not run. On an
      unspawned seat the tool runs and a visible warning says Gobby could not decide. An
      explicit deny binds every seat. A late result never authorizes or denies the call and a
      stale decision is never replayed.
    - A hook that observes or records never blocks: post-tool, post-tool batch, compaction,
      subagent and model-switch events. Durable delivery carries the event.
    - Daemon down (a connection failure): a spawned seat blocks with the existing "[Gobby]
      Daemon down. Please wait." and keeps its allowlist of coordination and recovery calls. An
      unspawned seat proceeds. The rule keys on the spawned flag only. No session, seat name or
      designation appears in code.
    - Codex PreModelRequest and PostModelRequest are retired. The transcript is the source for
      per-turn model and token reporting. Lost and accepted: immediate per-attempt
      notifications, including a failed attempt that Codex retries successfully. Claude's
      model-switch hooks and AGY's invocation hooks are unchanged.
    - Unchanged: rule denials, input rewrites, required context, WorktreeCreate, critical
      session lifecycle hooks, Git hooks and human approval.

    Coordinator's reading, open with Josh where marked:
    - As landed in 5dc2dea024 (#26147), only a timeout follows the spawned and unspawned
      split: the daemon adapter's timeout answer or a socket timeout. A response without the
      daemon's evaluated marker, a malformed verdict and the daemon's `retry` answer refuse
      the tool on every seat, with a host-native denial that says the tool did not run and to
      retry the call. Josh's words name the timeout. The coordinator recommended that the
      other three follow the split too. Open with Josh; the landed behavior stands until he
      rules.
    - Claude's UserPromptSubmit can reject a prompt. With no verdict it lets the prompt
      through, so a stalled daemon never eats what the user typed. Open with Josh.
    - A Stop hook with no verdict lets the turn end. Blocking it would trap a seat in a retry
      loop. Open with Josh.
    - Port seats are launched in panes and are unspawned only for the port. After it, seats are
      spawned through runbooks and block while the daemon is down. Nothing is built for the
      interim.
    - Where this differs from Python at the oracle commit, the Rust port follows this ruling.
      A recorded Python case that pins continue-on-retry or continue-on-timeout for a decision
      hook, an inbox envelope on a pre-tool request, or either Codex model-request hook is
      retired with a record line naming this ruling. A family recorded after the Python fix
      landed already carries the new contract (ruling 40).
    - Map: an edge from the hook chunks (HOOK-ENV, HOOK-1 and the adapter chunks after them) to
      this ruling, and the model-request hooks leave the Codex adapter chunk's goal text.
    - Rollout: gobby#23087 landed the Python and ghook changes. The port session (gobby#23088,
      which replaced gobby#22918 on 2026-12-02) activates them in one cutover with its own
      backup and restore test (ruling 36). That cutover bumps once every managed binary whose
      source changed since the last one (ruling 29): gcode, gdaemon, ghook, gclient and gmcp.
      Port seats are unspawned, so a timeout after the cutover runs the tool with a warning
      and the cutover waits on no timeout count.
45. The fancy-regex crate is a permanent dependency for patterns the regex crate refuses
    (Josh, 2026-12-02 about 1:00 PM Central, over Telegram). Josh: "7 sittings , yes on Regex engine change"
    The regex crate stays first. D33 records the fallback and the refusal of patterns that
    neither engine accepts.
46. The 24 checkpoint stops are grouped into seven sittings with the operator
    (Josh, 2026-12-02 about 1:00 PM Central, over Telegram). Josh: "7 sittings , yes on Regex engine change"
    The grouping in map-v2 is runner, gateway, template, waves 1–3, waves 4–5,
    pre-delete with final, and node with post-clean. Each checkpoint retains its review,
    evidence and approval.
47. Engine code carries no runbook-specific concept, and teams are removed from the port
    (Josh, 2026-12-14, through his helper gobby#23326, relayed by the coordinator gobby#23332
    at 1:32 PM Central). Josh: "The agents still appear to be hardcoding runbook specific
    concepts in code. Runbooks are custom and specific to user workflows. we provide rhe engine
    and examples, but concepts like teams and team admission (not Microsoft Teams) need to be
    further audited and removed. all we care about is whether the engine works and the yaml
    validates. we have had so many commits addressing this issue and we still have agents
    doing it. talk to 23332, get it fixed". On timing, earlier the same day at 12:29 PM
    Central: "1. Rework, but after the rust runner cutover."
    - Teams, team admission, team managers, plan-review or reviewer slots, seat hierarchy and
      task-closure policy tied to a roster are example content. None of them belongs in `.rs`
      or `.py` code, tests or comments, whatever it is named. Ruling 39 named the definitions;
      this ruling extends it to the concepts they carry.
    - What stays is generally useful engine operations (cancellation, task links, workspace
      safety, authorization, lifecycle APIs) and generic validation of every example: syntax,
      resolved tool and data references, and an engine dry run. Behavior tests use synthetic
      definitions only.
    - Every freeze note, static read and port handoff asks: "Would the behavior still make
      sense if all example workflows, names and roles were absent?" A reader who answers no
      returns HOLD. A name scan does not answer it.
    - D10 and AG-5 are superseded (map-v2, "Changed on 2026-12-14"). Rust does not port
      admit_team, check_runbook_seats, get_team or team_progress. The example pipelines,
      agents, rules, skill text and fixtures that depend on those tools migrate first. The
      providers are removed after that.
    - The removal starts after the Rust runner cutover. Until then, nothing team-specific is
      added to 0.9.0.

48. Speech output engines (Josh, 2026-12-05, over Telegram to the port coordinator
    gobby#23088). Item 8, about 11:06 AM Central (888ce482): "It needs to work as part of the
    port". About 11:25 AM (4df3d119): "I was thinking we build our own version of Crane into
    gobby-voice". At 12:10 PM (c16a6e55) he answered "Agreed." to the recommendation that
    gobby-voice be its own supervised binary. At 12:54 PM (4f6c618d): "Push it", for the Crane fork branch. About 1:57 PM
    (3625c8fb): "1. Yes" to the automatic weight download on first local speech, "2. Chatterbox
    should be removed entirely" and "3. Yes" to `tts_device: cuda` running on the CPU. About
    3:28 PM (a754c2ca): "We’re not using the python code for chatterbox so whenever is fine.
    Probably before we build gobby-voice".
    The coordinator's reading, which Josh corrects where it is wrong.
    - Two engines sit behind VOICE's one text-to-speech trait. `tts_provider: local` runs Crane's
      Qwen3-TTS in `gobby-voice`, its own binary, which the voice family installs, starts lazily
      through S13's shared child port and supervises. The binary is built from crates/gvoice-engine
      (package gobby-voice-engine) on GobbyAI/Crane at rev
      412014a6d5019dada49b733fb7ab62bba0164d58, a Cargo git dependency. `crane` keeps the port of
      tts_crane.py over HTTP at `voice.tts_crane_url`.
    - gdaemon's dependency closure contains no Crane code and no candle. The family crate talks to
      the binary only through crates/gvoice-wire, length-prefixed frames on the child's stdin and
      stdout.
    - The voice family downloads the Qwen3-TTS weights (about 2.52 GB) on first local speech. It
      verifies each file against a pinned SHA-256 before publishing it and again before every
      spawn. The engine makes no network request. The approval covers the download, not a new
      host: the weight byte host is verified before the download commit.
    - Chatterbox is removed entirely: no alias, no native mention, no migration (AGENTS.md rule
      10). A stored `chatterbox` value gets the unknown-provider status like any other unknown
      value. Task 26186 removed the Python engine, its load guard, the chatterbox-tts dependency,
      the UI option and the three Chatterbox-only keys (72319b6b1f, 2026-12-06), and it made
      `crane` the default. VOICE's activation commit at CP-WAVE3-CUT makes `local` the default and
      offers both values in Settings.
    - `tts_device: cuda` runs on the CPU, a recorded limitation. VOICE builds no CUDA feature. macOS
      arm64 runs on Metal. macOS x64, Linux and Windows run on the CPU, with one record line each.
      Windows is compile-checked only (ruling 31, task 26184).
    - D107's speech-to-text half stands: whisper-rs 0.16.0 in gvoice inside gdaemon, ffmpeg through
      S13, and OpenAI-compatible endpoints. Nothing of speech-to-text moves into `gobby-voice`.
    - This supersedes D107's text-to-speech half and its CP-FINAL-CUT default, option and key
      items. CP-FINAL-CUT keeps `voice.tts_device`, which the local engine reads. Sources:
      session-23088/josh-decisions-dec5.md and session-22918/VOICE/amendment-dec5-own-binary.md,
      amendment-dec5-remove-chatterbox.md.

49. Family checkpoint cuts (Josh, 2026-12-14, over Telegram to the port coordinator
    gobby#23332): At 1:23 PM Central, asked whether the coordinator should run each family's
    cutover once its proof was green and its backup was restore-tested, Josh answered
    "1. You do it. As long as we have a valid pgdump and a push before we are good." At about
    4:34 PM Central, he said "1. Yes. We should be doing this with strangler fig pattern. The more
    code we port to rust the less problems we have with python. Everything runs faster." At about
    4:35 PM Central, he said "Not just port, make live." At 4:41 PM Central, the coordinator asked
    "1. Should each ready family be its own checkpoint, with me approving and running its cut
    after a restore-tested dump and a push? Checkpoint cuts are yours today; until you answer, I
    run only the runner cutover." and "2. Should the one Compare day before each native cut stay?
    If you say drop it, families go live the day they are ready." At about 4:43 PM Central, Josh
    answered "1. Yes" and "2. No."

    The coordinator's reading, which Josh corrects where it is wrong.
    - Each ready family is its own checkpoint. The port coordinator approves and runs its cut
      once the dormant code has landed, its activation dependencies are met and its proof is
      green. Before each cut, the coordinator takes and restore-tests a full PostgreSQL hub dump
      per [backup.md](backup.md) and pushes `0.9.0` with verification enabled.
    - Drop the required live Compare day before a family's native cut. The family goes live
      when ready. The parity proof, corpus replay and forward rehearsal still apply.
    - Non-family checkpoint cuts, daemon restarts outside a cut, guard toggles and restores into
      the live hub remain under Josh's authority.
    - For ready-family cuts, this supersedes ruling 14's separate go/no-go review pause with Josh
      and the corresponding reference to ruling 14 in ruling 20. The family cut is still a
      checkpoint cutover for binary promotion and schema steps. It supersedes D13's live Compare
      day and the provision that retained it in ruling 36. Ruling 36 already superseded ruling
      14's rollback provisions and continues to govern fix-forward, backups and recovery.

50. Cross-project access is a permission, and permissions live in agent definitions and rules
    (Josh, 2026-12-16, about 11:30 to 11:36 AM Central, over Telegram to the port coordinator
    gobby#23332). Josh said "Skills can be project or global based. Agents shouldn't be restricted though. If they need to be restricted we do that with gobby rules."
    Then he said "Think about the DX. If I am working in my personal project and I need an agent to work with another agent in the game-goblins project, I might need them to be able to access skills and memories from that project. Permissions on what can be read and written needs to be handled in agent definitions or runbooks, not hardcoded."
    He added "We shouldn't let this block cutover or cleanup, but we need to make sure we're on the same page."

    The coordinator's reading, which Josh corrects where it is wrong.
    - Project and global scope determine which row a name or `#N` identifies. Agent definitions
      and rules determine who can read or write it. By default an agent may read and write
      another project's skills, memories and tasks.
    - Native code adds no refusal based on the caller's project. The port preserves existing
      Python refusals. This ruling does not block cutover or cleanup.
    - Ownership integrity still applies. A path or checkout owned by one project cannot be
      adopted by another.
    - The 2026-12-04 decision on a browser tied to one project stands until Josh changes it.
    - #26362 inventories existing hardcoded cross-project access limits after the port so they
      can move into agent definitions and rules.

51. Operator review of another session's closed task is not ported (Josh, 2026-12-18, 8:01 PM
    Central, as recorded by the port coordinator gobby#23332). The question was "Is this the right reading of your answer 7: the Rust port drops the cross-project close and review path that checks the coordinate-tasks capability, and any such permission lives in agent definitions?"
    Josh answered "2. Yes. You know this already. Runbook behavior is not to be hardcoded. It belongs in rules, agent definitions, etc."

    The coordinator's reading, which Josh corrects where it is wrong.
    - Operator review in `review_task_memories` stays dropped. It is an accepted difference from
      Python, and nothing is owed for it under #26008.

## Native hooks during a committed worker stop

On 2026-12-23 at 9:50 AM Central, Josh ruled, “No, we're removing python”. The Native hooks
family evaluates worker-form live POST `/api/hooks/execute` throughout the stopping generation's
Open interval, including Stop grace. From that generation's close until a replacement opens,
every such request receives HTTP 503 with body
`{"error":"Daemon is shutting down","code":"shutdown_in_progress"}`. Ordinary Native handling
and credential checks resume when the replacement opens.

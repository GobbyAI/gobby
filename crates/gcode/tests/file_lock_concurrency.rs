#[cfg(test)]
mod serial_db {
    use postgres::{Client, NoTls};
    use serde_json::Value;
    use sha2::{Digest, Sha256};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::time::{Duration, Instant};

    use gobby_code::test_env;

    const CODE_INDEX_UUID_NAMESPACE: uuid::Uuid = uuid::Uuid::from_bytes([
        0xc0, 0xde, 0x1d, 0xe0, 0x00, 0x00, 0x40, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ]);

    struct TestProject {
        root: tempfile::TempDir,
        home: PathBuf,
        database_url: String,
        principal: test_env::TestPrincipal,
        project_id: String,
    }

    impl TestProject {
        fn new(label: &str) -> Self {
            let database_url = test_env::postgres_test_database_url("file lock CLI tests");
            let project_id = uuid::Uuid::new_v5(
                &CODE_INDEX_UUID_NAMESPACE,
                format!("gcode-file-lock-cli:{label}").as_bytes(),
            )
            .to_string();
            let mut conn = Client::connect(&database_url, NoTls).expect("connect PostgreSQL");
            cleanup_project(&mut conn, &project_id).expect("pre-clean project rows");

            let root = tempfile::tempdir().expect("create temp project");
            std::fs::create_dir_all(root.path().join(".gobby")).expect("create .gobby");
            std::fs::create_dir_all(root.path().join("src")).expect("create src");
            std::fs::write(root.path().join("src/held.rs"), "pub fn held() {}\n")
                .expect("write held file");
            std::fs::write(root.path().join("src/free.rs"), "pub fn free() {}\n")
                .expect("write free file");
            std::fs::write(
                root.path().join(".gobby/project.json"),
                serde_json::json!({"id": project_id, "name": label}).to_string(),
            )
            .expect("write project identity");
            let git_status = Command::new("git")
                .arg("-C")
                .arg(root.path())
                .args(["init", "--quiet"])
                .status()
                .expect("run git init");
            assert!(git_status.success(), "git init should succeed");
            test_env::seed_test_checkout(&mut conn, &project_id, root.path())
                .expect("seed test checkout");
            let principal =
                test_env::seed_test_principal_binding(&mut conn, &database_url, &project_id)
                    .expect("seed managed principal binding");

            let home = isolated_gobby_home(root.path());
            Self {
                root,
                home,
                database_url,
                principal,
                project_id,
            }
        }

        fn index_command(&self, format: &str, full: bool, files: &[&str]) -> Command {
            let mut command = Command::new(env!("CARGO_BIN_EXE_gcode"));
            command
                .current_dir(self.root.path())
                .arg("index")
                .arg("--project")
                .arg(self.root.path())
                .arg("--quiet")
                .arg("--skip-if-locked")
                .arg("--format")
                .arg(format);
            if full {
                command.arg("--full");
            }
            if !files.is_empty() {
                command.arg("--files").args(files);
            }
            attach_managed_grant(
                &mut command,
                &self.home,
                &self.project_id,
                gobby_core::grant::DirectConnections::postgres(self.principal.database_url()),
            );
            command
        }

        fn run_index(&self, format: &str, full: bool, files: &[&str]) -> Output {
            self.index_command(format, full, files)
                .output()
                .expect("run gcode index")
        }

        fn hold_file_lock(&self, file_path: &str) -> Client {
            let mut conn = Client::connect(&self.database_url, NoTls).expect("connect lock holder");
            let project_key = project_lock_key(&self.project_id);
            let file_key = file_lock_key(&self.project_id, file_path);
            conn.query_one("SELECT pg_advisory_lock_shared($1)", &[&project_key])
                .expect("hold shared project gate");
            conn.query_one("SELECT pg_advisory_lock($1)", &[&file_key])
                .expect("hold file lock");
            conn
        }

        fn hold_project_lock(&self) -> Client {
            let mut conn = Client::connect(&self.database_url, NoTls).expect("connect lock holder");
            let project_key = project_lock_key(&self.project_id);
            conn.query_one("SELECT pg_advisory_lock($1)", &[&project_key])
                .expect("hold project lock");
            conn
        }
    }

    impl Drop for TestProject {
        fn drop(&mut self) {
            if let Ok(mut conn) = Client::connect(&self.database_url, NoTls) {
                let _ = cleanup_project(&mut conn, &self.project_id);
            }
        }
    }

    const GREP_STATEMENT_BUDGET: Duration = Duration::from_secs(1);
    const GREP_OBSERVATION_SLACK: Duration = Duration::from_secs(2);

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn literal_grep_cancels_a_statement_waiting_for_a_table_lock() {
        check_blocked_literal_grep("grep-statement-timeout", |child, _, _| {
            let finished = poll_for(GREP_STATEMENT_BUDGET + GREP_OBSERVATION_SLACK, || {
                child.try_wait().expect("poll grep client")
            });
            if finished.is_none() {
                let _ = child.kill();
                child.wait().expect("reap the timed-out fixture grep");
            }
            let stderr = child.stderr.take().expect("capture grep stderr");
            let diagnostics = std::io::read_to_string(stderr).expect("read grep diagnostics");
            let status = finished.expect("the blocked grep outlasted its fixture budget");
            assert!(!status.success(), "a cancelled grep should fail");
            assert!(
                diagnostics.contains("statement timeout"),
                "expected PostgreSQL to cancel the blocked statement: {diagnostics}"
            );
        });
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn literal_grep_releases_its_blocked_backend_after_client_exit() {
        check_blocked_literal_grep("grep-client-exit", |child, observer, backend| {
            child.kill().expect("terminate the fixture grep client");
            child.wait().expect("reap the fixture grep client");
            let ended = poll_for(GREP_STATEMENT_BUDGET + GREP_OBSERVATION_SLACK, || {
                observer
                    .query_opt("SELECT 1 FROM pg_stat_activity WHERE pid = $1", &[&backend])
                    .expect("observe the fixture backend")
                    .is_none()
                    .then_some(())
            });
            assert!(
                ended.is_some(),
                "PostgreSQL kept the disconnected grep backend"
            );
        });
    }

    fn check_blocked_literal_grep(
        label: &str,
        check: impl FnOnce(&mut std::process::Child, &mut Client, i32),
    ) {
        use std::process::Stdio;

        let project = TestProject::new(label);
        let indexed = project.run_index("json", true, &[]);
        assert!(
            indexed.status.success(),
            "index the test checkout: {indexed:?}"
        );
        let mut grep = Command::new(env!("CARGO_BIN_EXE_gcode"));
        grep.current_dir(project.root.path()).args([
            "grep",
            "-F",
            "-m",
            "1",
            "fn held",
            "src/held.rs",
        ]);
        let (grant_path, grant) = attach_managed_grant(
            &mut grep,
            &project.home,
            &project.project_id,
            gobby_core::grant::DirectConnections::postgres(project.principal.database_url()),
        );
        let settings = gobby_core::grant::CachedSettings {
            config_revision: grant.config_revision,
            settings: [(
                "code_index.grep_statement_timeout_ms".into(),
                GREP_STATEMENT_BUDGET.as_millis().to_string(),
            )]
            .into(),
        };
        gobby_core::grant::write_coherent_pair(&grant_path, &grant, &settings)
            .expect("publish the fixture's effective gobby-config budget");
        let baseline = grep
            .output()
            .expect("verify fixture grep before blocking it");
        assert!(
            baseline.status.success(),
            "read the indexed fixture: {baseline:?}"
        );
        assert!(String::from_utf8_lossy(&baseline.stdout).contains("fn held"));

        let mut holder =
            Client::connect(&project.database_url, NoTls).expect("connect lock holder");
        let holder_pid: i32 = holder
            .query_one("SELECT pg_backend_pid()", &[])
            .expect("read the lock holder PID")
            .get(0);
        let mut lock = holder.transaction().expect("start lock transaction");
        lock.batch_execute("LOCK TABLE code_content_chunks IN ACCESS EXCLUSIVE MODE")
            .expect("lock fixture content chunks");
        let mut observer = Client::connect(&project.database_url, NoTls).expect("connect observer");
        let mut child = grep
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start blocked grep");
        let backend = poll_for(Duration::from_secs(8), || {
            observer
                .query_opt(
                    "SELECT pid FROM pg_stat_activity
                      WHERE datname = current_database()
                        AND application_name = 'gobby-cli'
                        AND $1 = ANY(pg_blocking_pids(pid))",
                    &[&holder_pid],
                )
                .expect("observe the blocked literal statement")
                .map(|row| row.get::<_, i32>(0))
        });
        if let Some(backend) = backend {
            check(&mut child, &mut observer, backend);
        } else {
            let _ = child.kill();
            child.wait().expect("reap the unobserved fixture grep");
            panic!("the fixture's gcode backend never reached the table lock");
        }
        lock.rollback().expect("release fixture table lock");
        child.wait().expect("reap the fixture grep");
    }

    fn poll_for<T>(limit: Duration, mut sample: impl FnMut() -> Option<T>) -> Option<T> {
        // test-quality: allow SLEEP_IN_TEST -- observe real lock and subprocess state with a bounded wait.
        let deadline = Instant::now() + limit;
        loop {
            if let Some(value) = sample() {
                return Some(value);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn an_interrupted_cli_index_is_repaired_without_a_daemon_fence() {
        // test-quality: allow SLEEP_IN_TEST -- bounded polling observes a blocked PostgreSQL lock before killing the child.
        use std::process::Stdio;

        let project = TestProject::new("interrupted-cli-index");
        let files = ["src/free.rs", "src/held.rs"];
        assert!(project.run_index("json", false, &files).status.success());
        let mut observer = Client::connect(&project.database_url, NoTls).expect("fixture database");
        let mut holder = Client::connect(&project.database_url, NoTls).expect("row holder");
        let mut tx = holder.transaction().expect("hold the second file");
        let holder_pid: i32 = tx
            .query_one("SELECT pg_backend_pid()", &[])
            .expect("holder pid")
            .get(0);
        // A new content hash gets its own version row. The selector is updated
        // in place, so this lock blocks the actual second file write.
        tx.query_one(
            "SELECT content_hash FROM code_indexed_file_states WHERE project_id::text = $1
             AND file_path = 'src/held.rs' FOR UPDATE",
            &[&project.project_id],
        )
        .expect("lock the current file selector");
        for (file, name) in files.iter().zip(["fresh_free", "fresh_held"]) {
            std::fs::write(
                project.root.path().join(file),
                format!("pub fn {name}() {{}}\n"),
            )
            .expect("change the source");
        }
        let mut child = project
            .index_command("json", false, &files)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start index");
        let until = Instant::now() + Duration::from_secs(10);
        let blocked = loop {
            let waiting: bool = observer
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks waiter
                 WHERE NOT waiter.granted AND $1 = ANY(pg_blocking_pids(waiter.pid)))",
                    &[&holder_pid],
                )
                .expect("observe the second write")
                .get(0);
            if waiting || Instant::now() >= until || child.try_wait().expect("poll index").is_some()
            {
                break waiting;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let killed = child.kill();
        child.wait().expect("reap index");
        tx.rollback().expect("release the second file");
        assert!(
            blocked && killed.is_ok(),
            "the child must die during its second write"
        );
        let fresh = |conn: &mut Client| -> i64 {
            conn.query_one(
                "SELECT count(*) FROM code_symbols WHERE project_id::text = $1
                 AND name IN ('fresh_free', 'fresh_held')",
                &[&project.project_id],
            )
            .expect("inspect indexed symbols")
            .get(0)
        };
        assert!(
            fresh(&mut observer) < 2,
            "the interrupted pass already completed"
        );
        assert!(
            project.run_index("json", false, &files).status.success(),
            "retry index"
        );
        assert_eq!(
            fresh(&mut observer),
            2,
            "both changed files must be indexed"
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    fn disjoint_cli_file_index_overlaps_and_alias_contends() {
        let project = TestProject::new("disjoint-alias");
        let _held = project.hold_file_lock("src/held.rs");

        let disjoint = project.run_index("json", false, &["src/free.rs"]);
        assert!(
            disjoint.status.success(),
            "disjoint file should index while another file is locked: {}",
            String::from_utf8_lossy(&disjoint.stderr)
        );
        let disjoint_payload: Value =
            serde_json::from_slice(&disjoint.stdout).expect("disjoint output is JSON");
        assert_eq!(
            disjoint_payload["completed_files"],
            serde_json::json!(["src/free.rs"])
        );
        assert_eq!(disjoint_payload["busy_files"], serde_json::json!([]));

        let alias = project.run_index("json", false, &["./src/../src/held.rs"]);
        assert_eq!(alias.status.code(), Some(3));
        let alias_payload: Value =
            serde_json::from_slice(&alias.stdout).expect("alias contention output is JSON");
        assert_eq!(alias_payload["completed_files"], serde_json::json!([]));
        assert_eq!(
            alias_payload["busy_files"],
            serde_json::json!(["src/held.rs"])
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn partial_and_all_busy_cli_contracts_are_machine_readable() {
        let project = TestProject::new("partial-all-busy");
        let _held = project.hold_file_lock("src/held.rs");

        let partial = project.run_index("json", false, &["src/held.rs", "src/free.rs"]);
        assert_eq!(partial.status.code(), Some(0));
        let partial_payload: Value =
            serde_json::from_slice(&partial.stdout).expect("partial output is JSON");
        assert_eq!(
            partial_payload["completed_files"],
            serde_json::json!(["src/free.rs"])
        );
        assert_eq!(
            partial_payload["busy_files"],
            serde_json::json!(["src/held.rs"])
        );

        let _free = project.hold_file_lock("src/free.rs");
        let all_busy_json = project.run_index("json", false, &["src/held.rs", "src/free.rs"]);
        assert_eq!(all_busy_json.status.code(), Some(3));
        let all_busy_payload: Value =
            serde_json::from_slice(&all_busy_json.stdout).expect("all-busy output is JSON");
        assert_eq!(all_busy_payload["completed_files"], serde_json::json!([]));
        assert_eq!(
            all_busy_payload["busy_files"],
            serde_json::json!(["src/free.rs", "src/held.rs"])
        );

        let all_busy_text = project.run_index("text", false, &["src/held.rs", "src/free.rs"]);
        assert_eq!(all_busy_text.status.code(), Some(3));
        let stdout = String::from_utf8_lossy(&all_busy_text.stdout);
        assert!(stdout.contains("completed_files: []"), "stdout={stdout}");
        assert!(
            stdout.contains("busy_files: [\"src/free.rs\",\"src/held.rs\"]"),
            "stdout={stdout}"
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn project_and_file_cli_locks_exclude_each_other() {
        let project = TestProject::new("project-file-exclusion");

        let file_holder = project.hold_file_lock("src/held.rs");
        let full = project.run_index("json", true, &[]);
        assert_eq!(full.status.code(), Some(3));
        drop(file_holder);

        let _project_holder = project.hold_project_lock();
        let file = project.run_index("json", false, &["src/free.rs"]);
        assert_eq!(file.status.code(), Some(3));
        let payload: Value =
            serde_json::from_slice(&file.stdout).expect("file contention output is JSON");
        assert_eq!(payload["completed_files"], serde_json::json!([]));
        assert_eq!(payload["busy_files"], serde_json::json!(["src/free.rs"]));
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn unchanged_primary_file_read_runs_one_git_command() {
        use std::os::unix::fs::PermissionsExt;

        let project = TestProject::new("single-read-git-calls");
        let indexed = project.run_index("json", false, &["src/free.rs"]);
        assert!(
            indexed.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&indexed.stderr)
        );

        let inherited_path = std::env::var_os("PATH").expect("PATH is set");
        let real_git = std::env::split_paths(&inherited_path)
            .map(|dir| dir.join("git"))
            .find(|candidate| candidate.is_file())
            .expect("git is on PATH");
        let shim_dir = tempfile::tempdir().expect("create shim directory");
        let shim = shim_dir.path().join("git");
        let log = shim_dir.path().join("calls.log");
        std::fs::write(
            &shim,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$GIT_SHIM_LOG\"\nexec \"$GIT_SHIM_REAL\" \"$@\"\n",
        )
        .expect("write git shim");
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))
            .expect("make git shim executable");
        let shimmed_path = std::env::join_paths(
            std::iter::once(shim_dir.path().to_path_buf())
                .chain(std::env::split_paths(&inherited_path)),
        )
        .expect("join shimmed PATH");

        let mut command = Command::new(env!("CARGO_BIN_EXE_gcode"));
        command
            .current_dir(project.root.path())
            .args(["--format", "json", "outline", "src/free.rs"])
            .env("PATH", shimmed_path)
            .env("GIT_SHIM_LOG", &log)
            .env("GIT_SHIM_REAL", real_git);
        attach_managed_grant(
            &mut command,
            &project.home,
            &project.project_id,
            gobby_core::grant::DirectConnections::postgres(project.principal.database_url()),
        );
        let read = command.output().expect("run gcode outline");
        assert!(
            read.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&read.stderr)
        );
        assert!(
            String::from_utf8_lossy(&read.stdout).contains("free"),
            "the read should serve the indexed symbol"
        );

        let calls = std::fs::read_to_string(&log).expect("read git shim log");
        let calls: Vec<&str> = calls.lines().collect();
        assert_eq!(calls.len(), 1, "git calls: {calls:#?}");
        assert!(calls[0].contains("rev-parse"), "git calls: {calls:#?}");
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn file_scope_errors_do_not_use_busy_exit() {
        let project = TestProject::new("path-error");

        let output = project.run_index("json", false, &["../outside.rs"]);
        assert!(!output.status.success());
        assert_ne!(output.status.code(), Some(3));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("outside") && stderr.contains("project scope"),
            "stderr={stderr}"
        );
    }

    struct LinkedReadFixture {
        parent: TestProject,
        checkout: tempfile::TempDir,
        overlay_id: String,
    }

    impl LinkedReadFixture {
        fn new(label: &str) -> Self {
            let parent = TestProject::new(label);
            std::fs::write(
                parent.root.path().join("src/free.rs"),
                "pub fn free() {}\n// held|free\n",
            )
            .expect("write indexed literal pipe control");
            let indexed = parent.run_index("json", true, &[]);
            assert!(indexed.status.success(), "parent index: {indexed:?}");
            for args in [
                vec!["add", "src", ".gobby/project.json"],
                vec![
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit",
                    "--quiet",
                    "-m",
                    "fixture",
                ],
            ] {
                let output = Command::new("git")
                    .current_dir(parent.root.path())
                    .args(args)
                    .output()
                    .expect("prepare linked checkout");
                assert!(output.status.success(), "git fixture: {output:?}");
            }
            let checkout = tempfile::tempdir().expect("linked checkout directory");
            let output = Command::new("git")
                .current_dir(parent.root.path())
                .args(["worktree", "add", "--quiet", "--detach"])
                .arg(checkout.path())
                .output()
                .expect("git worktree add");
            assert!(output.status.success(), "linked checkout: {output:?}");
            assert!(checkout.path().join(".git").is_file());
            std::fs::write(
                checkout.path().join(".gobby/isolation.json"),
                serde_json::json!({
                    "parent_project_id": parent.project_id,
                    "parent_project_path": parent.root.path(),
                })
                .to_string(),
            )
            .expect("write overlay identity");
            let overlay_id = gobby_core::project::code_index_id_for_root(checkout.path());
            let mut conn = Client::connect(&parent.database_url, NoTls).expect("overlay setup");
            test_env::seed_test_checkout(&mut conn, &overlay_id, checkout.path())
                .expect("register linked overlay checkout");
            conn.execute(
                "UPDATE gobby_agent_auth.principal_bindings SET code_overlay_project_id = $1
                 WHERE project_id = $2",
                &[
                    &uuid::Uuid::parse_str(&overlay_id).expect("overlay uuid"),
                    &uuid::Uuid::parse_str(&parent.project_id).expect("parent uuid"),
                ],
            )
            .expect("freeze the fixture principal's admitted overlay");
            let fixture = Self {
                parent,
                checkout,
                overlay_id,
            };
            let indexed = fixture
                .command(&["index", "--quiet", "--skip-if-locked"])
                .output()
                .expect("index overlay");
            assert!(indexed.status.success(), "overlay index: {indexed:?}");
            // Force project freshness to try the held refresh lock on each read.
            std::fs::write(
                fixture.checkout.path().join("src/free.rs"),
                "pub fn free() {}\n// held|free\npub fn refresh_pending() {}\n",
            )
            .expect("change linked checkout");
            fixture
        }

        fn command(&self, args: &[&str]) -> Command {
            self.command_in(self.checkout.path(), args)
        }

        /// The overlay principal's command, run from `cwd`. The parent checkout lies
        /// outside that principal's write scope, so reads of it are read-only.
        fn command_in(&self, cwd: &Path, args: &[&str]) -> Command {
            let mut command = Command::new(env!("CARGO_BIN_EXE_gcode"));
            command
                .current_dir(cwd)
                .args(["--format", "json"])
                .args(args);
            let machine = std::fs::read_to_string(self.parent.home.join("machine_id"))
                .expect("fixture machine");
            let mut grant = gobby_core::grant::managed_direct_grant(
                &self.parent.project_id,
                machine.trim(),
                &gobby_core::grant::DirectConnections::postgres(
                    self.parent.principal.database_url(),
                ),
            );
            grant.principal.code_overlay_project_id = Some(self.overlay_id.clone());
            let path = gobby_core::grant::write_managed_bootstrap(
                &self.parent.home.join("grants"),
                &grant.with_checksum(),
            )
            .expect("overlay managed grant");
            command
                .env("GOBBY_HOME", &self.parent.home)
                .env("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", path)
                .env_remove("GOBBY_AGENT_RUN_ID")
                .env_remove("GOBBY_MANAGED_EXECUTION_ID");
            command
        }

        fn write_unindexed_files(&self, count: usize) {
            write_unindexed_files_in(self.checkout.path(), count);
        }

        fn read_while_refresh_locked(&self, args: &[&str]) -> Output {
            let mut holder =
                Client::connect(&self.parent.database_url, NoTls).expect("refresh lock connection");
            holder
                .batch_execute("SET application_name = 'gobby-agent-idle-refresh-fixture'")
                .expect("name idle holder");
            holder
                .query_one(
                    "SELECT pg_advisory_lock($1)",
                    &[&project_lock_key(&self.overlay_id)],
                )
                .expect("hold overlay refresh lock");
            let pid: i32 = holder
                .query_one("SELECT pg_backend_pid()", &[])
                .expect("holder pid")
                .get(0);
            let mut observer = Client::connect(&self.parent.database_url, NoTls)
                .expect("observe idle holder from another connection");
            let idle = observer
                .query_one(
                    "SELECT state, xact_start IS NULL, application_name FROM pg_stat_activity
                 WHERE pid = $1",
                    &[&pid],
                )
                .expect("idle-holder observation");
            assert_eq!(idle.get::<_, String>(0), "idle");
            assert!(
                idle.get::<_, bool>(1),
                "session lock holder has no open transaction"
            );
            assert_eq!(idle.get::<_, String>(2), "gobby-agent-idle-refresh-fixture");
            let started = Instant::now();
            let mut child = self
                .command(args)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("spawn read command");
            let completed = loop {
                if child.try_wait().expect("poll read command").is_some() {
                    break true;
                }
                if started.elapsed() >= Duration::from_secs(20) {
                    child.kill().expect("reap stalled read command");
                    break false;
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            let output = child.wait_with_output().expect("collect read command");
            eprintln!(
                "read={args:?} holder_pid={pid} state=idle transaction=none elapsed={:?} status={} stderr={}",
                started.elapsed(),
                output.status,
                String::from_utf8_lossy(&output.stderr),
            );
            let idle = observer
                .query_one("SELECT state FROM pg_stat_activity WHERE pid = $1", &[&pid])
                .expect("holder remains alive until after read");
            assert_eq!(idle.get::<_, String>(0), "idle");
            drop(holder);
            assert!(
                completed,
                "read must finish while refresh remains locked: {args:?}: {output:?}"
            );
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("refresh already running"),
                "a read that finds the refresh lock held must report it busy: {output:?}"
            );
            if output.status.code() == Some(2) {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let error = stderr
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .find(|value| value["error"].is_string())
                    .expect("typed error JSON after any freshness warning");
                assert!(error["message"].is_string(), "typed error message: {error}");
            }
            output
        }

        /// Runs a read with no refresh holder, killing it once `bound` has passed.
        fn read_within(&self, mut command: Command, bound: Duration) -> (Output, bool) {
            let started = Instant::now();
            let mut child = command
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("spawn read command");
            let completed = loop {
                if child.try_wait().expect("poll read command").is_some() {
                    break true;
                }
                if started.elapsed() >= bound {
                    child.kill().expect("reap stalled read command");
                    break false;
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            let output = child.wait_with_output().expect("collect read command");
            (output, completed)
        }
    }

    impl Drop for LinkedReadFixture {
        fn drop(&mut self) {
            let mut conn = Client::connect(&self.parent.database_url, NoTls)
                .expect("overlay cleanup connection");
            conn.execute(
                "DELETE FROM code_overlay_pins WHERE overlay_project_id = $1",
                &[&uuid::Uuid::parse_str(&self.overlay_id).expect("overlay uuid")],
            )
            .expect("clear overlay pins");
            cleanup_project(&mut conn, &self.overlay_id).expect("clear linked overlay");
        }
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn linked_worktree_search_symbol_returns_while_refresh_lock_is_held() {
        let fixture = LinkedReadFixture::new("search-symbol-refresh-lock");
        let output = fixture.read_while_refresh_locked(&["search-symbol", "free"]);
        assert!(
            output.status.success() || output.status.code() == Some(2),
            "{output:?}"
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn linked_worktree_literal_grep_returns_while_refresh_lock_is_held() {
        let fixture = LinkedReadFixture::new("literal-grep-refresh-lock");
        let output = fixture.read_while_refresh_locked(&["grep", "-F", "pub fn", "-m", "50"]);
        assert!(
            output.status.success() || output.status.code() == Some(2),
            "{output:?}"
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn linked_worktree_search_symbol_returns_within_bound_without_refresh_holder() {
        let fixture = LinkedReadFixture::new("search-symbol-no-holder");
        fixture.write_unindexed_files(400);
        let (output, completed) = fixture.read_within(
            fixture.command(&["search-symbol", "free"]),
            Duration::from_secs(20),
        );
        assert!(
            completed,
            "read must return within 20s with no refresh holder: {output:?}"
        );
        assert!(
            output.status.success() || output.status.code() == Some(2),
            "{output:?}"
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn linked_worktree_grep_returns_within_bound_with_many_stale_files() {
        let fixture = LinkedReadFixture::new("grep-stale-budget");
        fixture.write_unindexed_files(400);
        let (output, completed) = fixture.read_within(
            fixture.command(&["grep", "-F", "pub fn", "-m", "50"]),
            Duration::from_secs(10),
        );
        assert!(
            completed,
            "grep must return within 10s over 400 stale files: {output:?}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("behind the worktree"),
            "a read past the foreground budget must report its backlog: {stderr}"
        );
        assert!(output.status.success(), "{output:?}");
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn linked_worktree_status_and_graph_reads_return_within_bound_with_many_stale_files() {
        let fixture = LinkedReadFixture::new("status-graph-stale-budget");
        fixture.write_unindexed_files(400);
        for args in [
            &["status"][..],
            &["graph", "overview"][..],
            &["graph", "report"][..],
        ] {
            let (output, completed) =
                fixture.read_within(fixture.command(args), Duration::from_secs(20));
            assert!(
                completed,
                "{args:?} must return within 20s over 400 stale files: {output:?}"
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("behind the worktree"),
                "{args:?} past the foreground budget must report its backlog: {stderr}"
            );
        }
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn linked_worktree_evidence_returns_within_bound_with_many_stale_files() {
        let fixture = LinkedReadFixture::new("evidence-stale-budget");
        fixture.write_unindexed_files(400);
        let request = serde_json::json!({
            "schema_version": 1,
            "operation": "read",
            "read": {"kind": "range", "path": "src/held.rs", "start_line": 1, "end_line": 1},
        })
        .to_string();
        let (output, completed) = fixture.read_within(
            fixture.command(&["evidence", "--request-json", &request]),
            Duration::from_secs(20),
        );
        assert!(
            completed,
            "evidence must return within 20s over 400 stale files: {output:?}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("stale for 401 path(s)") && stderr.contains("`gcode index`"),
            "evidence must report the stale backlog and its recovery command: {stderr}"
        );
        assert!(output.status.success(), "{output:?}");
        let response: Value = serde_json::from_slice(&output.stdout).expect("evidence JSON");
        assert!(
            response.to_string().contains("1| pub fn held()"),
            "an unchanged path stays citable while the backlog is stale: {response}"
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn linked_worktree_evidence_never_reindexes_and_fails_stale_paths_typed() {
        // The fixture edits src/free.rs after indexing, so its rows are stale.
        let fixture = LinkedReadFixture::new("evidence-no-reindex");
        let read = |path: &str, binding: Option<&Value>| {
            let mut request = serde_json::json!({
                "schema_version": 1,
                "operation": "read",
                "read": {"kind": "range", "path": path, "start_line": 1, "end_line": 1},
            });
            if let Some(binding) = binding {
                request["binding"] = binding.clone();
            }
            let request = request.to_string();
            let (output, completed) = fixture.read_within(
                fixture.command(&["evidence", "--request-json", &request]),
                Duration::from_secs(20),
            );
            assert!(
                completed,
                "evidence {path} must return within 20s: {output:?}"
            );
            output
        };
        let assert_typed = |output: &Output, code: &str| {
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            assert!(output.stdout.is_empty(), "{output:?}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            let error: Value = stderr
                .lines()
                .rev()
                .find_map(|line| serde_json::from_str(line).ok())
                .expect("typed evidence error on stderr");
            assert_eq!(error["error"], code, "{error}");
            assert!(
                error["recovery"]
                    .as_str()
                    .is_some_and(|recovery| recovery.contains("`gcode index`")),
                "a stale or new path must name the owner's recovery command: {error}"
            );
        };

        assert_typed(&read("src/free.rs", None), "stale_range");
        // A file added since the last index is not cited and names the same recovery.
        std::fs::write(
            fixture.checkout.path().join("src/added.rs"),
            "pub fn added() {}\n",
        )
        .expect("write unindexed file");
        assert_typed(&read("src/added.rs", None), "invalid_selector");

        let unchanged = read("src/held.rs", None);
        assert!(unchanged.status.success(), "{unchanged:?}");
        let response: Value = serde_json::from_slice(&unchanged.stdout).expect("evidence JSON");
        assert!(
            response.to_string().contains("1| pub fn held()"),
            "{response}"
        );

        let rev_parse = |spec: &str| {
            let output = Command::new("git")
                .current_dir(fixture.checkout.path())
                .args(["rev-parse", spec])
                .output()
                .expect("git rev-parse");
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout)
                .expect("oid")
                .trim()
                .to_string()
        };
        let binding = serde_json::json!({
            "project_id": response["binding"]["project_id"],
            "commit_oid": rev_parse("HEAD"),
            "tree_oid": rev_parse("HEAD^{tree}"),
        });
        // A commit-bound read answers from the blob, a stale path included.
        for (path, line) in [
            ("src/held.rs", "1| pub fn held()"),
            ("src/free.rs", "1| pub fn free()"),
        ] {
            let bound = read(path, Some(&binding));
            assert!(bound.status.success(), "{bound:?}");
            let response: Value =
                serde_json::from_slice(&bound.stdout).expect("bound evidence JSON");
            assert!(response.to_string().contains(line), "{response}");
            // A bound read never consults the worktree, so it skips the stale scan.
            let stderr = String::from_utf8_lossy(&bound.stderr);
            assert!(
                !stderr.contains("stale for"),
                "bound read warned stale: {stderr}"
            );
        }

        // No read reindexed the stale path: it still fails the same typed way.
        assert_typed(&read("src/free.rs", None), "stale_range");
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn linked_parent_grep_reads_read_only_and_leaves_out_stale_files_past_budget() {
        let fixture = LinkedReadFixture::new("parent-grep-stale-budget");
        write_unindexed_files_in(fixture.parent.root.path(), 400);
        let (output, completed) = fixture.read_within(
            fixture.command_in(
                fixture.parent.root.path(),
                &["grep", "-F", "pub fn", "-m", "50"],
            ),
            Duration::from_secs(10),
        );
        assert!(
            completed,
            "a read-only grep over 400 stale files must return within 10s: {output:?}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("cannot refresh"),
            "a read-only checkout must report its stale paths: {stderr}"
        );
        assert!(
            stderr.contains("left out of grep"),
            "grep past the foreground budget must name the stale paths it left out: {stderr}"
        );
        // No live read past the budget: the 400 unindexed files have no rows, so a
        // read that reached them would print their matches. Visibility holds for the
        // read-only principal, which serves only the rows it can see.
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout.contains("unindexed_"),
            "a read-only grep past the budget must not read or serve stale files: {stdout}"
        );
        assert!(output.status.success(), "{output:?}");
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn linked_worktree_cli_grep_alternation_and_literal_pipes_agree_with_regex_syntax() {
        let fixture = LinkedReadFixture::new("grep-alternation-refresh-lock");
        for (pattern, fixed, expected) in [
            (
                "held|free",
                false,
                vec!["// held|free", "pub fn free() {}", "pub fn held() {}"],
            ),
            (r"held\|free", false, vec!["// held|free"]),
            ("held|free", true, vec!["// held|free"]),
        ] {
            let mut args = vec!["grep", "-n", pattern, "src", "-m", "50"];
            if fixed {
                args.push("-F");
            }
            let output = fixture.read_while_refresh_locked(&args);
            assert!(
                output.status.success(),
                "grep {pattern}, fixed={fixed}: {output:?}"
            );
            let payload: Value = serde_json::from_slice(&output.stdout).expect("grep JSON");
            let mut lines: Vec<_> = payload["matches"]
                .as_array()
                .expect("grep matches")
                .iter()
                .map(|row| row["text"].as_str().expect("match text"))
                .collect();
            lines.sort_unstable();
            assert_eq!(lines, expected, "CLI pattern={pattern}, fixed={fixed}");
        }
    }

    /// Only a walk of the checkout finds the changed file and the files no row serves.
    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn linked_worktree_allow_stale_grep_answers_from_the_index_without_a_walk() {
        let fixture = LinkedReadFixture::new("allow-stale-grep");
        fixture.write_unindexed_files(3);
        let (output, completed) = fixture.read_within(
            fixture.command(&["--allow-stale", "grep", "-F", "pub fn", "-m", "50"]),
            Duration::from_secs(20),
        );
        assert!(completed && output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("pub fn free() {}"), "{stdout}");
        assert!(
            !stdout.contains("refresh_pending") && !stdout.contains("unindexed_"),
            "--allow-stale must not look for changed files: {stdout}"
        );
    }

    /// Adds files `root` has not indexed, so every read sees stale paths.
    fn write_unindexed_files_in(root: &Path, count: usize) {
        for index in 0..count {
            std::fs::write(
                root.join(format!("src/unindexed_{index}.rs")),
                format!("pub fn unindexed_{index}() -> usize {{ {index} }}\n"),
            )
            .expect("write unindexed file");
        }
    }

    fn isolated_gobby_home(root: &Path) -> PathBuf {
        let home = root.join(".no-daemon-home");
        std::fs::create_dir_all(&home).expect("create isolated Gobby home");
        std::fs::write(home.join("machine_id"), local_machine_uuid().to_string())
            .expect("write isolated machine id");
        home
    }

    fn local_machine_uuid() -> uuid::Uuid {
        uuid::Uuid::parse_str(
            &gobby_core::machine::read_local_machine_id().expect("read local machine id"),
        )
        .expect("local machine id is a uuid")
    }

    fn attach_managed_grant(
        command: &mut Command,
        home: &Path,
        project_id: &str,
        connections: gobby_core::grant::DirectConnections,
    ) -> (PathBuf, gobby_core::grant::GrantBundle) {
        let machine = std::fs::read_to_string(home.join("machine_id")).expect("read machine id");
        let grant =
            gobby_core::grant::managed_direct_grant(project_id, machine.trim(), &connections);
        let path = gobby_core::grant::write_managed_bootstrap(&home.join("grants"), &grant)
            .expect("write managed grant");
        command
            .env_remove("GOBBY_AGENT_RUN_ID")
            .env_remove("GOBBY_MANAGED_EXECUTION_ID")
            .env("GOBBY_HOME", home)
            .env("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", &path);
        (path, grant)
    }

    fn project_lock_key(project_id: &str) -> i64 {
        advisory_key(b"gcode:index:", project_id, None)
    }

    fn file_lock_key(project_id: &str, file_path: &str) -> i64 {
        advisory_key(b"gcode:index-file:", project_id, Some(file_path))
    }

    fn advisory_key(prefix: &[u8], project_id: &str, file_path: Option<&str>) -> i64 {
        let mut hasher = Sha256::new();
        hasher.update(prefix);
        hasher.update(project_id.as_bytes());
        if let Some(file_path) = file_path {
            hasher.update(b":");
            hasher.update(file_path.as_bytes());
        }
        let digest = hasher.finalize();
        i64::from_be_bytes(
            digest[0..8]
                .try_into()
                .expect("SHA-256 digest has at least 8 bytes"),
        )
    }

    fn cleanup_project(conn: &mut Client, project_id: &str) -> anyhow::Result<()> {
        let project_id = uuid::Uuid::parse_str(project_id)?;
        conn.execute(
            "DELETE FROM gobby_agent_auth.principal_bindings WHERE project_id = $1",
            &[&project_id],
        )?;
        conn.execute(
            "DELETE FROM code_indexed_file_states WHERE project_id = $1",
            &[&project_id],
        )?;
        conn.execute(
            "DELETE FROM code_indexed_project_states WHERE project_id = $1",
            &[&project_id],
        )?;
        conn.execute(
            "DELETE FROM code_calls WHERE project_id = $1",
            &[&project_id],
        )?;
        conn.execute(
            "DELETE FROM code_imports WHERE project_id = $1",
            &[&project_id],
        )?;
        conn.execute(
            "DELETE FROM code_symbols WHERE project_id = $1",
            &[&project_id],
        )?;
        conn.execute(
            "DELETE FROM code_content_chunks WHERE project_id = $1",
            &[&project_id],
        )?;
        conn.execute(
            "DELETE FROM code_indexed_files WHERE project_id = $1",
            &[&project_id],
        )?;
        conn.execute(
            "DELETE FROM code_indexed_projects WHERE id = $1",
            &[&project_id],
        )?;
        conn.execute(
            "DELETE FROM project_checkouts WHERE project_id = $1",
            &[&project_id],
        )?;
        conn.execute("DELETE FROM projects WHERE id = $1", &[&project_id])?;
        Ok(())
    }
}

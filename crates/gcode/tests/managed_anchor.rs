//! A tool-chat principal reads only through the checkout directory it holds.
//!
//! Each case runs a real `gcode` child under a minted tool-chat principal on an isolated
//! checkout. A pathname replaced after the grant is minted must never be read. A single-file read
//! the child cannot anchor is refused with a typed error before it resolves a path, and a
//! many-file read leaves such a file out under a note that gives no count. A symbol in such a file
//! is answered as one that was never indexed.

#[cfg(test)]
mod serial_db {
    use postgres::{Client, NoTls};
    use serde_json::Value;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};
    use std::time::{Duration, Instant};

    use gobby_code::test_env;

    const CODE_INDEX_UUID_NAMESPACE: uuid::Uuid = uuid::Uuid::from_bytes([
        0xc0, 0xde, 0x1d, 0x3e, 0x4a, 0x5b, 0x4c, 0x6d, 0x8e, 0x7f, 0x90, 0xa1, 0xb2, 0xc3, 0xd4,
        0xe5,
    ]);
    const AUTHORIZED: &str = "AUTHORIZED-26341";
    const REPLACEMENT: &str = "REPLACEMENT-26341";
    const REFUSAL: &str = "managed_read_unanchored";
    const DROPPED: &str = "not reachable through the held checkout";
    const UNKNOWN_ID: &str = "00000000-0000-4000-8000-000000000000";
    const READ_BOUND: Duration = Duration::from_secs(20);

    struct ToolChatFixture {
        root: tempfile::TempDir,
        outside: tempfile::TempDir,
        home: PathBuf,
        database_url: String,
        project_id: String,
        tool_principal: ToolPrincipal,
        bootstrap: PathBuf,
    }

    impl ToolChatFixture {
        fn new(label: &str) -> Self {
            Self::with_anchors_in(label, &["src"])
        }

        /// A checkout that declares `anchored_marker` once in each of `directories`.
        fn with_anchors_in(label: &str, directories: &[&str]) -> Self {
            let database_url = test_env::postgres_test_database_url("managed anchor tests");
            let project_id = uuid::Uuid::new_v5(
                &CODE_INDEX_UUID_NAMESPACE,
                format!("gcode-managed-anchor:{label}").as_bytes(),
            )
            .to_string();
            let mut conn = Client::connect(&database_url, NoTls).expect("connect PostgreSQL");
            cleanup_project(&mut conn, &project_id).expect("pre-clean project rows");

            let root = tempfile::tempdir().expect("create temp checkout");
            std::fs::create_dir_all(root.path().join(".gobby")).expect("create .gobby");
            for directory in directories {
                write_anchor(&root.path().join(directory), AUTHORIZED);
            }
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

            let index = index_checkout(root.path(), &home, &project_id, &principal);
            assert!(index.status.success(), "index the checkout: {index:?}");
            drop(principal);

            let tool_principal = ToolPrincipal::issue(&database_url, &home, &project_id)
                .expect("issue tool-chat principal");
            let bootstrap = tool_principal
                .write_bootstrap(&home, &project_id)
                .expect("write tool-chat bootstrap");
            let outside = tempfile::tempdir().expect("create outside directory");
            Self {
                root,
                outside,
                home,
                database_url,
                project_id,
                tool_principal,
                bootstrap,
            }
        }

        fn checkout(&self) -> &Path {
            self.root.path()
        }

        /// Puts a replacement tree where the checkout's `src` was, after the mint.
        fn swap_source_for_replacement(&self) {
            let stash = self.outside.path().join("stash");
            std::fs::create_dir_all(&stash).expect("create stash");
            std::fs::rename(self.checkout().join("src"), stash.join("src"))
                .expect("move the authorized source away");
            let replacement = self.outside.path().join("replacement");
            write_anchor(&replacement, REPLACEMENT);
            #[cfg(unix)]
            std::os::unix::fs::symlink(&replacement, self.checkout().join("src"))
                .expect("link the replacement source in");
            #[cfg(windows)]
            std::os::windows::fs::symlink_dir(&replacement, self.checkout().join("src"))
                .expect("link the replacement source in");
            #[cfg(not(any(unix, windows)))]
            std::fs::rename(&replacement, self.checkout().join("src"))
                .expect("move the replacement source in");
        }

        /// Replaces the indexed file with a FIFO that has no writer.
        #[cfg(unix)]
        fn swap_file_for_fifo(&self) {
            let file = self.checkout().join("src/anchor.rs");
            std::fs::remove_file(&file).expect("remove the indexed file");
            let status = Command::new("mkfifo")
                .arg(&file)
                .status()
                .expect("run mkfifo");
            assert!(status.success(), "mkfifo should succeed");
        }

        /// The indexed id of the symbol `name`, read before any swap.
        fn symbol_id(&self, name: &str) -> String {
            let mut conn = Client::connect(&self.database_url, NoTls).expect("connect PostgreSQL");
            let project_id = uuid::Uuid::parse_str(&self.project_id).expect("project id is a UUID");
            conn.query_one(
                "SELECT id::text FROM code_symbols WHERE project_id = $1 AND name = $2",
                &[&project_id, &name],
            )
            .expect("read the indexed symbol id")
            .get(0)
        }

        fn tool_chat(&self, cwd: &Path, args: &[&str]) -> (Output, bool) {
            let mut command = Command::new(env!("CARGO_BIN_EXE_gcode"));
            command
                .current_dir(cwd)
                .args(args)
                .env("GOBBY_HOME", &self.home)
                .env("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", &self.bootstrap)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            for name in AMBIENT_ENV {
                command.env_remove(name);
            }
            let started = Instant::now();
            let mut child = command.spawn().expect("spawn tool-chat gcode");
            let completed = loop {
                if child.try_wait().expect("poll tool-chat gcode").is_some() {
                    break true;
                }
                if started.elapsed() >= READ_BOUND {
                    child.kill().expect("stop a blocked tool-chat gcode");
                    break false;
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            let output = child.wait_with_output().expect("collect tool-chat gcode");
            (output, completed)
        }
    }

    impl Drop for ToolChatFixture {
        fn drop(&mut self) {
            if let Ok(mut conn) = Client::connect(&self.database_url, NoTls) {
                self.tool_principal.release(&mut conn);
                let _ = cleanup_project(&mut conn, &self.project_id);
            }
        }
    }

    const AMBIENT_ENV: [&str; 12] = [
        "GOBBY_AGENT_API_TOKEN",
        "GOBBY_AGENT_RUN_ID",
        "GOBBY_MANAGED_EXECUTION_ID",
        "GOBBY_SESSION_ID",
        "GOBBY_PARENT_SESSION_ID",
        "GOBBY_PROJECT_ID",
        "GOBBY_MACHINE_ID",
        "GOBBY_TERMINAL_ID",
        "GOBBY_TERMINAL_ROUTE",
        "GOBBY_IS_SPAWNED_AGENT",
        "GOBBY_AGENT_DEPTH",
        "GOBBY_DAEMON_URL",
    ];

    /// A tool-chat principal minted through the hub's issuing function.
    struct ToolPrincipal {
        database_url: String,
        execution_id: uuid::Uuid,
        session_id: uuid::Uuid,
        credential_generation: i32,
        role_name: String,
        password: String,
    }

    impl ToolPrincipal {
        fn issue(database_url: &str, home: &Path, project_id: &str) -> anyhow::Result<Self> {
            let mut owner = Client::connect(database_url, NoTls)?;
            let machine = std::fs::read_to_string(home.join("machine_id"))?;
            let machine_id = uuid::Uuid::parse_str(machine.trim())?;
            let project_uuid = uuid::Uuid::parse_str(project_id)?;
            let execution_id = uuid::Uuid::new_v4();
            let session_id = uuid::Uuid::new_v4();
            owner.execute(
                "INSERT INTO sessions(id, external_id, machine_id, source, project_id)
                 VALUES ($1, $2, $3, 'test', $4)",
                &[
                    &session_id,
                    &format!("managed-anchor-{session_id}"),
                    &machine_id,
                    &project_uuid,
                ],
            )?;
            let password = format!("managed-anchor-{}", uuid::Uuid::new_v4().simple());
            let issued = owner.query_one(
                "SELECT role_name::TEXT, credential_generation
                 FROM gobby_agent_auth.issue_tool_principal(
                     $1, $2, $3, clock_timestamp() + INTERVAL '1 hour', $4
                 )",
                &[&execution_id, &session_id, &machine_id, &password],
            )?;
            Ok(Self {
                database_url: database_url.to_string(),
                execution_id,
                session_id,
                credential_generation: issued.get(1),
                role_name: issued.get(0),
                password,
            })
        }

        fn write_bootstrap(&self, home: &Path, project_id: &str) -> anyhow::Result<PathBuf> {
            let machine = std::fs::read_to_string(home.join("machine_id"))?;
            let connections = gobby_core::grant::DirectConnections::postgres(&self.database_url);
            let mut grant =
                gobby_core::grant::managed_direct_grant(project_id, machine.trim(), &connections);
            grant.principal.kind = gobby_core::grant::PrincipalKind::ToolChat;
            grant.principal.execution_id = Some(self.execution_id.to_string());
            grant.principal.session_id = Some(self.session_id.to_string());
            if let gobby_core::grant::PostgresCapability::Direct {
                dsn,
                role_name,
                credential_generation,
                ..
            } = &mut grant.capabilities.postgres
            {
                *dsn = format!(
                    "{}{}user={}&password={}",
                    self.database_url,
                    if self.database_url.contains('?') {
                        '&'
                    } else {
                        '?'
                    },
                    self.role_name,
                    self.password
                );
                role_name.clone_from(&self.role_name);
                *credential_generation = i64::from(self.credential_generation);
            }
            // The edits above change the payload, so the checksum is computed again over it.
            let grant = grant.with_checksum();
            let path =
                gobby_core::grant::write_managed_bootstrap(&home.join("tool-chat-grants"), &grant)?;
            Ok(path)
        }
    }

    impl ToolPrincipal {
        fn release(&self, owner: &mut Client) {
            let _ = owner.query_one(
                "SELECT gobby_agent_auth.revoke_principal($1, $2)",
                &[&self.execution_id, &self.credential_generation],
            );
            let _ = owner.execute("DELETE FROM sessions WHERE id = $1", &[&self.session_id]);
        }
    }

    fn write_anchor(directory: &Path, marker: &str) {
        std::fs::create_dir_all(directory).expect("create source directory");
        std::fs::write(
            directory.join("anchor.rs"),
            format!("pub fn anchored_marker() -> &'static str {{\n    \"{marker}\"\n}}\n"),
        )
        .expect("write anchor source");
    }

    fn index_checkout(
        root: &Path,
        home: &Path,
        project_id: &str,
        principal: &test_env::TestPrincipal,
    ) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_gcode"));
        command
            .current_dir(root)
            .arg("index")
            .arg("--project")
            .arg(root)
            .args(["--quiet", "--full", "--format", "json"]);
        let machine = std::fs::read_to_string(home.join("machine_id")).expect("read machine id");
        let connections = gobby_core::grant::DirectConnections::postgres(principal.database_url());
        let grant =
            gobby_core::grant::managed_direct_grant(project_id, machine.trim(), &connections);
        let path = gobby_core::grant::write_managed_bootstrap(&home.join("grants"), &grant)
            .expect("write managed index grant");
        command
            .env("GOBBY_HOME", home)
            .env("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", path);
        for name in AMBIENT_ENV {
            command.env_remove(name);
        }
        command.output().expect("run gcode index")
    }

    fn isolated_gobby_home(root: &Path) -> PathBuf {
        let home = root.join(".no-daemon-home");
        std::fs::create_dir_all(&home).expect("create isolated Gobby home");
        let machine = gobby_core::machine::read_local_machine_id().expect("read local machine id");
        std::fs::write(home.join("machine_id"), machine).expect("write isolated machine id");
        home
    }

    fn error_code(output: &Output) -> Option<String> {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        [stderr.as_ref(), stdout.as_ref()]
            .into_iter()
            .flat_map(|stream| stream.lines().rev())
            .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
            .find(|value| value.get("error").is_some() && value.get("message").is_some())
            .and_then(|value| value["error"].as_str().map(str::to_owned))
    }

    fn printed(output: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    /// The read finished, printed no replacement bytes, and was refused with the typed error.
    fn refused_without_replacement(output: &Output, completed: bool) -> bool {
        completed
            && !printed(output).contains(REPLACEMENT)
            && output.status.code() == Some(2)
            && error_code(output).as_deref() == Some(REFUSAL)
    }

    /// What a case reports when it fails: status facts only, never text the child printed.
    fn safe_facts(output: &Output, completed: bool) -> String {
        format!(
            "completed={completed} exit={:?} refusal_code={}",
            output.status.code(),
            error_code(output).as_deref() == Some(REFUSAL)
        )
    }

    /// The read finished, printed neither checkout's bytes, and left files out under the note.
    fn dropped_without_bytes(output: &Output, completed: bool) -> bool {
        let printed = printed(output);
        completed
            && output.status.success()
            && !printed.contains(AUTHORIZED)
            && !printed.contains(REPLACEMENT)
            && printed.contains(&format!("note: files dropped: {DROPPED} ({REFUSAL})"))
    }

    /// Each command answers for the indexed `id` exactly as for an id that was never indexed.
    /// `ID` in a command stands for the id asked about.
    fn assert_answers_as_unknown(fixture: &ToolChatFixture, id: &str, commands: &[&[&str]]) {
        assert_answers_alike(fixture, id, UNKNOWN_ID, commands);
    }

    /// Each command answers for `excluded_id` exactly as for `unknown_id`, apart from the id.
    fn assert_answers_alike(
        fixture: &ToolChatFixture,
        excluded_id: &str,
        unknown_id: &str,
        commands: &[&[&str]],
    ) {
        let ask = |command: &[&str], id: &str| {
            let args: Vec<&str> = command
                .iter()
                .map(|word| if *word == "ID" { id } else { *word })
                .collect();
            fixture.tool_chat(fixture.checkout(), &args)
        };
        for command in commands {
            let (excluded, excluded_completed) = ask(command, excluded_id);
            let (unknown, unknown_completed) = ask(command, unknown_id);
            let same = excluded.status.code() == unknown.status.code()
                && printed(&excluded).replace(excluded_id, "ID")
                    == printed(&unknown).replace(unknown_id, "ID");
            assert!(
                excluded_completed && unknown_completed && same,
                "{} for an excluded symbol: {}; for an unknown one: {}",
                command[0],
                safe_facts(&excluded, excluded_completed),
                safe_facts(&unknown, unknown_completed)
            );
        }
    }

    /// The `total` a JSON search page reports.
    fn reported_total(fixture: &ToolChatFixture, command: &str) -> Option<u64> {
        let (output, completed) = fixture.tool_chat(
            fixture.checkout(),
            &[command, "anchored_marker", "--format", "json"],
        );
        assert!(
            completed && output.status.success(),
            "{command}: {}",
            safe_facts(&output, completed)
        );
        serde_json::from_slice::<Value>(&output.stdout).ok()?["total"].as_u64()
    }

    /// A match that only the index still has is not counted.
    fn assert_total_leaves_out_swapped_file(fixture: &ToolChatFixture, command: &str) {
        assert!(
            reported_total(fixture, command).is_some_and(|total| total > 0),
            "{command}: held"
        );
        fixture.swap_source_for_replacement();
        assert_eq!(
            reported_total(fixture, command),
            Some(0),
            "{command}: swapped"
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_reads_its_held_checkout() {
        let fixture = ToolChatFixture::new("held-checkout");
        let (output, completed) =
            fixture.tool_chat(fixture.checkout(), &["symbol-at", "src/anchor.rs:2"]);
        assert!(
            completed && output.status.success() && printed(&output).contains(AUTHORIZED),
            "symbol-at in the held checkout: {}",
            safe_facts(&output, completed)
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_symbol_at_never_reads_a_replaced_directory() {
        let fixture = ToolChatFixture::new("replaced-directory-symbol-at");
        fixture.swap_source_for_replacement();
        let (output, completed) =
            fixture.tool_chat(fixture.checkout(), &["symbol-at", "src/anchor.rs:2"]);
        assert!(
            refused_without_replacement(&output, completed),
            "symbol-at under a replaced directory: {}",
            safe_facts(&output, completed)
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_grep_never_reads_a_replaced_directory() {
        let fixture = ToolChatFixture::new("replaced-directory-grep");
        fixture.swap_source_for_replacement();
        let (output, completed) = fixture.tool_chat(fixture.checkout(), &["grep", "-F", "26341"]);
        let printed = printed(&output);
        assert!(
            completed
                && output.status.success()
                && !printed.contains(AUTHORIZED)
                && !printed.contains(REPLACEMENT)
                && printed.contains(&format!("note: files dropped: {DROPPED} ({REFUSAL})")),
            "grep under a replaced directory: {}",
            safe_facts(&output, completed)
        );
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_does_not_block_on_a_special_file() {
        let fixture = ToolChatFixture::new("special-file");
        fixture.swap_file_for_fifo();
        let (output, completed) =
            fixture.tool_chat(fixture.checkout(), &["symbol-at", "src/anchor.rs:2"]);
        assert!(
            refused_without_replacement(&output, completed),
            "symbol-at on a FIFO: {}",
            safe_facts(&output, completed)
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_refuses_a_pathname_project_selector() {
        let fixture = ToolChatFixture::new("pathname-selector");
        let checkout = fixture.checkout().to_string_lossy().into_owned();
        let (output, completed) = fixture.tool_chat(
            fixture.checkout(),
            &["search-symbol", "anchored_marker", "--project", &checkout],
        );
        assert!(
            refused_without_replacement(&output, completed),
            "a pathname project selector: {}",
            safe_facts(&output, completed)
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_refuses_discovery_from_a_subdirectory() {
        let fixture = ToolChatFixture::new("subdirectory-discovery");
        let (output, completed) = fixture.tool_chat(
            &fixture.checkout().join("src"),
            &["symbol-at", "src/anchor.rs:2"],
        );
        assert!(
            refused_without_replacement(&output, completed),
            "implicit discovery from a subdirectory: {}",
            safe_facts(&output, completed)
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_refuses_an_unconverted_command() {
        let fixture = ToolChatFixture::new("unconverted-command");
        let (output, completed) = fixture.tool_chat(
            fixture.checkout(),
            &["index", "--files", "src/anchor.rs", "--format", "json"],
        );
        assert!(
            refused_without_replacement(&output, completed),
            "an unconverted command: {}",
            safe_facts(&output, completed)
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_refuses_graph_reads_that_open_files_by_pathname() {
        let fixture = ToolChatFixture::new("graph-view-module");
        for seed in [["--file", "src/anchor.rs"], ["--module", "anchor"]] {
            let (output, completed) = fixture.tool_chat(
                fixture.checkout(),
                &["graph", "view", "--view", "mcg", seed[0], seed[1]],
            );
            assert!(
                refused_without_replacement(&output, completed)
                    && printed(&output).contains("by pathname"),
                "graph view by {}: {}",
                seed[0],
                safe_facts(&output, completed)
            );
        }
        let (output, completed) = fixture.tool_chat(fixture.checkout(), &["graph", "overview"]);
        assert!(
            refused_without_replacement(&output, completed),
            "graph overview: {}",
            safe_facts(&output, completed)
        );
    }

    /// The fixture has no graph store, so a symbol view prints its seed and no edges.
    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_symbol_views_never_name_a_seed_in_a_replaced_directory() {
        let fixture = ToolChatFixture::new("graph-view-symbol");
        let id = fixture.symbol_id("anchored_marker");
        let views: [&[&str]; 2] = [
            &["graph", "view", "--view", "fcg", "--symbol", "ID"],
            &[
                "graph",
                "view",
                "--view",
                "class-hierarchy",
                "--symbol",
                "ID",
            ],
        ];
        for view in views {
            let mut held = view.to_vec();
            held[5] = &id;
            assert_lists_held_path(&fixture, &held, "anchored_marker");
        }
        fixture.swap_source_for_replacement();
        assert_answers_as_unknown(&fixture, &id, &views);
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_ambiguous_view_seed_names_no_file() {
        let fixture = ToolChatFixture::with_anchors_in("graph-view-ambiguous", &["src", "other"]);
        let (output, completed) = fixture.tool_chat(
            fixture.checkout(),
            &[
                "graph",
                "view",
                "--view",
                "fcg",
                "--symbol",
                "anchored_marker",
            ],
        );
        let printed = printed(&output);
        assert!(
            completed
                && printed.contains("Ambiguous symbol")
                && printed.contains("not listed for a held checkout")
                && !printed.contains("anchor.rs"),
            "an ambiguous seed: {}",
            safe_facts(&output, completed)
        );
    }

    /// The fixture's one file is a community of its own.
    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_communities_leave_out_a_replaced_directory() {
        let fixture = ToolChatFixture::new("graph-view-communities");
        let held = [
            "graph",
            "view",
            "--view",
            "communities",
            "--community",
            "src/anchor.rs",
        ];
        assert_lists_held_path(&fixture, &held, "src/anchor.rs");

        let list = ["graph", "view", "--view", "communities", "--min-size", "1"];
        assert_lists_held_path(&fixture, &list, "community:");
        assert_drops_swapped_path(&fixture, &list, "community:");
        let (output, completed) = fixture.tool_chat(fixture.checkout(), &list);
        assert!(
            completed && !printed(&output).contains("No stored import communities"),
            "a stored partition reported as missing: {}",
            safe_facts(&output, completed)
        );

        let detail: &[&str] = &[
            "graph",
            "view",
            "--view",
            "communities",
            "--community",
            "ID",
        ];
        assert_answers_alike(&fixture, "src/anchor.rs", "src/absent.rs", &[detail]);
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_symbol_reads_its_held_checkout() {
        let fixture = ToolChatFixture::new("held-checkout-symbol");
        let id = fixture.symbol_id("anchored_marker");
        let (output, completed) = fixture.tool_chat(fixture.checkout(), &["symbol", &id]);
        assert!(
            completed && output.status.success() && printed(&output).contains(AUTHORIZED),
            "symbol in the held checkout: {}",
            safe_facts(&output, completed)
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_symbol_never_reads_a_replaced_directory() {
        let fixture = ToolChatFixture::new("replaced-directory-symbol");
        let id = fixture.symbol_id("anchored_marker");
        fixture.swap_source_for_replacement();
        assert_answers_as_unknown(
            &fixture,
            &id,
            &[
                &["symbol", "ID", "--format", "text"],
                &["symbol", "ID", "--format", "json"],
            ],
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_symbols_reads_its_held_checkout() {
        let fixture = ToolChatFixture::new("held-checkout-symbols");
        let id = fixture.symbol_id("anchored_marker");
        let (output, completed) = fixture.tool_chat(fixture.checkout(), &["symbols", &id]);
        assert!(
            completed && output.status.success() && printed(&output).contains(AUTHORIZED),
            "symbols in the held checkout: {}",
            safe_facts(&output, completed)
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_symbols_drops_a_replaced_directory() {
        let fixture = ToolChatFixture::new("replaced-directory-symbols");
        let id = fixture.symbol_id("anchored_marker");
        fixture.swap_source_for_replacement();
        assert_answers_as_unknown(
            &fixture,
            &id,
            &[
                &["symbols", "ID", "--format", "text"],
                &["symbols", "ID", "--format", "json"],
            ],
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_outline_reads_its_held_checkout() {
        let fixture = ToolChatFixture::new("held-checkout-outline");
        let (output, completed) =
            fixture.tool_chat(fixture.checkout(), &["outline", "src/anchor.rs"]);
        assert!(
            completed && output.status.success() && printed(&output).contains("anchored_marker"),
            "outline in the held checkout: {}",
            safe_facts(&output, completed)
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_outline_refuses_a_replaced_directory() {
        let fixture = ToolChatFixture::new("replaced-directory-outline");
        fixture.swap_source_for_replacement();
        let (output, completed) =
            fixture.tool_chat(fixture.checkout(), &["outline", "src/anchor.rs"]);
        assert!(
            refused_without_replacement(&output, completed),
            "outline under a replaced directory: {}",
            safe_facts(&output, completed)
        );
    }

    /// A many-file read in the held checkout finishes and names the indexed `path`.
    fn assert_lists_held_path(fixture: &ToolChatFixture, args: &[&str], path: &str) {
        let (output, completed) = fixture.tool_chat(fixture.checkout(), args);
        assert!(
            completed && output.status.success() && printed(&output).contains(path),
            "{} in the held checkout: {}",
            args[0],
            safe_facts(&output, completed)
        );
    }

    /// After the swap, a many-file read leaves the row at `path` out under the note.
    fn assert_drops_swapped_path(fixture: &ToolChatFixture, args: &[&str], path: &str) {
        fixture.swap_source_for_replacement();
        let (output, completed) = fixture.tool_chat(fixture.checkout(), args);
        assert!(
            dropped_without_bytes(&output, completed) && !printed(&output).contains(path),
            "{} under a replaced directory: {}",
            args[0],
            safe_facts(&output, completed)
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_search_symbol_reads_its_held_checkout() {
        let fixture = ToolChatFixture::new("held-checkout-search-symbol");
        assert_lists_held_path(
            &fixture,
            &["search-symbol", "anchored_marker"],
            "src/anchor.rs",
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_search_symbol_drops_a_replaced_directory() {
        let fixture = ToolChatFixture::new("replaced-directory-search-symbol");
        assert_drops_swapped_path(
            &fixture,
            &["search-symbol", "anchored_marker"],
            "src/anchor.rs",
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_search_reads_its_held_checkout() {
        let fixture = ToolChatFixture::new("held-checkout-search");
        assert_lists_held_path(&fixture, &["search", "anchored_marker"], "src/anchor.rs");
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_search_drops_a_replaced_directory() {
        let fixture = ToolChatFixture::new("replaced-directory-search");
        assert_drops_swapped_path(&fixture, &["search", "anchored_marker"], "src/anchor.rs");
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_search_text_reads_its_held_checkout() {
        let fixture = ToolChatFixture::new("held-checkout-search-text");
        assert_lists_held_path(
            &fixture,
            &["search-text", "anchored_marker"],
            "src/anchor.rs",
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_search_text_drops_a_replaced_directory() {
        let fixture = ToolChatFixture::new("replaced-directory-search-text");
        assert_drops_swapped_path(
            &fixture,
            &["search-text", "anchored_marker"],
            "src/anchor.rs",
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_search_totals_leave_out_a_replaced_directory() {
        let text = ToolChatFixture::new("replaced-directory-text-total");
        assert_total_leaves_out_swapped_file(&text, "search-text");
        let content = ToolChatFixture::new("replaced-directory-content-total");
        assert_total_leaves_out_swapped_file(&content, "search-content");
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_search_content_reads_its_held_checkout() {
        let fixture = ToolChatFixture::new("held-checkout-search-content");
        assert_lists_held_path(
            &fixture,
            &["search-content", "anchored_marker"],
            "src/anchor.rs",
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_search_content_drops_a_replaced_directory() {
        let fixture = ToolChatFixture::new("replaced-directory-search-content");
        assert_drops_swapped_path(
            &fixture,
            &["search-content", "anchored_marker"],
            "src/anchor.rs",
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_tree_reads_its_held_checkout() {
        let fixture = ToolChatFixture::new("held-checkout-tree");
        assert_lists_held_path(&fixture, &["tree", "--format", "json"], "src/anchor.rs");
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_tree_drops_a_replaced_directory() {
        let fixture = ToolChatFixture::new("replaced-directory-tree");
        assert_drops_swapped_path(&fixture, &["tree", "--format", "json"], "src/anchor.rs");
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_repo_outline_reads_its_held_checkout() {
        let fixture = ToolChatFixture::new("held-checkout-repo-outline");
        assert_lists_held_path(
            &fixture,
            &["repo-outline", "--format", "json"],
            "src/anchor.rs",
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_repo_outline_drops_a_replaced_directory() {
        let fixture = ToolChatFixture::new("replaced-directory-repo-outline");
        assert_drops_swapped_path(
            &fixture,
            &["repo-outline", "--format", "json"],
            "src/anchor.rs",
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_kinds_reads_its_held_checkout() {
        let fixture = ToolChatFixture::new("held-checkout-kinds");
        assert_lists_held_path(&fixture, &["kinds"], "function");
    }

    /// The fixture's only function is in the swapped directory, so its kind is left out too.
    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_kinds_drops_a_replaced_directory() {
        let fixture = ToolChatFixture::new("replaced-directory-kinds");
        assert_drops_swapped_path(&fixture, &["kinds"], "function");
    }

    /// The fixture has no graph store, so a graph read answers empty. These cases show only that
    /// `callers` runs through the held checkout and exits 0 instead of being refused.
    fn assert_graph_read_runs(fixture: &ToolChatFixture, situation: &str) {
        let (output, completed) =
            fixture.tool_chat(fixture.checkout(), &["callers", "anchored_marker"]);
        let printed = printed(&output);
        assert!(
            completed
                && output.status.success()
                && error_code(&output).is_none()
                && !printed.contains(AUTHORIZED)
                && !printed.contains(REPLACEMENT),
            "callers {situation}: {}",
            safe_facts(&output, completed)
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_callers_runs_in_its_held_checkout() {
        let fixture = ToolChatFixture::new("held-checkout-callers");
        assert_graph_read_runs(&fixture, "in the held checkout");
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_callers_runs_under_a_replaced_directory() {
        let fixture = ToolChatFixture::new("replaced-directory-callers");
        fixture.swap_source_for_replacement();
        assert_graph_read_runs(&fixture, "under a replaced directory");
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_path_names_endpoints_in_its_held_checkout() {
        let fixture = ToolChatFixture::new("held-checkout-path");
        let id = fixture.symbol_id("anchored_marker");
        assert_lists_held_path(&fixture, &["path", &id, &id], "anchored_marker");
    }

    /// Both ends are given by ID, so a printed name could come only from the indexed symbol.
    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn tool_chat_path_never_names_an_endpoint_in_a_replaced_directory() {
        let fixture = ToolChatFixture::new("replaced-directory-path");
        let id = fixture.symbol_id("anchored_marker");
        fixture.swap_source_for_replacement();
        assert_answers_as_unknown(
            &fixture,
            &id,
            &[
                &["path", "ID", "ID", "--format", "text"],
                &["path", "ID", "ID", "--format", "json"],
            ],
        );
    }

    fn cleanup_project(conn: &mut Client, project_id: &str) -> anyhow::Result<()> {
        let project_id = uuid::Uuid::parse_str(project_id)?;
        for statement in [
            "DELETE FROM gobby_agent_auth.principal_bindings WHERE project_id = $1",
            "DELETE FROM sessions WHERE project_id = $1",
            "DELETE FROM code_indexed_file_states WHERE project_id = $1",
            "DELETE FROM code_indexed_project_states WHERE project_id = $1",
            "DELETE FROM code_calls WHERE project_id = $1",
            "DELETE FROM code_imports WHERE project_id = $1",
            "DELETE FROM code_symbols WHERE project_id = $1",
            "DELETE FROM code_content_chunks WHERE project_id = $1",
            "DELETE FROM code_indexed_files WHERE project_id = $1",
            "DELETE FROM code_indexed_projects WHERE id = $1",
            "DELETE FROM project_checkouts WHERE project_id = $1",
            "DELETE FROM projects WHERE id = $1",
        ] {
            conn.execute(statement, &[&project_id])?;
        }
        Ok(())
    }
}

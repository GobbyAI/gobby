fn count_run_step(workflow: &str, command: &str) -> usize {
    workflow
        .lines()
        .filter(|line| line.trim() == format!("run: {command}"))
        .count()
}

const RELEASE_WORKFLOWS: [(&str, &str); 2] = [
    (
        "gcode",
        include_str!("../../../.github/workflows/release-gcode.yml"),
    ),
    (
        "ghook",
        include_str!("../../../.github/workflows/release-ghook.yml"),
    ),
];

const GH_RELEASE_CREATE: &str = r#"gh release create "$tag" "${assets[@]}" --repo "$GITHUB_REPOSITORY" --generate-notes --verify-tag"#;
const TAIKI_INSTALL_ACTION_SHA: &str = "f5b277aa8941a90c16bc1cd6ab9363e0502b7d31";
const ACTIONS_CHECKOUT_SHA: &str = "3d3c42e5aac5ba805825da76410c181273ba90b1";
const DTOLNAY_RUST_TOOLCHAIN_SHA: &str = "29eef336d9b2848a0b548edc03f92a220660cdb8";
const ACTIONS_CACHE_SHA: &str = "55cc8345863c7cc4c66a329aec7e433d2d1c52a9";
const ACTIONS_UPLOAD_ARTIFACT_SHA: &str = "cf430e030ddbb5b0abf93d22962f4752f3646cd9";

#[test]
fn ci_postgres_job_runs_all_gcode_tests_serially() {
    let workflow = include_str!("../../../.github/workflows/rust-ci.yml");
    let job = workflow
        .split_once("\n  postgres-backed-tests:\n")
        .expect("PostgreSQL test job")
        .1
        .split_once("\n  coverage:\n")
        .expect("following coverage job")
        .0;
    let commands: Vec<_> = job
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("run: cargo nextest run") && line.contains("-p gobby-code"))
        .collect();
    assert_eq!(
        commands,
        ["run: cargo nextest run --profile ci -p gobby-code --test-threads 1"],
        "Every DB-gated module must run, including modules without serial_db in their names; nextest processes must serialize their shared database access"
    );
}

fn release_upload_marker(workflow: &str) -> Option<usize> {
    workflow
        .find("softprops/action-gh-release")
        .or_else(|| workflow.find("gh release create"))
}

#[test]
fn release_workflows_check_each_crate_with_its_default_features() {
    // Every shipped binary is built with its default feature set, and that is
    // the only configuration the workflows check: the set members (gcode,
    // ghook, gdaemon) all depend on a postgres-backed daemon, so a
    // `--no-default-features` build proves nothing we ship (#21533). The
    // binary-only crate (gobby-hooks) has no lib target, so
    // `cargo test --doc -p <pkg>` errors with "no library targets found" and
    // must NOT appear in its workflow.
    let lib_cases = [(
        include_str!("../../../.github/workflows/release-gcode.yml"),
        "gobby-code",
    )];
    let bin_cases = [(
        include_str!("../../../.github/workflows/release-ghook.yml"),
        "gobby-hooks",
    )];

    for (workflow, package) in lib_cases.iter().chain(bin_cases.iter()).copied() {
        assert_eq!(
            count_run_step(
                workflow,
                &format!("cargo clippy -p {package} -- -D warnings")
            ),
            1,
            "{package} default clippy step count"
        );
        assert_eq!(
            count_run_step(
                workflow,
                &format!("cargo nextest run --profile ci -p {package}")
            ),
            1,
            "{package} default test step count"
        );
    }

    for (workflow, package) in lib_cases {
        assert_eq!(
            count_run_step(workflow, &format!("cargo test --doc -p {package}")),
            1,
            "{package} default doctest step count"
        );
    }

    for (workflow, package) in bin_cases {
        assert_eq!(
            count_run_step(workflow, &format!("cargo test --doc -p {package}")),
            0,
            "{package} is binary-only and must not run doctests"
        );
    }
}

#[test]
fn no_workflow_builds_without_default_features() {
    let workflows = [
        (
            "rust-ci",
            include_str!("../../../.github/workflows/rust-ci.yml"),
        ),
        (
            "release-gcore",
            include_str!("../../../.github/workflows/release-gcore.yml"),
        ),
        (
            "release-gdaemon",
            include_str!("../../../.github/workflows/release-gdaemon.yml"),
        ),
    ];
    for (name, workflow) in workflows.iter().copied().chain(RELEASE_WORKFLOWS) {
        assert!(
            !workflow.contains("--no-default-features"),
            "{name}.yml still builds without default features"
        );
    }
}

#[test]
fn release_gcore_uses_workspace_validation() {
    let workflow = include_str!("../../../.github/workflows/release-gcore.yml");

    assert_eq!(
        count_run_step(
            workflow,
            "cargo clippy -p gobby-core --all-targets -- -D warnings"
        ),
        1,
        "gobby-core release default clippy step count"
    );
    assert_eq!(
        count_run_step(
            workflow,
            "cargo nextest run --profile ci --workspace -E 'not binary(catalog_manifest_freshness)'"
        ),
        1,
        "gobby-core release default test step count"
    );
    assert_eq!(
        count_run_step(workflow, "cargo test --doc --workspace"),
        1,
        "gobby-core release default doctest step count"
    );
}

/// Rows that need a store fail without one, so a release starts its stores before its first test.
/// Only the gcode rows, which release-gcore's workspace run includes, need the vector store.
#[test]
fn release_tests_start_their_stores_first() {
    const GRAPH: &[&str] = &["test-postgres", "test-falkordb"];
    const GRAPH_AND_VECTOR: &[&str] = &["test-postgres", "test-falkordb", "test-qdrant"];
    for (name, workflow, stores) in [
        (
            "release-gcore",
            include_str!("../../../.github/workflows/release-gcore.yml"),
            GRAPH_AND_VECTOR,
        ),
        (
            "release-gdaemon",
            include_str!("../../../.github/workflows/release-gdaemon.yml"),
            GRAPH,
        ),
        (
            "release-gcode",
            include_str!("../../../.github/workflows/release-gcode.yml"),
            GRAPH_AND_VECTOR,
        ),
    ] {
        let before_tests: Vec<_> = workflow
            .lines()
            .map(str::trim)
            .take_while(|line| !line.starts_with("run: cargo nextest run"))
            .collect();
        for action in stores {
            assert!(
                before_tests.contains(&format!("uses: ./.github/actions/{action}").as_str()),
                "{name}.yml runs its tests without {action}"
            );
        }
    }
}

#[test]
fn release_workflows_use_github_cli_release_creation() {
    for (tool, workflow) in RELEASE_WORKFLOWS {
        assert!(
            !workflow.contains("softprops/action-gh-release"),
            "release-{tool}.yml should use the GitHub CLI instead of softprops"
        );
        assert!(
            workflow.contains("GH_TOKEN: ${{ github.token }}"),
            "release-{tool}.yml should authenticate gh with github.token"
        );
        assert!(
            !workflow.contains("GITHUB_RELEASE_TOKEN"),
            "release-{tool}.yml should use GH_TOKEN instead of custom auth env"
        );
        assert!(
            !workflow.contains("gh auth login --with-token"),
            "release-{tool}.yml should let gh consume GH_TOKEN directly"
        );
        assert!(
            workflow.contains(GH_RELEASE_CREATE),
            "release-{tool}.yml should create the release with repo context, assets, generated notes, and tag verification"
        );
        assert!(
            workflow.contains(&format!(
                "assets=({tool}-*.tar.gz {tool}-*.zip {tool}-*.tar.gz.sha256 {tool}-*.zip.sha256)"
            )),
            "release-{tool}.yml should include archive-specific checksum files in the gh release asset array"
        );
    }
}

#[test]
fn ci_workflow_pins_taiki_install_actions_by_sha() {
    let workflow = include_str!("../../../.github/workflows/rust-ci.yml");

    assert_eq!(
        workflow.matches("taiki-e/install-action@nextest").count(),
        0
    );
    assert_eq!(
        workflow
            .matches("taiki-e/install-action@cargo-llvm-cov")
            .count(),
        0
    );
    assert_eq!(
        workflow
            .matches(&format!(
                "taiki-e/install-action@{TAIKI_INSTALL_ACTION_SHA}"
            ))
            .count(),
        4
    );
    assert!(workflow.contains("tool: nextest"));
    assert!(workflow.contains("tool: cargo-llvm-cov"));
}

#[test]
fn ci_workflow_pins_core_actions_by_sha() {
    let workflow = include_str!("../../../.github/workflows/rust-ci.yml");

    assert_eq!(
        workflow
            .matches(&format!("actions/checkout@{ACTIONS_CHECKOUT_SHA}"))
            .count(),
        4
    );
    assert_eq!(workflow.matches("actions/checkout@v4").count(), 0);
    assert_eq!(workflow.matches("persist-credentials: false").count(), 4);

    assert_eq!(
        workflow
            .matches(&format!(
                "dtolnay/rust-toolchain@{DTOLNAY_RUST_TOOLCHAIN_SHA}"
            ))
            .count(),
        4
    );
    assert_eq!(workflow.matches("dtolnay/rust-toolchain@stable").count(), 0);
    assert_eq!(workflow.matches("toolchain: stable").count(), 4);

    assert_eq!(
        workflow
            .matches(&format!("actions/cache@{ACTIONS_CACHE_SHA}"))
            .count(),
        4
    );
    assert_eq!(workflow.matches("actions/cache@v4").count(), 0);

    assert_eq!(
        workflow
            .matches(&format!(
                "actions/upload-artifact@{ACTIONS_UPLOAD_ARTIFACT_SHA}"
            ))
            .count(),
        1
    );
    assert_eq!(workflow.matches("actions/upload-artifact@v4").count(), 0);
}

#[test]
fn ci_workflow_runs_postgres_backed_rust_tests_without_standalone_setup() {
    let workflow = include_str!("../../../.github/workflows/rust-ci.yml");

    assert!(workflow.contains("postgres-backed-tests:"));
    // The gtest-support hub guard admits only ports 60892-60900, so the job's
    // container and every URL that reaches it use 60892.
    assert!(workflow.contains("--publish 127.0.0.1:60892:5432 \\"));
    assert!(
        workflow.contains(
            "DATABASE_URL: postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test"
        )
    );
    assert!(workflow.contains(
        "GOBBY_SCHEMA_TEST_DATABASE_URL: postgresql://gobby:gobby_dev@127.0.0.1:60892/gobby"
    ));
    assert!(workflow.contains(
        "GCODE_POSTGRES_TEST_DATABASE_URL: postgresql://gobby:gobby_dev@127.0.0.1:60892/gobby_gcode_test"
    ));
    assert!(workflow.contains(
        "GOBBY_SCHEMA_TEST_DATABASE_URL: postgresql://gobby:gobby_dev@127.0.0.1:60892/gobby_pool_test"
    ));
    assert_eq!(workflow.matches("127.0.0.1:15432").count(), 0);
    assert!(workflow.contains("docker build \\"));
    assert!(workflow.contains("--build-arg PG_SEARCH_VERSION=0.23.4 \\"));
    assert!(workflow.contains(
        "--build-arg PG_SEARCH_SHA256=6b042d61d156ca5fdcb1c417e291d90bffe3026848890be30bf6e578146b4676 \\"
    ));
    assert!(workflow.contains("docker run --detach \\"));
    assert!(workflow.contains("SELECT 1 FROM pg_extension WHERE extname='pg_search'"));
    assert!(workflow.contains("CREATE DATABASE gobby_gcode_test"));
    // A fresh database is cloned from template1, so the image's initdb.d
    // pg_search is not inherited and the serial_db schema apply fails without
    // this step.
    assert!(workflow.contains("-d gobby_gcode_test \\"));
    assert!(workflow.contains("CREATE EXTENSION IF NOT EXISTS pg_search"));
    assert!(workflow.contains("> \"$GOBBY_HOME/machine_id\""));
    assert!(
        workflow
            .contains("cargo test -p gobby-code --features test-support --test projection_stale")
    );

    // gcode runs only under the daemon's grant: the standalone schema setup and
    // the FalkorDB-backed graph_standalone lane are retired (#21045).
    assert!(!workflow.contains("gcode setup"));
    assert!(!workflow.contains("-- setup"));
    assert!(!workflow.contains("graph_standalone"));
    assert!(!workflow.contains("GCODE_GRAPH_STANDALONE"));
    assert!(!workflow.contains("falkordb/falkordb"));
}

#[test]
fn release_workflows_generate_and_upload_archive_checksums() {
    for (tool, workflow) in RELEASE_WORKFLOWS {
        let checksum_step = workflow
            .find("name: Generate SHA-256 checksums")
            .unwrap_or_else(|| panic!("release-{tool}.yml missing checksum generation step"));
        let release_upload = release_upload_marker(workflow)
            .unwrap_or_else(|| panic!("release-{tool}.yml missing GitHub release upload"));

        assert!(
            checksum_step < release_upload,
            "release-{tool}.yml should generate checksums before release upload"
        );

        let checksum_body = &workflow[checksum_step..release_upload];
        assert!(
            checksum_body.contains(&format!("{tool}-*.tar.gz")),
            "release-{tool}.yml should generate tar.gz checksums"
        );
        assert!(
            checksum_body.contains(&format!("{tool}-*.zip")),
            "release-{tool}.yml should generate zip checksums"
        );
        assert!(
            checksum_body.contains(r#"sha256sum "$asset" > "$asset.sha256""#),
            "release-{tool}.yml should write per-asset checksum files"
        );
        assert!(
            checksum_body.contains("shell: bash"),
            "release-{tool}.yml should run checksum generation with bash"
        );

        let release_body = &workflow[release_upload..];
        assert!(
            workflow[checksum_step..].contains(&format!(
                "assets=({tool}-*.tar.gz {tool}-*.zip {tool}-*.tar.gz.sha256 {tool}-*.zip.sha256)"
            )),
            "release-{tool}.yml should add archive-specific checksum files to the gh release asset array"
        );
        assert!(
            release_body.contains(GH_RELEASE_CREATE),
            "release-{tool}.yml should upload checksum files during gh release create"
        );
    }
}

#[test]
fn ci_coverage_job_frees_runner_disk_first() {
    const FREE_DISK: &str =
        "sudo rm -rf /usr/local/lib/android /usr/share/dotnet /opt/ghc /usr/local/.ghcup";
    let workflow = include_str!("../../../.github/workflows/rust-ci.yml");
    // The job's own lines are blank or indented deeper than a job key.
    let mut job = workflow
        .split_once("\n  coverage:\n")
        .expect("coverage job")
        .1
        .lines()
        .take_while(|line| line.trim().is_empty() || line.starts_with("   "));
    job.find(|line| *line == "    steps:")
        .expect("coverage job steps");
    let mut steps = job.skip_while(|line| !line.starts_with("      - "));
    let first = steps.next().expect("first coverage step").trim();
    let body: Vec<&str> = steps
        .take_while(|line| !line.starts_with("      - "))
        .map(str::trim)
        .collect();
    assert!(
        body.contains(&FREE_DISK),
        "the instrumented coverage build exhausts runner disk unless the job's first step runs `{FREE_DISK}`; the first step is `{first}`"
    );
    assert_eq!(
        first, "- name: Free runner disk for the instrumented build",
        "the disk cleanup must be the coverage job's first step"
    );
}

#[test]
fn release_workflows_sign_checksums() {
    let workflows = [
        include_str!("../../../.github/workflows/release-gcode.yml"),
        include_str!("../../../.github/workflows/release-ghook.yml"),
        include_str!("../../../.github/workflows/release-gclient.yml"),
        include_str!("../../../.github/workflows/release-gdaemon.yml"),
        include_str!("../../../.github/workflows/release-gmcp.yml"),
        include_str!("../../../.github/workflows/release-gterminal.yml"),
    ];
    for workflow in workflows {
        let (name, _) = workflow.split_once('\n').unwrap();
        let (_, job) = workflow.split_once("\n  release:\n").expect(name);
        let (prepare, upload) = job.split_once("- name: Create GitHub Release").expect(name);
        let (checksums, signing) = prepare.split_once("- name: Sign checksums").expect(name);
        assert!(checksums.contains("environment: release"), "{name}");
        assert!(
            checksums.contains(&format!("actions/checkout@{ACTIONS_CHECKOUT_SHA}")),
            "{name}"
        );
        assert!(checksums.contains("persist-credentials: false"), "{name}");
        assert!(
            checksums.contains("- name: Generate SHA-256 checksums"),
            "{name}"
        );
        assert!(
            signing.contains("scripts/release/sign_release.sh\" sums"),
            "{name}"
        );
        assert!(
            signing.contains("GOBBY_RELEASE_SIGNING_KEY: ${{ secrets.GOBBY_RELEASE_SIGNING_KEY }}"),
            "{name}"
        );
        assert!(upload.contains("SHA256SUMS SHA256SUMS.sig"), "{name}");
        assert!(signing.contains(" > release-tag"), "{name}");
        assert!(
            upload.contains("release-tag SHA256SUMS SHA256SUMS.sig"),
            "{name}"
        );
        assert!(upload.contains(GH_RELEASE_CREATE), "{name}");
    }
}

#[test]
fn release_gmcp_builds_and_uploads_six_targets() {
    let workflow = include_str!("../../../.github/workflows/release-gmcp.yml");
    for required in [
        "- \"gmcp-v*\"",
        "Verify tag matches Cargo.toml version",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "aarch64-unknown-linux-gnu",
        "x86_64-unknown-linux-gnu",
        "aarch64-pc-windows-msvc",
        "x86_64-pc-windows-msvc",
        "cargo publish -p gobby-mcp",
        "gmcp-*.tar.gz.sha256 gmcp-*.zip.sha256",
        GH_RELEASE_CREATE,
    ] {
        assert!(
            workflow.contains(required),
            "missing gmcp release contract {required}"
        );
    }
}

#[test]
fn release_client_depends_on_current_terminal_version() {
    let client = include_str!("../../gclient/Cargo.toml");
    let terminal = include_str!("../../gterminal/Cargo.toml");
    let (_, version) = terminal
        .lines()
        .find_map(|line| line.split_once("version = "))
        .unwrap();
    let dependency = client
        .lines()
        .find(|line| line.starts_with("gobby-terminal = "))
        .unwrap();
    assert!(
        dependency.contains(&format!("version = {version},")),
        "gclient must publish against gterm's manifest version {version}"
    );
}

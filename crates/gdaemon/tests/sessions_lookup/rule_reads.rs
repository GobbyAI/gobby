//! The message, run, project, checkout and session folder reads behind rule conditions. Each
//! contract is checked twice: over the rule pass's reads, and over the step check's reads inside
//! that check's own transaction.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use gobby_agents::messaging::mailbox::queue_web_chat_in;
use gobby_agents::runs::RunRowRead;
use gobby_agents::runs::store::HubRuns;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_daemon::hook_rule_queries::{HookRuleHost, HookRuleSessionQueries, step_helper_reads};
use gobby_sessions::ports::ProjectScope;
use gobby_workflows::condition::HelperError;
use gobby_workflows::condition::rule_queries::{AgentRunRecord, MessageRecord, SessionQueries};
use serde_json::json;
use tempfile::TempDir;
use uuid::Uuid;

use super::{AWAY_SESSION, HOME_TASK, MACHINE, PROJECT, SESSION, seeded};

const RUN: &str = "56000000-0000-4000-8000-000000000001";
const WORKTREE: &str = "57000000-0000-4000-8000-000000000001";
const HOLDER: &str = "52000000-0000-4000-8000-000000000009";
const ABSENT: &str = "5f000000-0000-4000-8000-00000000000f";
const ROLE: &str = "fixture-role";

fn uuid(text: &str) -> Uuid {
    text.parse().expect("fixture UUID")
}

/// A canonical temporary folder standing in for the hub's filesystem.
struct Host {
    _folder: TempDir,
    root: PathBuf,
}

impl Host {
    fn new() -> Self {
        let folder = TempDir::new().expect("host folder");
        let root = folder.path().canonicalize().expect("canonical host folder");
        Self {
            _folder: folder,
            root,
        }
    }

    fn reads(&self) -> HookRuleHost {
        HookRuleHost {
            machine: uuid(MACHINE),
            workspaces: self.root.join("agents_workspaces"),
        }
    }
}

/// Runs one contract over the rule pass's reads and, as its own test, over the step check's.
macro_rules! contract {
    ($pass:ident, $step:ident, $check:ident) => {
        #[test]
        fn $pass() {
            seeded("", async |pool| {
                let host = Host::new();
                let mut reads =
                    HookRuleSessionQueries::new(&pool, ProjectScope::Confined(uuid(PROJECT)))
                        .with_host(host.reads())
                        .with_local_project_context(true);
                $check(&mut reads, &pool, &host).await;
            });
        }

        #[test]
        fn $step() {
            seeded("", async |pool| {
                let host = Host::new();
                let (sessions, _) = step_helper_reads(Some(host.reads()));
                pool.transaction(None, async |txn| -> Result<(), TransactionError> {
                    let mut reads = sessions(txn, uuid(PROJECT));
                    $check(&mut *reads, &pool, &host).await;
                    // A read that failed in PostgreSQL would have aborted the check.
                    txn.query_one("SELECT 1", &[]).await?;
                    Ok(())
                })
                .await
                .expect("the step check's transaction survives its reads");
            });
        }
    };
}

contract!(
    rule_pass_reads_pending_messages,
    step_check_reads_pending_messages,
    pending_messages
);
contract!(
    rule_pass_reads_stored_messages,
    step_check_reads_stored_messages,
    stored_messages
);
contract!(
    rule_pass_reads_agent_runs,
    step_check_reads_agent_runs,
    agent_runs
);
contract!(
    rule_pass_reads_project_contexts,
    step_check_reads_project_contexts,
    project_contexts
);
contract!(
    rule_pass_reads_the_assigned_checkout,
    step_check_reads_the_assigned_checkout,
    assigned_checkout
);
contract!(
    rule_pass_reads_earlier_session_folders,
    step_check_reads_earlier_session_folders,
    earlier_session_folders
);

async fn execute(pool: &Pool, statement: &str) {
    pool.get()
        .await
        .expect("fixture connection")
        .batch_execute(statement)
        .await
        .expect("apply the fixture change");
}

async fn send(pool: &Pool, content: &str) -> Uuid {
    pool.transaction(None, async |txn| {
        queue_web_chat_in(txn, uuid(AWAY_SESSION), uuid(SESSION), content).await
    })
    .await
    .expect("queue a message with the product's writer")
}

/// `_has_pending_messages` and `_pending_message_count`: only undelivered messages to the
/// session count, and an id that is no UUID has none.
async fn pending_messages<Q: SessionQueries + ?Sized>(reads: &mut Q, pool: &Arc<Pool>, _: &Host) {
    assert_eq!(reads.has_pending_messages(SESSION).await, Ok(false));
    assert_eq!(reads.pending_message_count(SESSION).await, Ok(0));

    let first = send(pool, "first").await;
    send(pool, "second").await;
    assert_eq!(reads.has_pending_messages(SESSION).await, Ok(true));
    assert_eq!(reads.pending_message_count(SESSION).await, Ok(2));
    assert_eq!(
        reads.pending_message_count(AWAY_SESSION).await,
        Ok(0),
        "a sent message does not wait for its sender"
    );

    execute(
        pool,
        &format!("UPDATE inter_session_messages SET delivered_at = now() WHERE id = '{first}'"),
    )
    .await;
    assert_eq!(reads.pending_message_count(SESSION).await, Ok(1));

    assert_eq!(reads.has_pending_messages("#1").await, Ok(false));
    assert_eq!(reads.pending_message_count("#1").await, Ok(0));
}

/// `InterSessionMessageManager.get_message`: a message to or from another project's session is
/// read by its id alone; an unknown id and an id that is no UUID name no message.
async fn stored_messages<Q: SessionQueries + ?Sized>(reads: &mut Q, pool: &Arc<Pool>, _: &Host) {
    let id = send(pool, "status line\nbody").await;
    assert_eq!(
        reads.message(&id.to_string()).await,
        Ok(Some(MessageRecord {
            from_session: AWAY_SESSION.to_owned(),
            to_session: SESSION.to_owned(),
            content: "status line\nbody".to_owned(),
        }))
    );
    assert_eq!(reads.message(ABSENT).await, Ok(None));
    assert_eq!(reads.message("no-message").await, Ok(None));
}

/// Binds SESSION to a run of the task worktree at `checkout`.
async fn seed_run(pool: &Pool, checkout: &Path) {
    let checkout = checkout.to_str().expect("a UTF-8 checkout");
    execute(
        pool,
        &format!(
            "INSERT INTO tasks (id, project_id, title, seq_num)
             VALUES ('{HOME_TASK}', '{PROJECT}', 'Home', 9);
             INSERT INTO worktrees (id, project_id, machine_id, task_id, branch_name, worktree_path)
             VALUES ('{WORKTREE}', '{PROJECT}', '{MACHINE}', '{HOME_TASK}', 'fixture', '{checkout}');
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                 agent_name, provider, prompt, status, task_id, worktree_id)
             VALUES ('{RUN}', '{MACHINE}', '{AWAY_SESSION}', '{SESSION}',
                 '{ROLE}', 'claude', 'fixture', 'running', '{HOME_TASK}', '{WORKTREE}');
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SESSION}';"
        ),
    )
    .await;
    let run = pool
        .transaction(None, async |txn| {
            Ok::<_, TransactionError>(HubRuns.run_row(txn, uuid(RUN)).await)
        })
        .await
        .expect("read the seeded run")
        .expect("the product's reader accepts the seeded run");
    assert!(run.is_some(), "the product's reader finds the seeded run");
}

/// `LocalAgentRunManager.get`: an unknown run is absent. Python hands an id that is no UUID to
/// the database, which raises.
async fn agent_runs<Q: SessionQueries + ?Sized>(reads: &mut Q, pool: &Arc<Pool>, host: &Host) {
    seed_run(pool, &host.root).await;
    assert_eq!(
        reads.agent_run(RUN).await,
        Ok(Some(AgentRunRecord {
            agent_name: Some(ROLE.to_owned()),
            child_session_id: Some(SESSION.to_owned()),
        }))
    );
    assert_eq!(reads.agent_run(ABSENT).await, Ok(None));
    assert_eq!(reads.agent_run("no-run").await, Err(HelperError::Exception));
}

/// `get_project_context(path)`: the nearest enclosing project, or none when there is no project
/// file or the nearest one holds no object.
async fn project_contexts<Q: SessionQueries + ?Sized>(reads: &mut Q, _: &Arc<Pool>, host: &Host) {
    let project = host.root.join("project");
    let nested = project.join("nested/deeper");
    let broken = project.join("broken");
    for folder in [&project.join(".gobby"), &nested, &broken.join(".gobby")] {
        std::fs::create_dir_all(folder).expect("project folder");
    }
    std::fs::write(
        project.join(".gobby/project.json"),
        json!({"id": PROJECT, "name": "lookup-home"}).to_string(),
    )
    .expect("project file");
    std::fs::write(broken.join(".gobby/project.json"), "[]").expect("broken project file");

    let found = reads
        .project_context(nested.to_str().expect("a UTF-8 folder"))
        .await
        .expect("the project read answers")
        .expect("a nested folder belongs to its project");
    assert_eq!(found["id"], json!(PROJECT));
    assert_eq!(found["project_path"], json!(project));
    assert!(!found.contains_key("parent_project_path"));

    std::fs::write(
        project.join(".gobby/isolation.json"),
        json!({"parent_project_path": "/parent", "parent_project_id": ABSENT}).to_string(),
    )
    .expect("isolation marker");
    let isolated = reads
        .project_context(nested.to_str().expect("a UTF-8 folder"))
        .await
        .expect("the project read answers")
        .expect("an isolated checkout belongs to its project");
    assert_eq!(isolated["parent_project_path"], json!("/parent"));
    assert_eq!(isolated["parent_project_id"], json!(ABSENT));

    assert_eq!(
        reads
            .project_context(broken.to_str().expect("a UTF-8 folder"))
            .await,
        Ok(None),
        "the nearest project file decides, even when it is unusable"
    );
    assert_eq!(
        reads
            .project_context(host.root.to_str().expect("a UTF-8 folder"))
            .await,
        Ok(None)
    );
}

fn git_init(folder: &Path) {
    let status = Command::new("git")
        .args(["init", "--quiet"])
        .arg(folder)
        .status()
        .expect("run git");
    assert!(status.success(), "create the fixture checkout");
}

/// `assigned_run_checkout`: the current run's active task worktree on this machine, when Git
/// reports that exact folder as its own checkout.
async fn assigned_checkout<Q: SessionQueries + ?Sized>(
    reads: &mut Q,
    pool: &Arc<Pool>,
    host: &Host,
) {
    let checkout = host.root.join("checkout");
    let inside = checkout.join("inside");
    std::fs::create_dir_all(&inside).expect("checkout folder");
    git_init(&checkout);
    assert_eq!(
        reads.assigned_run_checkout(SESSION).await,
        Ok(None),
        "a session without a run has no checkout"
    );

    seed_run(pool, &checkout).await;
    let assigned = Ok(Some(checkout.to_str().expect("a UTF-8 path").to_owned()));
    assert_eq!(reads.assigned_run_checkout(SESSION).await, assigned);

    let place = async |path: &Path| {
        let path = path.to_str().expect("a UTF-8 path");
        execute(
            pool,
            &format!("UPDATE worktrees SET worktree_path = '{path}' WHERE id = '{WORKTREE}'"),
        )
        .await;
    };
    place(&inside).await;
    assert_eq!(
        reads.assigned_run_checkout(SESSION).await,
        Ok(None),
        "a folder inside a checkout is not its own checkout"
    );
    #[cfg(unix)]
    {
        let alias = host.root.join("alias");
        std::os::unix::fs::symlink(&checkout, &alias).expect("alias of the checkout");
        place(&alias).await;
        assert_eq!(
            reads.assigned_run_checkout(SESSION).await,
            Ok(None),
            "an alias grants nothing"
        );
    }
    place(&host.root.join("gone")).await;
    assert_eq!(reads.assigned_run_checkout(SESSION).await, Ok(None));
    place(&checkout).await;
    assert_eq!(reads.assigned_run_checkout(SESSION).await, assigned);

    execute(
        pool,
        &format!("UPDATE worktrees SET status = 'stale' WHERE id = '{WORKTREE}'"),
    )
    .await;
    assert_eq!(
        reads.assigned_run_checkout(SESSION).await,
        Ok(None),
        "only an active worktree is assigned"
    );
}

/// `predecessor_folder_readable`: a persistent caller reads an earlier session folder of its own
/// definition, or the definition's history, unless a live session of the project holds it.
async fn earlier_session_folders<Q: SessionQueries + ?Sized>(
    reads: &mut Q,
    pool: &Arc<Pool>,
    host: &Host,
) {
    let workspaces = host.reads().workspaces;
    let anchor = workspaces.join("lookup-home");
    let folder = |name: &str| {
        anchor
            .join(name)
            .to_str()
            .expect("a UTF-8 folder")
            .to_owned()
    };
    let earlier = folder(&format!("{ROLE}/session-3"));
    let receipt = workspaces.join("lookup-home.git/workspace-project.json");
    std::fs::create_dir_all(&earlier).expect("earlier session folder");
    std::fs::create_dir_all(receipt.parent().expect("receipt folder")).expect("receipt folder");
    let own = |project: &str| {
        std::fs::write(
            &receipt,
            json!({"project_id": project, "name": "lookup-home"}).to_string(),
        )
        .expect("workspace ownership receipt");
    };
    own(PROJECT);
    let persistent = async |value: bool| {
        execute(
            pool,
            &format!(
                "INSERT INTO session_variables (session_id, variables)
                 VALUES ('{SESSION}', jsonb_build_object('_agent_type', '{ROLE}',
                     '_agent_workspace_persistent', {value}))
                 ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables"
            ),
        )
        .await;
    };
    execute(
        pool,
        &format!("UPDATE sessions SET seq_num = 5 WHERE id = '{SESSION}'"),
    )
    .await;

    persistent(false).await;
    assert_eq!(
        reads.predecessor_folder_readable(SESSION, &earlier).await,
        Ok(false),
        "only a persistent caller inherits folders"
    );
    persistent(true).await;
    assert_eq!(
        reads.predecessor_folder_readable(SESSION, &earlier).await,
        Ok(true)
    );
    assert_eq!(
        reads
            .predecessor_folder_readable(SESSION, &folder(&format!("{ROLE}/history")))
            .await,
        Ok(true)
    );
    for refused in [
        folder(&format!("{ROLE}/session-5")),
        folder(&format!("{ROLE}/session-6")),
        folder(&format!("{ROLE}/session-3/notes")),
        folder(&format!("{ROLE}/session-3x")),
        folder("other-role/session-3"),
        folder(&format!("{ROLE}/../other-role/session-3")),
        host.root
            .join(format!("{ROLE}/session-3"))
            .to_str()
            .expect("a UTF-8 folder")
            .to_owned(),
    ] {
        assert_eq!(
            reads.predecessor_folder_readable(SESSION, &refused).await,
            Ok(false),
            "{refused}"
        );
    }
    assert_eq!(
        reads.predecessor_folder_readable(ABSENT, &earlier).await,
        Ok(false),
        "an unknown caller reads nothing"
    );

    execute(
        pool,
        &format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ('{HOLDER}', 'holder', '{MACHINE}', 'claude', '{PROJECT}', 3, 'active');
             INSERT INTO session_variables (session_id, variables)
             VALUES ('{HOLDER}', jsonb_build_object('_agent_workspace_dir', '{earlier}'));"
        ),
    )
    .await;
    assert_eq!(
        reads.predecessor_folder_readable(SESSION, &earlier).await,
        Ok(false),
        "a live session holds its folder"
    );
    execute(
        pool,
        &format!("UPDATE sessions SET status = 'expired' WHERE id = '{HOLDER}'"),
    )
    .await;
    assert_eq!(
        reads.predecessor_folder_readable(SESSION, &earlier).await,
        Ok(true)
    );

    own(ABSENT);
    assert_eq!(
        reads.predecessor_folder_readable(SESSION, &earlier).await,
        Ok(false),
        "a folder owned by another project of the same name is refused"
    );

    std::fs::remove_file(&receipt).expect("receipt removed");
    assert_eq!(
        reads.predecessor_folder_readable(SESSION, &earlier).await,
        Ok(false),
        "an existing folder without a receipt has no proven owner"
    );
    std::fs::remove_dir_all(&anchor).expect("project folder removed");
    assert_eq!(
        reads.predecessor_folder_readable(SESSION, &earlier).await,
        Ok(true),
        "an absent folder is claimed for the caller's project"
    );
    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&receipt).expect("the claim's receipt"))
            .expect("a JSON receipt");
    assert_eq!(
        written,
        json!({"project_id": PROJECT, "name": "lookup-home"})
    );

    std::fs::write(&receipt, "{").expect("broken receipt");
    assert_eq!(
        reads.predecessor_folder_readable(SESSION, &earlier).await,
        Ok(false),
        "a broken receipt proves no owner"
    );
    assert_eq!(
        std::fs::read_to_string(&receipt).expect("the receipt"),
        "{",
        "a broken receipt is never replaced"
    );
    std::fs::write(&receipt, "null").expect("empty receipt");
    assert_eq!(
        reads.predecessor_folder_readable(SESSION, &earlier).await,
        Ok(true),
        "a null receipt names no owner and counts as missing"
    );
    let replaced: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&receipt).expect("the claim's receipt"))
            .expect("a JSON receipt");
    assert_eq!(replaced, written);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = |path: &Path, bits: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits))
                .expect("fixture permissions");
        };
        let receipts = receipt.parent().expect("receipt folder");
        let role = anchor.join(ROLE);

        own(PROJECT);
        mode(&receipt, 0o000);
        let unread = reads.predecessor_folder_readable(SESSION, &earlier).await;
        mode(&receipt, 0o600);
        assert_eq!(
            unread,
            Err(HelperError::Seam),
            "a failed receipt read is an error"
        );

        std::fs::create_dir_all(&role).expect("role folder");
        mode(&role, 0o000);
        let history = reads
            .predecessor_folder_readable(SESSION, &folder(&format!("{ROLE}/history")))
            .await;
        mode(&role, 0o700);
        assert_eq!(
            history,
            Err(HelperError::Seam),
            "a failed history metadata read is an error"
        );

        std::fs::remove_dir_all(&anchor).expect("project folder removed");
        std::fs::remove_file(&receipt).expect("receipt removed");
        mode(receipts, 0o500);
        let unwritten = reads.predecessor_folder_readable(SESSION, &earlier).await;
        mode(receipts, 0o700);
        assert_eq!(
            unwritten,
            Err(HelperError::Seam),
            "a failed receipt write is an error"
        );
        assert!(!receipt.exists(), "a failed write leaves no receipt");
    }
}

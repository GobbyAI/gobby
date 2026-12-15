use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::acp::{
    AcpCallbacks, AcpClient, AcpEvent, AcpLaunchOptions, ChildEnvironment, ClientError,
    PreToolCallback, PreToolDecision, PromptInput, SupervisorCommand,
};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

pub const PROMPT: &str = "agent wire prompt";
pub const IDENTITY_KEYS: [&str; 7] = [
    "GOBBY_TERMINAL_ID",
    "GOBBY_NODE_ID",
    "GOBBY_NODE_REF",
    "GOBBY_WORKSPACE_ID",
    "GOBBY_TAB_ID",
    "GOBBY_PANE_ID",
    "GOBBY_PANE_REF",
];

const INSTALL: &str = r#"
import json
import os
import sys
from pathlib import Path
from tests.contracts.agent_wire import loader
directory, root = map(Path, sys.argv[1:])
loader.install_fakes(directory)
loader.write_baseline(directory / loader.BASELINE_FILE, os.environ)
(directory / loader.PLACEHOLDERS_FILE).write_text(
    json.dumps([["@ROOT@", str(root)], ["@PYTHON@", sys.executable]]), encoding="utf-8"
)
"#;

pub fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn python() -> PathBuf {
    let interpreter = if cfg!(windows) {
        ".venv/Scripts/python.exe"
    } else {
        ".venv/bin/python"
    };
    let interpreter = repo()
        .canonicalize()
        .expect("resolve checkout")
        .join(interpreter);
    assert!(interpreter.is_file(), "isolated venv Python is missing");
    interpreter
}

pub fn document(path: impl AsRef<Path>) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read fixture")).expect("fixture JSON")
}

pub fn allow() -> PreToolCallback {
    Arc::new(|_| {
        Box::pin(async {
            Ok(Some(PreToolDecision::Allow {
                private_payload: None,
            }))
        })
    })
}

pub fn deny() -> PreToolCallback {
    Arc::new(|_| {
        Box::pin(async {
            Ok(Some(PreToolDecision::Deny {
                reason: Some("no shell".into()),
            }))
        })
    })
}

pub fn supervisor() -> SupervisorCommand {
    SupervisorCommand {
        executable: PathBuf::from(std::env::var_os("GOBBY_TEST_ACP_SUPERVISOR").expect(
            "GOBBY_TEST_ACP_SUPERVISOR names the acp_supervisor_fixture test binary; cargo \
             nextest sets it through the gcore-child-fixtures setup script in \
             .config/nextest.toml",
        )),
        dispatch_arg: "--acp-supervisor".into(),
    }
}

pub struct Fixture {
    _scratch: TempDir,
    pub root: PathBuf,
    pub cwd: PathBuf,
    pub bin: PathBuf,
    pub baseline: ChildEnvironment,
    pub expected: Value,
}

impl Fixture {
    pub fn new(name: &str) -> Self {
        let path = repo()
            .join("tests/contracts/agent_wire")
            .join(format!("{name}.json"));
        let mut expected = document(path);
        assert_eq!(expected["session"], name);
        let provider = expected["client"].as_str().expect("fixture provider");

        let scratch = tempdir().expect("fixture scratch");
        let root = scratch
            .path()
            .canonicalize()
            .expect("resolve fixture scratch");
        let bin = root.join("bin");
        fs::create_dir(&bin).expect("fake bin dir");
        fs::create_dir(root.join("home")).expect("fake home");
        let cwd = if name == "grok_fs_refuses_root_inside_git_dir" {
            root.join("work/.git/inner")
        } else {
            root.join("work")
        };
        fs::create_dir_all(&cwd).expect("agent working dir");
        let seeded = match name {
            "grok_fs_read_write" => Some(("work/notes.txt", "alpha\nbeta\ngamma\n")),
            "grok_fs_refuses_nested_git_path" => Some(("work/src/.git/config", "x\n")),
            "grok_fs_refuses_root_inside_git_dir" => Some(("work/.git/inner/notes.txt", "x\n")),
            "grok_fs_refuses_outside_root" => Some(("outside.txt", "x\n")),
            _ => None,
        };
        if let Some((relative, content)) = seeded {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().expect("seed parent")).expect("seed parent");
            fs::write(path, content).expect("seed file");
        }

        let mut baseline = ChildEnvironment::from([
            (OsString::from("HOME"), root.join("home").into_os_string()),
            (
                OsString::from("PATH"),
                std::env::join_paths([&bin, Path::new("/usr/bin"), Path::new("/bin")])
                    .expect("PATH"),
            ),
            ("LC_ALL".into(), "C".into()),
            (
                "SECRET_TOKEN".into(),
                "synthetic-terminal-test-value".into(),
            ),
        ]);
        if cfg!(windows) {
            for key in ["SystemRoot", "WINDIR", "ComSpec", "PATHEXT"] {
                if let Some(value) = std::env::var_os(key) {
                    baseline.insert(key.into(), value);
                }
            }
        }

        let mut installer = Command::new(python());
        installer
            .args(["-c", INSTALL])
            .arg(&bin)
            .arg(&root)
            .current_dir(repo())
            .env_clear()
            .envs(&baseline);
        assert!(
            installer
                .status()
                .expect("run landed fake installer")
                .success()
        );
        let script = expected.clone();
        fs::write(
            bin.join(format!("{provider}.script.json")),
            serde_json::to_vec(&script).expect("serialize replay script"),
        )
        .expect("write cfg for landed fake");

        if name == "grok_handshake_pre_tool_bypass" {
            let reply = expected["lines"]
                .as_array_mut()
                .expect("fixture dialogue")
                .iter_mut()
                .find(|line| line["dir"] == "stdin" && line["json"]["id"] == 101)
                .expect("handshake write reply");
            assert!(reply["json"]["result"].is_null());
            reply["json"] = json!({
                "jsonrpc": "2.0",
                "id": 101,
                "error": {"code": -32000, "message": "no shell"},
            });
        }
        Self {
            _scratch: scratch,
            root,
            cwd,
            bin,
            baseline,
            expected,
        }
    }

    pub fn options(&self) -> AcpLaunchOptions {
        let name = if cfg!(windows) { "grok.cmd" } else { "grok" };
        AcpLaunchOptions {
            cli_name: "grok".into(),
            display_name: "Grok".into(),
            cli_path: Some(self.bin.join(name)),
            base_args: ["agent", "--no-leader", "--always-approve", "stdio"]
                .map(OsString::from)
                .into(),
            extra_args: Vec::new(),
            base_env: self.baseline.clone(),
            env_overrides: ChildEnvironment::new(),
            required_env: ChildEnvironment::new(),
            cwd: self.cwd.clone(),
            roots: vec![self.cwd.clone()],
            additional_directories: Vec::new(),
            session_id: None,
            request_timeout: Duration::from_secs(20),
            prompt_timeout: Some(Duration::from_secs(20)),
            protocol_version: 1,
            auto_session: true,
            supports_cached_auth: true,
            model: None,
            reasoning_effort: None,
            purpose: "agent-wire".into(),
            sandbox: None,
            supervisor: supervisor(),
        }
    }

    pub fn capture(&self) -> Value {
        let provider = self.expected["client"].as_str().expect("fixture provider");
        document(self.bin.join(format!("{provider}.capture.json")))
    }

    pub fn write_script(&self, script: &Value) {
        fs::write(
            self.bin.join("grok.script.json"),
            serde_json::to_vec(script).expect("serialize test dialogue"),
        )
        .expect("write test dialogue");
    }

    pub fn assert_wire(&self, mut capture: Value) {
        let mut expected = self.expected.clone();
        assert_eq!(
            capture
                .as_object_mut()
                .expect("capture object")
                .remove("complete"),
            Some(Value::Bool(true))
        );
        if expected["client"] != "grok" {
            assert_eq!(capture, expected, "normalized provider wire capture");
            return;
        }
        for fixture in [&mut expected, &mut capture] {
            let env = fixture["env"].as_object_mut().expect("fixture env map");
            for name in ["PWD", "OLDPWD", "SHLVL"] {
                env.remove(name);
            }
            if fixture["session"] == "grok_terminal_env_allowlist" {
                for line in fixture["lines"].as_array_mut().expect("fixture wire lines") {
                    if let Some(output) = line
                        .get_mut("json")
                        .and_then(|json| json.get_mut("result"))
                        .and_then(|result| result.get_mut("output"))
                    {
                        let body = output.as_str().expect("terminal output");
                        let mut names = body
                            .lines()
                            .filter(|name| !matches!(*name, "PWD" | "OLDPWD" | "SHLVL"))
                            .collect::<Vec<_>>()
                            .join("\n");
                        names.push('\n');
                        *output = Value::String(names);
                    }
                }
            }
        }
        assert_eq!(capture, expected, "normalized ACP wire capture");
    }
}

pub async fn prompt(client: &mut AcpClient) -> Result<Vec<AcpEvent>, ClientError> {
    let mut stream = client.send(PromptInput::Text(PROMPT.into()), None).await?;
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event?);
    }
    Ok(events)
}

pub fn with_requests(fixture: &Fixture, requests: &[(i64, &str, Value)]) {
    let mut script = fixture.expected.clone();
    let dialogue = script["lines"].as_array_mut().expect("fixture dialogue");
    let turn_start = dialogue
        .iter()
        .position(|line| line["json"]["method"] == "session/prompt")
        .expect("prompt request");
    let mut additions = Vec::new();
    for (id, method, params) in requests {
        additions.push(json!({
            "dir":"stdout",
            "json":{"jsonrpc":"2.0","id":id,"method":method,"params":params}
        }));
        additions.push(json!({
            "dir":"stdin",
            "json":{"jsonrpc":"2.0","id":id,"result":null}
        }));
    }
    dialogue.splice(turn_start + 1..turn_start + 1, additions);
    fixture.write_script(&script);
}

pub fn response(capture: &Value, id: i64) -> &Value {
    &capture["lines"]
        .as_array()
        .expect("fixture dialogue")
        .iter()
        .find(|line| line["dir"] == "stdin" && line["json"]["id"] == id)
        .expect("callback response")["json"]
}

pub async fn replay(fixture: &Fixture) -> Vec<AcpEvent> {
    let deny_calls = matches!(
        fixture.expected["session"].as_str(),
        Some("grok_handshake_pre_tool_bypass" | "grok_terminal_pre_tool_block")
    );
    let callbacks = AcpCallbacks {
        pre_tool: Some(if deny_calls { deny() } else { allow() }),
        ..AcpCallbacks::default()
    };
    let mut client = AcpClient::start(fixture.options(), callbacks)
        .await
        .expect("start ACP client against recorded fake");
    let events = prompt(&mut client).await;
    client.stop().await;
    events.expect("finish recorded ACP prompt")
}

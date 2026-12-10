//! Literal provider administration that the launch guard allows: version, auth status
//! and help on a chain of known subcommands (`provider_launch_subcommands.py`).

/// The providers whose direct launch the guard refuses (`_PROVIDERS`).
pub(super) const PROVIDERS: [&str; 5] = ["codex", "claude", "droid", "grok", "agy"];

/// Providers whose `help <subcommand>` form prints that subcommand's help.
const HELP_COMMAND_PROVIDERS: [&str; 4] = ["codex", "droid", "grok", "agy"];

/// A subcommand's children; an empty group is a leaf. Only a listed word is a
/// subcommand, so a prompt or an option never reads as help.
#[derive(Clone, Copy)]
struct Group(&'static [(&'static str, Group)]);

impl Group {
    fn child(&self, word: &str) -> Option<&Group> {
        self.0
            .iter()
            .find_map(|(name, group)| (*name == word).then_some(group))
    }
}

const LEAF: Group = Group(&[]);
const MCP: [(&str, Group); 4] = [
    ("add", LEAF),
    ("get", LEAF),
    ("list", LEAF),
    ("remove", LEAF),
];
const EXEC: Group = Group(&[("fork", LEAF), ("resume", LEAF), ("review", LEAF)]);

const CODEX: Group = Group(&[
    ("agents", LEAF),
    ("exec", EXEC),
    ("e", EXEC),
    ("review", LEAF),
    ("login", Group(&[("status", LEAF)])),
    ("logout", LEAF),
    (
        "mcp",
        Group(&[
            MCP[0],
            MCP[1],
            MCP[2],
            MCP[3],
            ("login", LEAF),
            ("logout", LEAF),
        ]),
    ),
    (
        "plugin",
        Group(&[
            ("add", LEAF),
            ("list", LEAF),
            (
                "marketplace",
                Group(&[
                    ("add", LEAF),
                    ("list", LEAF),
                    ("remove", LEAF),
                    ("upgrade", LEAF),
                ]),
            ),
            ("remove", LEAF),
        ]),
    ),
    (
        "app-server",
        Group(&[
            (
                "daemon",
                Group(&[
                    ("bootstrap", LEAF),
                    ("disable-remote-control", LEAF),
                    ("enable-remote-control", LEAF),
                    ("restart", LEAF),
                    ("start", LEAF),
                    ("stop", LEAF),
                    ("update", LEAF),
                    ("version", LEAF),
                ]),
            ),
            ("generate-json-schema", LEAF),
            ("generate-ts", LEAF),
            ("proxy", LEAF),
        ]),
    ),
    (
        "remote-control",
        Group(&[("pair", LEAF), ("start", LEAF), ("stop", LEAF)]),
    ),
    ("app", LEAF),
    ("completion", LEAF),
    ("update", LEAF),
    ("doctor", LEAF),
    ("sandbox", Group(&[("uninstall", LEAF)])),
    (
        "debug",
        Group(&[
            ("app-server", Group(&[("send-message-v2", LEAF)])),
            ("models", LEAF),
            ("prompt-input", LEAF),
            ("trace-reduce", LEAF),
        ]),
    ),
    ("apply", LEAF),
    ("a", LEAF),
    ("resume", LEAF),
    ("queue", LEAF),
    ("archive", LEAF),
    ("delete", LEAF),
    ("migrate-rollouts", LEAF),
    ("migrate-nfs-db", LEAF),
    ("unarchive", LEAF),
    ("fork", LEAF),
    (
        "cloud",
        Group(&[
            ("apply", LEAF),
            ("diff", LEAF),
            ("exec", LEAF),
            ("list", LEAF),
            ("status", LEAF),
        ]),
    ),
    ("exec-server", Group(&[("forward", LEAF)])),
    (
        "features",
        Group(&[("disable", LEAF), ("enable", LEAF), ("list", LEAF)]),
    ),
]);

const CLAUDE: Group = Group(&[
    (
        "auth",
        Group(&[("login", LEAF), ("logout", LEAF), ("status", LEAF)]),
    ),
    (
        "mcp",
        Group(&[
            MCP[0],
            MCP[1],
            MCP[2],
            MCP[3],
            ("add-from-claude-desktop", LEAF),
            ("add-json", LEAF),
            ("reset-project-choices", LEAF),
            ("serve", LEAF),
        ]),
    ),
    (
        "plugin",
        Group(&[
            ("disable", LEAF),
            ("enable", LEAF),
            ("install", LEAF),
            ("list", LEAF),
            (
                "marketplace",
                Group(&[
                    ("add", LEAF),
                    ("list", LEAF),
                    ("remove", LEAF),
                    ("update", LEAF),
                ]),
            ),
            ("uninstall", LEAF),
            ("update", LEAF),
            ("validate", LEAF),
        ]),
    ),
    ("doctor", LEAF),
    ("install", LEAF),
    ("update", LEAF),
]);

const DROID: Group = Group(&[
    ("exec", LEAF),
    ("daemon", LEAF),
    ("search", LEAF),
    ("update", LEAF),
    ("mcp", Group(&MCP)),
    ("plugin", LEAF),
    ("computer", LEAF),
]);

const GROK: Group = Group(&[
    ("agent", LEAF),
    ("login", LEAF),
    ("logout", LEAF),
    ("mcp", Group(&MCP)),
    ("models", LEAF),
    ("sessions", LEAF),
    ("doctor", LEAF),
    ("version", LEAF),
]);

const AGY: Group = Group(&[
    ("agent", LEAF),
    ("agents", LEAF),
    ("mcp", Group(&MCP)),
    ("models", LEAF),
    ("plugin", LEAF),
    ("plugins", LEAF),
    ("update", LEAF),
]);

/// Paths that also take a positional prompt or command: a trailing `help` after one
/// of these is that prompt, not a help request.
const POSITIONAL_GROUPS: [[&str; 2]; 3] = [["codex", "exec"], ["codex", "e"], ["codex", "sandbox"]];

fn subcommands(provider: &str) -> Option<&'static Group> {
    match provider {
        "codex" => Some(&CODEX),
        "claude" => Some(&CLAUDE),
        "droid" => Some(&DROID),
        "grok" => Some(&GROK),
        "agy" => Some(&AGY),
        _ => None,
    }
}

/// Whether `args` are a complete, literal administration form: a help flag buried in a
/// launch is not an exemption (`_administration`).
pub(super) fn administration(args: &[String], provider: &str) -> bool {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    help_request(&args, provider)
        || matches!(
            (provider, args.as_slice()),
            (
                "claude",
                ["auth", "status"] | ["auth", "status", "--json" | "--text"]
            ) | ("grok", ["version" | "v"])
                | (_, ["--version"])
                | ("codex", ["login", "status"] | ["-V"])
                | ("claude" | "droid" | "grok", ["-v"])
        )
}

/// Whether `args` only ask for help on a chain of known subcommands (`_help_request`).
fn help_request(args: &[&str], provider: &str) -> bool {
    let Some(root) = subcommands(provider) else {
        return false;
    };
    let (path, wants_group) = match args {
        ["help", path @ ..] if HELP_COMMAND_PROVIDERS.contains(&provider) => (path, false),
        [path @ .., "--help" | "-h"] => (path, false),
        [path @ .., "help"] => (path, true),
        _ => return false,
    };
    let mut node = root;
    for word in path {
        let Some(child) = node.child(word) else {
            return false;
        };
        node = child;
    }
    // A leaf takes a trailing `help` as a prompt word, and so does a positional group.
    !wants_group
        || (!node.0.is_empty()
            && !POSITIONAL_GROUPS
                .iter()
                .any(|group| group[0] == provider && path == &group[1..]))
}

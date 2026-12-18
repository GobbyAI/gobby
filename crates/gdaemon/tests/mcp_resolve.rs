//! The gateway's one resolution of a caller's MCP server name, against Python's tool proxy.
//!
//! Python's call, list and schema paths replace an alias with its target before any lookup
//! (`tool_execution.py` `_call_tool_impl`, `tool_discovery.py`), so an alias whose target
//! is absent resolves to that target and an alias key beats a server of the same name.
//! The proxy namespace is kept as given: Python resolves it to the first internal registry
//! that owns the tool, which the native registry cannot see while it holds only part of
//! Python's internal tools (coordinator ruling 7932fd04). An external name resolves to the
//! caller project's config before the global one, and a name that is a config's id
//! resolves only when that config is visible in the caller's project
//! (`server_resolution.py` `resolve_server`). Every name here is synthetic.

use std::collections::BTreeMap;
use std::time::Duration;

use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_daemon::mcp::resolve::{
    AliasError, AliasTable, External, PROXY_NAMESPACE, Resolved, resolve, resolve_external,
};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use uuid::Uuid;

use crate::fixture_database::ready_database;

const ALIAS: &str = "fixture-alias";
const TARGET: &str = "fixture-target";
const OTHER: &str = "fixture-other";
const ABSENT: &str = "fixture-absent";
const ABSENT_ALIAS: &str = "fixture-absent-alias";

/// A table whose entries are `keys` on Proxy, with [`ALIAS`] naming [`TARGET`] and
/// [`ABSENT_ALIAS`] naming a server no entry holds.
fn table(keys: &[(&str, &str)]) -> BackendTable {
    BackendTable::new(
        keys.iter()
            .map(|&(server, tool)| (ToolKey::new(server, tool), Backend::Proxy)),
        None,
    )
    .expect("Proxy entries build without a policy")
    .with_aliases(
        AliasTable::new([
            (ALIAS.into(), TARGET.into()),
            (ABSENT_ALIAS.into(), ABSENT.into()),
        ])
        .expect("a single-hop alias table"),
    )
}

fn resolved(raw: &str, server: &str) -> Resolved {
    Resolved {
        raw: raw.into(),
        server: server.into(),
    }
}

/// An alias is replaced by its target before any lookup, and the caller's name is kept
/// beside it: when the target holds the tool, when no entry holds the target (Python then
/// fails naming the target, with no fallback to the caller's name), and when a server of
/// the alias's own name holds the tool (the alias wins). The proxy namespace, even with
/// one server owning the tool, and a plain name are kept as given.
#[test]
fn an_alias_is_replaced_by_its_target_before_any_lookup() {
    let rows = [
        (
            "target holds the tool",
            vec![(TARGET, "tool")],
            ALIAS,
            TARGET,
        ),
        ("target absent", vec![(OTHER, "tool")], ABSENT_ALIAS, ABSENT),
        (
            "a server named like the alias",
            vec![(ALIAS, "tool"), (TARGET, "tool")],
            ALIAS,
            TARGET,
        ),
        (
            "the namespace with one owner",
            vec![(TARGET, "tool")],
            PROXY_NAMESPACE,
            PROXY_NAMESPACE,
        ),
        ("a plain name", vec![(OTHER, "tool")], OTHER, OTHER),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (label, keys, raw, server) in rows {
        observed.push((label, resolve(&table(&keys), raw)));
        wanted.push((label, resolved(raw, server)));
    }
    assert_eq!(observed, wanted);
}

/// An alias table is refused when a target is itself an alias, which one hop cannot
/// resolve, naming that target; a table whose targets are all server names builds.
#[test]
fn an_alias_table_whose_target_is_an_alias_is_refused() {
    let observed = [
        AliasTable::new([(ALIAS.into(), TARGET.into()), (TARGET.into(), OTHER.into())]).map(|_| ()),
        AliasTable::new([
            (ALIAS.into(), TARGET.into()),
            (ABSENT_ALIAS.into(), TARGET.into()),
        ])
        .map(|_| ()),
    ];
    assert_eq!(observed, [Err(AliasError(TARGET.into())), Ok(())]);
}

/// A route that resolves aliases selects an aliased call's backend under the alias's
/// target, as Python replaces the alias before any lookup: an alias of a Compare tool's
/// server selects Compare, and an entry keyed by the alias itself is never selected, so an
/// alias whose target holds no entry selects Proxy. A route that takes no alias selects
/// the name exactly as given.
#[test]
fn an_aliased_call_selects_the_backend_of_its_target() {
    let table = BackendTable::new(
        [
            (ToolKey::new(TARGET, "compared"), Backend::Compare),
            (ToolKey::new(ALIAS, "shadowed"), Backend::Compare),
        ],
        None,
    )
    .expect("Compare entries build without a policy")
    .with_aliases(
        AliasTable::new([(ALIAS.into(), TARGET.into())]).expect("a single-hop alias table"),
    );
    assert_eq!(
        [
            table.resolved_backend(ALIAS, "compared"),
            table.resolved_backend(ALIAS, "shadowed"),
            table.backend(ALIAS, "compared"),
            table.backend(ALIAS, "shadowed"),
        ],
        [
            Backend::Compare,
            Backend::Proxy,
            Backend::Proxy,
            Backend::Compare
        ]
    );
}

/// The bundled alias table is Python's `SERVER_SUGGESTIONS`, entry for entry, and is a
/// single hop: no target is itself an alias. A table built without explicit aliases
/// resolves through it.
#[test]
fn the_bundled_alias_table_is_pythons_verbatim_and_single_hop() {
    let source = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../src/gobby/mcp_proxy/services/tool_proxy_constants.py"
    ));
    let body = source
        .split_once("SERVER_SUGGESTIONS = {")
        .and_then(|(_, rest)| rest.split_once('}'))
        .map(|(body, _)| body)
        .expect("Python's alias table");
    let python: BTreeMap<String, String> = body
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with('"'))
        .filter_map(|line| {
            let (key, value) = line.trim_end_matches(',').split_once(':')?;
            Some((
                key.trim().trim_matches('"').to_owned(),
                value.trim().trim_matches('"').to_owned(),
            ))
        })
        .collect();
    let bundled: BTreeMap<String, String> = AliasTable::bundled()
        .entries()
        .map(|(alias, target)| (alias.to_owned(), target.to_owned()))
        .collect();
    let hops: Vec<&String> = bundled
        .values()
        .filter(|target| bundled.contains_key(*target))
        .collect();
    let default = BackendTable::new(Vec::new(), None).expect("an empty table builds");
    assert_eq!(
        (
            python.is_empty(),
            &bundled,
            hops,
            default.aliases() == &AliasTable::bundled()
        ),
        (false, &python, Vec::<&String>::new(), true)
    );
}

const PROJECT: Uuid = Uuid::from_u128(0x4d00_0000_0000_4000_8000_0000_0000_0001);
const FOREIGN: Uuid = Uuid::from_u128(0x4d00_0000_0000_4000_8000_0000_0000_0002);
const PROJECT_SHARED: Uuid = Uuid::from_u128(0x4d00_0000_0000_4000_8000_0000_0000_0011);
const GLOBAL_SHARED: Uuid = Uuid::from_u128(0x4d00_0000_0000_4000_8000_0000_0000_0012);
const GLOBAL_ONLY: Uuid = Uuid::from_u128(0x4d00_0000_0000_4000_8000_0000_0000_0013);
const FOREIGN_ONLY: Uuid = Uuid::from_u128(0x4d00_0000_0000_4000_8000_0000_0000_0014);
const NO_CONFIG: Uuid = Uuid::from_u128(0x4d00_0000_0000_4000_8000_0000_0000_0015);

/// An external name resolves to the caller project's config of that name before the global
/// one, ignoring case; a name that is a config's id resolves to that config's name only
/// when it is the caller project's or global; anything else resolves to nothing.
#[tokio::test]
async fn an_external_name_or_id_resolves_within_the_callers_project_only() {
    let Some(database) = ready_database() else {
        return;
    };
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-mcp-resolve-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("a pool on the run database");
    let global: Uuid = GLOBAL_PROJECT_ID.parse().expect("the global project id");
    {
        let connection = pool.get().await.expect("a connection");
        connection
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'resolve-global'), \
                 ($2, 'resolve-project'), ($3, 'resolve-foreign') ON CONFLICT (id) DO NOTHING",
                &[&global, &PROJECT, &FOREIGN],
            )
            .await
            .expect("seed the projects");
        for (id, project, name) in [
            (PROJECT_SHARED, PROJECT, "fixture-shared"),
            (GLOBAL_SHARED, global, "fixture-shared"),
            (GLOBAL_ONLY, global, "fixture-global"),
            (FOREIGN_ONLY, FOREIGN, "fixture-foreign"),
        ] {
            connection
                .execute(
                    "INSERT INTO mcp_servers (id, project_id, name, transport, command, enabled) \
                     VALUES ($1, $2, $3, 'stdio', 'fixture-command', true)",
                    &[&id, &project, &name],
                )
                .await
                .expect("seed the servers");
        }
    }
    let rows = [
        (
            "project shadows global",
            "fixture-shared".to_owned(),
            Some((PROJECT_SHARED, "fixture-shared")),
        ),
        (
            "name in another case",
            "FIXTURE-Global".to_owned(),
            Some((GLOBAL_ONLY, "fixture-global")),
        ),
        ("foreign name", "fixture-foreign".to_owned(), None),
        (
            "global id",
            GLOBAL_ONLY.to_string(),
            Some((GLOBAL_ONLY, "fixture-global")),
        ),
        (
            "shadowed global id",
            GLOBAL_SHARED.to_string(),
            Some((GLOBAL_SHARED, "fixture-shared")),
        ),
        ("foreign id", FOREIGN_ONLY.to_string(), None),
        ("id of no config", NO_CONFIG.to_string(), None),
        ("unknown name", "fixture-missing".to_owned(), None),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (label, name, config) in rows {
        let found = resolve_external(&pool, PROJECT, &name)
            .await
            .expect("the lookup reads");
        observed.push((label, found));
        wanted.push((
            label,
            config.map(|(id, name)| External {
                id,
                name: name.to_owned(),
            }),
        ));
    }
    drop(pool);
    database.teardown().expect("tear down the run database");
    assert_eq!(observed, wanted);
}

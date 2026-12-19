//! The hub-backed symbol index reads against Python's `CodeIndexStorage`, on one set of seeded
//! rows. Every expected value except the error text was recorded from Python; Python puts the
//! full database exception there, and Rust a fixed text with at most the SQLSTATE (D1).
//!
//! Needs the isolated test hub in `DATABASE_URL`, and fails without it.

use anyhow::{Result, ensure};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_plans::symbol_targets::{HubSymbolIndex, IndexReadError, SymbolIndexStorage};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use postgres::Client;
use uuid::{Uuid, uuid};

use Read::{File, Pinned, Stats, Symbols, Usages};

const M1: Uuid = uuid!("10000000-0000-0000-0000-000000000001");
const M2: Uuid = uuid!("10000000-0000-0000-0000-000000000002");
const MAIN: &str = "20000000-0000-0000-0000-000000000001";
const PARENT: &str = "20000000-0000-0000-0000-000000000002";
const BARE: &str = "20000000-0000-0000-0000-000000000003";
const MODULES: &str = "20000000-0000-0000-0000-000000000004";
const CALLED: &str = "40000000-0000-0000-0000-000000000014";

#[derive(Debug)]
enum Read {
    Stats(&'static str),
    File(&'static str, &'static str),
    Pinned(&'static str, &'static str),
    Symbols(&'static str, &'static str, &'static str),
    Usages(&'static str, &'static str),
}

/// Runs `test` on a fresh migrated database holding the seeded rows.
fn with_index(test: impl FnOnce(&dyn Fn() -> Result<Client>) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let connect = || connect_readwrite_without_grant(database.url());
    let result = connect()
        .and_then(|mut client| Ok(client.batch_execute(SEED)?))
        .and_then(|()| test(&connect));
    database.teardown()?;
    result
}

fn observe(index: &HubSymbolIndex, read: &Read) -> Vec<String> {
    let observed: Result<Vec<String>, IndexReadError> = match *read {
        Stats(project) => index.get_project_stats(project).map(|stats| {
            vec![
                stats.map_or("none".to_owned(), |stats| match stats.root_path {
                    Some(root) => format!("root={root}"),
                    None => "no root".to_owned(),
                }),
            ]
        }),
        File(project, path) => index.get_file(project, path).map(|file| {
            vec![file.map_or("none".to_owned(), |file| {
                format!("{} {}", file.content_hash, file.symbol_count)
            })]
        }),
        Pinned(project, path) => index.get_pinned_file(project, path).map(|pinned| {
            vec![pinned.map_or("none".to_owned(), |(source, file)| {
                format!("{source} {} {}", file.content_hash, file.symbol_count)
            })]
        }),
        Symbols(project, path, hash) => {
            index
                .get_symbols_for_file(project, path, hash)
                .map(|symbols| {
                    symbols
                        .into_iter()
                        .map(|symbol| {
                            format!(
                                "{} {}",
                                symbol.id.unwrap_or_default(),
                                symbol.qualified_name
                            )
                        })
                        .collect()
                })
        }
        Usages(project, symbol) => index.get_symbol_usages(project, symbol),
    };
    observed.unwrap_or_else(|error| vec![format!("error: {error}")])
}

#[test]
fn every_read_matches_python() -> Result<()> {
    with_index(|connect| {
        let first = HubSymbolIndex::new(connect()?, M1);
        let second = HubSymbolIndex::new(connect()?, M2);
        let mut failures = Vec::new();
        for (name, machine, read, expected) in CASES {
            let index = if *machine == M1 { &first } else { &second };
            let observed = observe(index, read);
            if observed != *expected {
                failures.push(format!("{name}: expected {expected:?}, got {observed:?}"));
            }
        }
        ensure!(
            failures.is_empty(),
            "{} of {} cases failed:\n{}",
            failures.len(),
            CASES.len(),
            failures.join("\n")
        );
        Ok(())
    })
}

/// A statement the server refuses reports its SQLSTATE and none of the server's text, and the
/// same index still answers afterwards.
#[test]
fn a_refused_statement_reports_only_its_sqlstate() -> Result<()> {
    with_index(|connect| {
        connect()?.batch_execute("ALTER TABLE code_calls RENAME TO secret_calls")?;
        let index = HubSymbolIndex::new(connect()?, M1);
        let observed = observe(&index, &Usages(MAIN, CALLED));
        ensure!(
            observed == ["error: the code index query failed (SQLSTATE 42P01)"],
            "got {observed:?}"
        );
        let observed = observe(&index, &File(MAIN, "src/a.py"));
        ensure!(observed == ["h2 3"], "got {observed:?}");
        Ok(())
    })
}

/// A lost connection names no host, port, user, database or URL, for every read.
#[test]
fn a_lost_connection_reports_no_connection_details() -> Result<()> {
    with_index(|connect| {
        let mut admin = connect()?;
        let mut client = connect()?;
        let pid: i32 = client.query_one("SELECT pg_backend_pid()", &[])?.get(0);
        let index = HubSymbolIndex::new(client, M1);
        admin.query_one("SELECT pg_terminate_backend($1, 5000)", &[&pid])?;
        // The first read may still receive the server's goodbye with its SQLSTATE.
        let first = observe(&index, &Stats(MAIN));
        ensure!(
            first == ["error: the code index query failed"]
                || first == ["error: the code index query failed (SQLSTATE 57P01)"],
            "got {first:?}"
        );
        for read in [
            Stats(MAIN),
            File(MAIN, "src/a.py"),
            Pinned(MAIN, "src/pinned.py"),
            Symbols(MAIN, "src/a.py", "h2"),
            Usages(MAIN, CALLED),
        ] {
            let observed = observe(&index, &read);
            ensure!(
                observed == ["error: the code index query failed"],
                "{read:?}: got {observed:?}"
            );
        }
        Ok(())
    })
}

type Case = (&'static str, Uuid, Read, &'static [&'static str]);

#[rustfmt::skip]
const CASES: &[Case] = &[
    ("stats present", M1, Stats(MAIN), &["root=/work/main"]),
    ("stats for the other machine", M2, Stats(MAIN), &["root=/other/main"]),
    ("stats only on the other machine", M1, Stats(BARE), &["none"]),
    ("stats absent", M1, Stats("20000000-0000-0000-0000-000000000063"), &["none"]),
    ("stats with an empty root", M1, Stats(MODULES), &["root="]),
    ("stats uppercase project", M1, Stats("2ABCDEF0-0000-0000-0000-000000000005"), &["root=/work/hex"]),
    ("stats braced project", M1, Stats("{20000000-0000-0000-0000-000000000001}"), &["root=/work/main"]),
    ("stats project not a uuid", M1, Stats("p1"), &["error: the code index query failed (SQLSTATE 22P02)"]),
    ("stats empty project", M1, Stats(""), &["error: the code index query failed (SQLSTATE 22P02)"]),
    ("stats project with NUL", M1, Stats("p\u{0}"), &["error: the code index query failed (SQLSTATE 22021)"]),
    ("file selected version", M1, File(MAIN, "src/a.py"), &["h2 3"]),
    ("file other machine's version", M2, File(MAIN, "src/a.py"), &["h1 1"]),
    ("file version never selected", M1, File(MAIN, "src/unselected.py"), &["none"]),
    ("file selected only elsewhere", M1, File(MAIN, "src/other_machine.py"), &["none"]),
    ("file deletion marker", M1, File(MAIN, "src/gone.py"), &["deleted 0"]),
    ("file unknown path", M1, File(MAIN, "src/none.py"), &["none"]),
    ("file other project", M1, File(PARENT, "src/a.py"), &["none"]),
    ("file path is case sensitive", M1, File(MAIN, "SRC/A.PY"), &["none"]),
    ("file path holds SQL", M1, File(MAIN, "src/a.py' OR '1'='1"), &["none"]),
    ("file path with NUL", M1, File(MAIN, "src/a.py\u{0}"), &["error: the code index query failed (SQLSTATE 22021)"]),
    ("file project not a uuid", M1, File("p1", "src/a.py"), &["error: the code index query failed (SQLSTATE 22P02)"]),
    ("pin present", M1, Pinned(MAIN, "src/pinned.py"), &["20000000-0000-0000-0000-000000000002 p1 4"]),
    ("pin shadowed by a local version", M1, Pinned(MAIN, "src/owned.py"), &["none"]),
    ("pin not shadowed by another machine's state", M2, Pinned(MAIN, "src/owned.py"), &["20000000-0000-0000-0000-000000000002 p1 5"]),
    ("pin shadowed by a deletion marker", M1, Pinned(MAIN, "src/dropped.py"), &["none"]),
    ("pin for the other machine", M1, Pinned(MAIN, "src/m2.py"), &["none"]),
    ("pin absent", M1, Pinned(MAIN, "src/none.py"), &["none"]),
    ("pin read from the source project", M1, Pinned(PARENT, "src/pinned.py"), &["none"]),
    ("pin project not a uuid", M1, Pinned("p1", "src/pinned.py"), &["error: the code index query failed (SQLSTATE 22P02)"]),
    ("symbols in line order", M1, Symbols(MAIN, "src/a.py", "h2"), &["40000000-0000-0000-0000-000000000002 Q.first", "40000000-0000-0000-0000-000000000003 Q.second", "40000000-0000-0000-0000-000000000001 Q.third"]),
    ("symbols of an older version", M1, Symbols(MAIN, "src/a.py", "h1"), &["40000000-0000-0000-0000-000000000004 Q.old"]),
    ("symbols on any machine", M2, Symbols(MAIN, "src/a.py", "h1"), &["40000000-0000-0000-0000-000000000004 Q.old"]),
    ("symbols unknown version", M1, Symbols(MAIN, "src/a.py", "h3"), &[]),
    ("symbols unknown path", M1, Symbols(MAIN, "src/none.py", "h1"), &[]),
    ("symbols other project", M1, Symbols(PARENT, "src/a.py", "h1"), &[]),
    ("symbols project not a uuid", M1, Symbols("p1", "src/a.py", "h1"), &["error: the code index query failed (SQLSTATE 22P02)"]),
    ("usages by call", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000014"), &["c/01.py", "c/02.py"]),
    ("usages by import", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000015"), &["i/01.py", "i/02.py", "i/10.py"]),
    ("usages by call and import", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000016"), &["i/04.py"]),
    ("usages whole word only", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000017"), &["i/06.py"]),
    ("usages case sensitive", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000018"), &["i/08.py"]),
    ("usages none", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000019"), &[]),
    ("usages unknown symbol", M1, Usages(MAIN, "40000000-0000-0000-0000-0000000003e7"), &[]),
    ("usages symbol not in the selected version", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000001a"), &[]),
    ("usages symbol selected only elsewhere", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000001b"), &[]),
    ("usages on the other machine", M2, Usages(MAIN, "40000000-0000-0000-0000-00000000001b"), &["c/m2.py"]),
    ("usages symbol of another project", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000001c"), &[]),
    ("usages symbol not a uuid", M1, Usages(MAIN, "sym"), &["error: the code index query failed (SQLSTATE 22P02)"]),
    ("usages project not a uuid", M1, Usages("p1", "40000000-0000-0000-0000-000000000014"), &["error: the code index query failed (SQLSTATE 22P02)"]),
    ("usages symbol with NUL", M1, Usages(MAIN, "s\u{0}"), &["error: the code index query failed (SQLSTATE 22021)"]),
    ("usages of the name 'a.b'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000028"), &["o/00.py"]),
    ("usages of the name 'a+b'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000029"), &["o/01.py"]),
    ("usages of the name 'a*b'", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000002a"), &["o/02.py"]),
    ("usages of the name 'a?b'", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000002b"), &["o/03.py"]),
    ("usages of the name 'a|b'", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000002c"), &["o/04.py"]),
    ("usages of the name 'a^b'", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000002d"), &["o/05.py"]),
    ("usages of the name 'a$b'", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000002e"), &["o/06.py"]),
    ("usages of the name 'a(b'", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000002f"), &["o/07.py"]),
    ("usages of the name 'a)b'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000030"), &["o/08.py"]),
    ("usages of the name 'a[b'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000031"), &["o/09.py"]),
    ("usages of the name 'a]b'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000032"), &["o/10.py"]),
    ("usages of the name 'a{2}b'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000033"), &["o/11.py"]),
    ("usages of the name 'a}b'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000034"), &["o/12.py"]),
    ("usages of the name 'a\\\\b'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000035"), &["o/13.py"]),
    ("usages of the name 'a\\\\db'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000036"), &["o/14.py"]),
    ("usages of the name 'a-b'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000037"), &["o/15.py"]),
    ("usages of the name 'a&b'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000038"), &["o/16.py"]),
    ("usages of the name 'a~b'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000039"), &["o/17.py"]),
    ("usages of the name 'a#b'", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000003a"), &["o/18.py"]),
    ("usages of the name 'a b'", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000003b"), &["o/19.py"]),
    ("usages of the name 'a\\tb'", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000003c"), &["o/20.py"]),
    ("usages of the name 'a\\nb'", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000003d"), &["o/21.py"]),
    ("usages of the name 'a\\rb'", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000003e"), &["o/22.py"]),
    ("usages of the name 'a\\x0bb'", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000003f"), &["o/23.py"]),
    ("usages of the name 'a\\x0cb'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000040"), &["o/24.py"]),
    ("usages of the name 'a:b'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000041"), &["o/25.py"]),
    ("usages of the name 'a/b'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000042"), &["o/26.py"]),
    ("usages of the name \"a'b\"", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000043"), &["o/27.py"]),
    ("usages of the name 'a%b'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000044"), &["o/28.py"]),
    ("usages of the name 'a\"b'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000045"), &["o/29.py"]),
    ("usages of the name '$a'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000046"), &[]),
    ("usages of the name 'a!'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000047"), &[]),
    ("usages of the name '*'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000048"), &[]),
    ("usages of the name '\\xe9'", M1, Usages(MAIN, "40000000-0000-0000-0000-000000000049"), &["o/33.py"]),
    ("usages of the name '\\u540d'", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000004a"), &["o/34.py"]),
    ("usages of the name ''", M1, Usages(MAIN, "40000000-0000-0000-0000-00000000004b"), &[]),
    ("modules of 'pkg/item.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000c8"), &["m/025.py", "m/086.py", "m/134.py", "m/135.py", "m/136.py"]),
    ("modules of 'pkg/__init__.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000c9"), &["m/024.py", "m/085.py", "m/133.py"]),
    ("modules of 'web/index.ts'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000ca"), &["m/033.py", "m/094.py", "m/154.py"]),
    ("modules of 'krate/mod.rs'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000cb"), &["m/017.py", "m/078.py", "m/118.py"]),
    ("modules of 'src/gobby/x.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000cc"), &["m/013.py", "m/029.py", "m/074.py", "m/090.py", "m/110.py", "m/111.py", "m/112.py", "m/140.py", "m/145.py", "m/150.py"]),
    ("modules of 'lib/x.rb'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000cd"), &["m/020.py", "m/034.py", "m/081.py", "m/095.py", "m/121.py", "m/124.py", "m/127.py", "m/155.py"]),
    ("modules of 'src/lib/z.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000ce"), &["m/021.py", "m/031.py", "m/038.py", "m/082.py", "m/092.py", "m/099.py", "m/122.py", "m/125.py", "m/128.py", "m/142.py", "m/147.py", "m/152.py", "m/165.py"]),
    ("modules of 'lib/src/z.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000cf"), &["m/019.py", "m/032.py", "m/038.py", "m/080.py", "m/093.py", "m/099.py", "m/120.py", "m/123.py", "m/126.py", "m/143.py", "m/148.py", "m/153.py", "m/165.py"]),
    ("modules of 'src/a/src/b.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000d0"), &["m/008.py", "m/028.py", "m/056.py", "m/058.py", "m/060.py", "m/069.py", "m/089.py", "m/139.py", "m/144.py", "m/149.py"]),
    ("modules of 'src/__init__.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000d1"), &["m/027.py", "m/088.py", "m/138.py"]),
    ("modules of 'lib/mod.rs'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000d2"), &["m/018.py", "m/079.py", "m/119.py"]),
    ("modules of 'index.ts'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000d3"), &[]),
    ("modules of 'mod.rs'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000d4"), &[]),
    ("modules of 'a.b/c.d.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000d5"), &["m/007.py", "m/053.py", "m/054.py", "m/055.py", "m/068.py"]),
    ("modules of '.hidden.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000d6"), &["m/002.py", "m/040.py", "m/063.py"]),
    ("modules of '.hidden'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000d7"), &["m/002.py", "m/040.py", "m/063.py"]),
    ("modules of 'noext'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000d8"), &["m/023.py", "m/084.py", "m/132.py"]),
    ("modules of 'dir/trailing.'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000d9"), &["m/011.py", "m/072.py", "m/104.py", "m/105.py", "m/106.py"]),
    ("modules of 'src/index/index.ts'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000da"), &["m/014.py", "m/030.py", "m/075.py", "m/091.py", "m/113.py", "m/141.py", "m/146.py", "m/151.py"]),
    ("modules of 'deep/src/mod.rs'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000db"), &["m/010.py", "m/071.py", "m/101.py", "m/102.py", "m/103.py"]),
    ("modules of 'src'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000dc"), &["m/027.py", "m/088.py", "m/138.py"]),
    ("modules of 'lib'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000dd"), &["m/018.py", "m/079.py", "m/119.py"]),
    ("modules of 'a b/c d.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000de"), &["m/006.py", "m/050.py", "m/051.py", "m/052.py", "m/067.py"]),
    ("modules of '\\xfcn\\xef/\\xe9.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000df"), &["m/039.py", "m/100.py", "m/166.py", "m/167.py", "m/168.py"]),
    ("modules of 'index/mod/q.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000e0"), &["m/016.py", "m/077.py", "m/114.py", "m/116.py", "m/117.py"]),
    ("modules of 'a//twice.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000e1"), &["m/009.py", "m/057.py", "m/059.py", "m/061.py", "m/070.py"]),
    ("modules of './dot/c.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000e2"), &["m/012.py", "m/073.py", "m/107.py", "m/108.py", "m/109.py"]),
    ("modules of 'x/../up.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000e3"), &["m/036.py", "m/097.py", "m/157.py", "m/160.py", "m/163.py"]),
    ("modules of '..two.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000e4"), &["m/000.py", "m/001.py", "m/062.py"]),
    ("modules of 'x/...'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000e5"), &["m/035.py", "m/096.py", "m/156.py", "m/159.py", "m/162.py"]),
    ("modules of 'mysrc/y.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000e6"), &["m/022.py", "m/083.py", "m/129.py", "m/130.py", "m/131.py"]),
    ("modules of 'SRC/y.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000e7"), &["m/005.py", "m/047.py", "m/048.py", "m/049.py", "m/066.py"]),
    ("modules of '/abs/src/q.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000e8"), &["m/004.py", "m/026.py", "m/041.py", "m/045.py", "m/046.py", "m/065.py", "m/087.py", "m/137.py"]),
    ("modules of '//two/q.py'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000e9"), &["m/003.py", "m/042.py", "m/043.py", "m/044.py", "m/064.py"]),
    ("modules of 'x/dir.d/'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000ea"), &["m/037.py", "m/098.py", "m/158.py", "m/161.py", "m/164.py"]),
    ("modules of 'index.test.ts'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000eb"), &["m/015.py", "m/076.py", "m/115.py"]),
    ("modules of '__init__.pyi'", M1, Usages(MODULES, "40000000-0000-0000-0000-0000000000ec"), &[]),
];

const SEED: &str = r#"
INSERT INTO users (id, email, name, password_hash) VALUES
  ('10000000-0000-0000-0000-000000000009', 'owner@example.test', 'owner', 'x');
INSERT INTO machines (id, owner_user_id) VALUES
  ('10000000-0000-0000-0000-000000000001', '10000000-0000-0000-0000-000000000009'),
  ('10000000-0000-0000-0000-000000000002', '10000000-0000-0000-0000-000000000009');
INSERT INTO code_indexed_projects (id) VALUES
  ('20000000-0000-0000-0000-000000000001'),
  ('20000000-0000-0000-0000-000000000002'),
  ('20000000-0000-0000-0000-000000000003'),
  ('20000000-0000-0000-0000-000000000004'),
  ('2abcdef0-0000-0000-0000-000000000005');
INSERT INTO code_indexed_project_states (machine_id, project_id, root_path) VALUES
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', '/work/main'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000002', '/work/parent'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', ''),
  ('10000000-0000-0000-0000-000000000002', '20000000-0000-0000-0000-000000000001', '/other/main'),
  ('10000000-0000-0000-0000-000000000002', '20000000-0000-0000-0000-000000000003', '/other/bare'),
  ('10000000-0000-0000-0000-000000000001', '2abcdef0-0000-0000-0000-000000000005', '/work/hex');
INSERT INTO code_indexed_files (id, project_id, file_path, content_hash, symbol_count, language) VALUES
  ('30000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'src/a.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000002', '20000000-0000-0000-0000-000000000001', 'src/a.py', 'h2', 3, 'python'),
  ('30000000-0000-0000-0000-000000000003', '20000000-0000-0000-0000-000000000001', 'src/unselected.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000004', '20000000-0000-0000-0000-000000000001', 'src/other_machine.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000005', '20000000-0000-0000-0000-000000000001', 'src/gone.py', 'deleted', 0, '__gcode_deleted__'),
  ('30000000-0000-0000-0000-000000000006', '20000000-0000-0000-0000-000000000002', 'src/pinned.py', 'p1', 4, 'python'),
  ('30000000-0000-0000-0000-000000000007', '20000000-0000-0000-0000-000000000002', 'src/owned.py', 'p1', 5, 'python'),
  ('30000000-0000-0000-0000-000000000008', '20000000-0000-0000-0000-000000000002', 'src/dropped.py', 'p1', 6, 'python'),
  ('30000000-0000-0000-0000-000000000009', '20000000-0000-0000-0000-000000000002', 'src/m2.py', 'p1', 7, 'python'),
  ('30000000-0000-0000-0000-00000000000a', '20000000-0000-0000-0000-000000000002', 'src/pinned.py', 'p2', 9, 'python'),
  ('30000000-0000-0000-0000-00000000000b', '20000000-0000-0000-0000-000000000001', 'src/owned.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000000c', '20000000-0000-0000-0000-000000000001', 'src/dropped.py', 'deleted', 0, '__gcode_deleted__'),
  ('30000000-0000-0000-0000-00000000000d', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 9, 'python'),
  ('30000000-0000-0000-0000-00000000000e', '20000000-0000-0000-0000-000000000001', 'c/02.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000000f', '20000000-0000-0000-0000-000000000001', 'c/01.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000010', '20000000-0000-0000-0000-000000000001', 'c/stale.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000011', '20000000-0000-0000-0000-000000000001', 'c/stale.py', 'h2', 0, 'python'),
  ('30000000-0000-0000-0000-000000000012', '20000000-0000-0000-0000-000000000001', 'c/m2.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000013', '20000000-0000-0000-0000-000000000002', 'c/foreign.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000014', '20000000-0000-0000-0000-000000000001', 'i/01.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000015', '20000000-0000-0000-0000-000000000001', 'i/02.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000016', '20000000-0000-0000-0000-000000000001', 'i/03.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000017', '20000000-0000-0000-0000-000000000001', 'i/04.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000018', '20000000-0000-0000-0000-000000000001', 'i/05.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000019', '20000000-0000-0000-0000-000000000001', 'i/06.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000001a', '20000000-0000-0000-0000-000000000001', 'i/07.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000001b', '20000000-0000-0000-0000-000000000001', 'i/08.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000001c', '20000000-0000-0000-0000-000000000001', 'i/09.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000001d', '20000000-0000-0000-0000-000000000001', 'i/10.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000001e', '20000000-0000-0000-0000-000000000001', 'i/11.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000001f', '20000000-0000-0000-0000-000000000001', 'i/11.py', 'h2', 0, 'python'),
  ('30000000-0000-0000-0000-000000000020', '20000000-0000-0000-0000-000000000001', 'i/12.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000021', '20000000-0000-0000-0000-000000000001', 'i/13.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000022', '20000000-0000-0000-0000-000000000001', 'o/00.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000023', '20000000-0000-0000-0000-000000000001', 'o/01.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000024', '20000000-0000-0000-0000-000000000001', 'o/02.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000025', '20000000-0000-0000-0000-000000000001', 'o/03.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000026', '20000000-0000-0000-0000-000000000001', 'o/04.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000027', '20000000-0000-0000-0000-000000000001', 'o/05.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000028', '20000000-0000-0000-0000-000000000001', 'o/06.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000029', '20000000-0000-0000-0000-000000000001', 'o/07.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000002a', '20000000-0000-0000-0000-000000000001', 'o/08.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000002b', '20000000-0000-0000-0000-000000000001', 'o/09.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000002c', '20000000-0000-0000-0000-000000000001', 'o/10.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000002d', '20000000-0000-0000-0000-000000000001', 'o/11.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000002e', '20000000-0000-0000-0000-000000000001', 'o/12.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000002f', '20000000-0000-0000-0000-000000000001', 'o/13.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000030', '20000000-0000-0000-0000-000000000001', 'o/14.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000031', '20000000-0000-0000-0000-000000000001', 'o/15.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000032', '20000000-0000-0000-0000-000000000001', 'o/16.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000033', '20000000-0000-0000-0000-000000000001', 'o/17.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000034', '20000000-0000-0000-0000-000000000001', 'o/18.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000035', '20000000-0000-0000-0000-000000000001', 'o/19.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000036', '20000000-0000-0000-0000-000000000001', 'o/20.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000037', '20000000-0000-0000-0000-000000000001', 'o/21.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000038', '20000000-0000-0000-0000-000000000001', 'o/22.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000039', '20000000-0000-0000-0000-000000000001', 'o/23.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000003a', '20000000-0000-0000-0000-000000000001', 'o/24.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000003b', '20000000-0000-0000-0000-000000000001', 'o/25.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000003c', '20000000-0000-0000-0000-000000000001', 'o/26.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000003d', '20000000-0000-0000-0000-000000000001', 'o/27.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000003e', '20000000-0000-0000-0000-000000000001', 'o/28.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-00000000003f', '20000000-0000-0000-0000-000000000001', 'o/29.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000040', '20000000-0000-0000-0000-000000000001', 'o/30.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000041', '20000000-0000-0000-0000-000000000001', 'o/31.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000042', '20000000-0000-0000-0000-000000000001', 'o/32.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000043', '20000000-0000-0000-0000-000000000001', 'o/33.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000044', '20000000-0000-0000-0000-000000000001', 'o/34.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000045', '20000000-0000-0000-0000-000000000001', 'o/35.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000046', '20000000-0000-0000-0000-000000000001', 'o/near.py', 'h1', 0, 'python'),
  ('30000000-0000-0000-0000-000000000047', '20000000-0000-0000-0000-000000000004', 'pkg/item.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000048', '20000000-0000-0000-0000-000000000004', 'pkg/__init__.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000049', '20000000-0000-0000-0000-000000000004', 'web/index.ts', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-00000000004a', '20000000-0000-0000-0000-000000000004', 'krate/mod.rs', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-00000000004b', '20000000-0000-0000-0000-000000000004', 'src/gobby/x.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-00000000004c', '20000000-0000-0000-0000-000000000004', 'lib/x.rb', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-00000000004d', '20000000-0000-0000-0000-000000000004', 'src/lib/z.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-00000000004e', '20000000-0000-0000-0000-000000000004', 'lib/src/z.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-00000000004f', '20000000-0000-0000-0000-000000000004', 'src/a/src/b.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000050', '20000000-0000-0000-0000-000000000004', 'src/__init__.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000051', '20000000-0000-0000-0000-000000000004', 'lib/mod.rs', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000052', '20000000-0000-0000-0000-000000000004', 'index.ts', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000053', '20000000-0000-0000-0000-000000000004', 'mod.rs', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000054', '20000000-0000-0000-0000-000000000004', 'a.b/c.d.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000055', '20000000-0000-0000-0000-000000000004', '.hidden.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000056', '20000000-0000-0000-0000-000000000004', '.hidden', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000057', '20000000-0000-0000-0000-000000000004', 'noext', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000058', '20000000-0000-0000-0000-000000000004', 'dir/trailing.', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000059', '20000000-0000-0000-0000-000000000004', 'src/index/index.ts', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-00000000005a', '20000000-0000-0000-0000-000000000004', 'deep/src/mod.rs', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-00000000005b', '20000000-0000-0000-0000-000000000004', 'src', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-00000000005c', '20000000-0000-0000-0000-000000000004', 'lib', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-00000000005d', '20000000-0000-0000-0000-000000000004', 'a b/c d.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-00000000005e', '20000000-0000-0000-0000-000000000004', 'ünï/é.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-00000000005f', '20000000-0000-0000-0000-000000000004', 'index/mod/q.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000060', '20000000-0000-0000-0000-000000000004', 'a//twice.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000061', '20000000-0000-0000-0000-000000000004', './dot/c.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000062', '20000000-0000-0000-0000-000000000004', 'x/../up.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000063', '20000000-0000-0000-0000-000000000004', '..two.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000064', '20000000-0000-0000-0000-000000000004', 'x/...', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000065', '20000000-0000-0000-0000-000000000004', 'mysrc/y.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000066', '20000000-0000-0000-0000-000000000004', 'SRC/y.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000067', '20000000-0000-0000-0000-000000000004', '/abs/src/q.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000068', '20000000-0000-0000-0000-000000000004', '//two/q.py', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-000000000069', '20000000-0000-0000-0000-000000000004', 'x/dir.d/', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-00000000006a', '20000000-0000-0000-0000-000000000004', 'index.test.ts', 'h1', 1, 'python'),
  ('30000000-0000-0000-0000-00000000006b', '20000000-0000-0000-0000-000000000004', '__init__.pyi', 'h1', 1, 'python');
INSERT INTO code_indexed_file_states (machine_id, project_id, file_path, content_hash) VALUES
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'src/a.py', 'h2'),
  ('10000000-0000-0000-0000-000000000002', '20000000-0000-0000-0000-000000000001', 'src/a.py', 'h1'),
  ('10000000-0000-0000-0000-000000000002', '20000000-0000-0000-0000-000000000001', 'src/other_machine.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'src/gone.py', 'deleted'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000002', 'src/pinned.py', 'p2'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'src/owned.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'src/dropped.py', 'deleted'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'c/02.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'c/01.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'c/stale.py', 'h2'),
  ('10000000-0000-0000-0000-000000000002', '20000000-0000-0000-0000-000000000001', 'c/m2.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000002', 'c/foreign.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'i/01.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'i/02.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'i/03.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'i/04.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'i/05.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'i/06.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'i/07.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'i/08.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'i/09.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'i/10.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'i/11.py', 'h2'),
  ('10000000-0000-0000-0000-000000000002', '20000000-0000-0000-0000-000000000001', 'i/12.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'i/13.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/00.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/01.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/02.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/03.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/04.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/05.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/06.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/07.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/08.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/09.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/10.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/11.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/12.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/13.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/14.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/15.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/16.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/17.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/18.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/19.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/20.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/21.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/22.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/23.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/24.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/25.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/26.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/27.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/28.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/29.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/30.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/31.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/32.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/33.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/34.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/35.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'o/near.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'pkg/item.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'pkg/__init__.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'web/index.ts', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'krate/mod.rs', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'src/gobby/x.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'lib/x.rb', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'src/lib/z.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'lib/src/z.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'src/a/src/b.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'src/__init__.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'lib/mod.rs', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'index.ts', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'mod.rs', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'a.b/c.d.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', '.hidden.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', '.hidden', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'noext', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'dir/trailing.', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'src/index/index.ts', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'deep/src/mod.rs', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'src', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'lib', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'a b/c d.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'ünï/é.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'index/mod/q.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'a//twice.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', './dot/c.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'x/../up.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', '..two.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'x/...', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'mysrc/y.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'SRC/y.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', '/abs/src/q.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', '//two/q.py', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'x/dir.d/', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', 'index.test.ts', 'h1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', '__init__.pyi', 'h1');
INSERT INTO code_overlay_pins (machine_id, overlay_project_id, file_path, source_project_id, content_hash) VALUES
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'src/pinned.py', '20000000-0000-0000-0000-000000000002', 'p1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'src/owned.py', '20000000-0000-0000-0000-000000000002', 'p1'),
  ('10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'src/dropped.py', '20000000-0000-0000-0000-000000000002', 'p1'),
  ('10000000-0000-0000-0000-000000000002', '20000000-0000-0000-0000-000000000001', 'src/m2.py', '20000000-0000-0000-0000-000000000002', 'p1'),
  ('10000000-0000-0000-0000-000000000002', '20000000-0000-0000-0000-000000000001', 'src/owned.py', '20000000-0000-0000-0000-000000000002', 'p1');
INSERT INTO code_symbols (id, project_id, file_path, file_content_hash, line_start, name, qualified_name, kind, language, byte_start, byte_end, line_end, content_hash) VALUES
  ('40000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'src/a.py', 'h2', 30, 'third', 'Q.third', 'function', 'python', 0, 1, 30, 'c'),
  ('40000000-0000-0000-0000-000000000002', '20000000-0000-0000-0000-000000000001', 'src/a.py', 'h2', 2, 'first', 'Q.first', 'function', 'python', 0, 1, 2, 'c'),
  ('40000000-0000-0000-0000-000000000003', '20000000-0000-0000-0000-000000000001', 'src/a.py', 'h2', 11, 'second', 'Q.second', 'function', 'python', 0, 1, 11, 'c'),
  ('40000000-0000-0000-0000-000000000004', '20000000-0000-0000-0000-000000000001', 'src/a.py', 'h1', 1, 'old', 'Q.old', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000014', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'called', 'Q.called', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000015', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'imported', 'Q.imported', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000016', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'both', 'Q.both', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000017', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'run', 'Q.run', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000018', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'Cased', 'Q.Cased', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000019', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'unused', 'Q.unused', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000028', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a.b', 'Q.a.b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000029', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a+b', 'Q.a+b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000002a', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a*b', 'Q.a*b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000002b', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a?b', 'Q.a?b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000002c', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a|b', 'Q.a|b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000002d', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a^b', 'Q.a^b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000002e', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a$b', 'Q.a$b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000002f', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a(b', 'Q.a(b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000030', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a)b', 'Q.a)b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000031', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a[b', 'Q.a[b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000032', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a]b', 'Q.a]b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000033', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a{2}b', 'Q.a{2}b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000034', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a}b', 'Q.a}b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000035', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, E'a\\b', E'Q.a\\b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000036', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, E'a\\db', E'Q.a\\db', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000037', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a-b', 'Q.a-b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000038', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a&b', 'Q.a&b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000039', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a~b', 'Q.a~b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000003a', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a#b', 'Q.a#b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000003b', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a b', 'Q.a b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000003c', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, E'a\x09b', E'Q.a\x09b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000003d', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, E'a\x0ab', E'Q.a\x0ab', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000003e', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, E'a\x0db', E'Q.a\x0db', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000003f', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, E'a\x0bb', E'Q.a\x0bb', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000040', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, E'a\x0cb', E'Q.a\x0cb', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000041', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a:b', 'Q.a:b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000042', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a/b', 'Q.a/b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000043', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a''b', 'Q.a''b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000044', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a%b', 'Q.a%b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000045', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a"b', 'Q.a"b', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000046', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, '$a', 'Q.$a', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000047', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'a!', 'Q.a!', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000048', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, '*', 'Q.*', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-000000000049', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, 'é', 'Q.é', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000004a', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, '名', 'Q.名', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000004b', '20000000-0000-0000-0000-000000000001', 'def/target.py', 'h1', 1, '', 'Q.', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000001a', '20000000-0000-0000-0000-000000000001', 'c/stale.py', 'h1', 1, 'stale_symbol', 'Q.stale_symbol', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000001b', '20000000-0000-0000-0000-000000000001', 'c/m2.py', 'h1', 1, 'm2_symbol', 'Q.m2_symbol', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-00000000001c', '20000000-0000-0000-0000-000000000002', 'c/foreign.py', 'h1', 1, 'parent_symbol', 'Q.parent_symbol', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000c8', '20000000-0000-0000-0000-000000000004', 'pkg/item.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000c9', '20000000-0000-0000-0000-000000000004', 'pkg/__init__.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000ca', '20000000-0000-0000-0000-000000000004', 'web/index.ts', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000cb', '20000000-0000-0000-0000-000000000004', 'krate/mod.rs', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000cc', '20000000-0000-0000-0000-000000000004', 'src/gobby/x.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000cd', '20000000-0000-0000-0000-000000000004', 'lib/x.rb', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000ce', '20000000-0000-0000-0000-000000000004', 'src/lib/z.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000cf', '20000000-0000-0000-0000-000000000004', 'lib/src/z.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000d0', '20000000-0000-0000-0000-000000000004', 'src/a/src/b.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000d1', '20000000-0000-0000-0000-000000000004', 'src/__init__.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000d2', '20000000-0000-0000-0000-000000000004', 'lib/mod.rs', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000d3', '20000000-0000-0000-0000-000000000004', 'index.ts', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000d4', '20000000-0000-0000-0000-000000000004', 'mod.rs', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000d5', '20000000-0000-0000-0000-000000000004', 'a.b/c.d.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000d6', '20000000-0000-0000-0000-000000000004', '.hidden.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000d7', '20000000-0000-0000-0000-000000000004', '.hidden', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000d8', '20000000-0000-0000-0000-000000000004', 'noext', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000d9', '20000000-0000-0000-0000-000000000004', 'dir/trailing.', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000da', '20000000-0000-0000-0000-000000000004', 'src/index/index.ts', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000db', '20000000-0000-0000-0000-000000000004', 'deep/src/mod.rs', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000dc', '20000000-0000-0000-0000-000000000004', 'src', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000dd', '20000000-0000-0000-0000-000000000004', 'lib', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000de', '20000000-0000-0000-0000-000000000004', 'a b/c d.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000df', '20000000-0000-0000-0000-000000000004', 'ünï/é.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000e0', '20000000-0000-0000-0000-000000000004', 'index/mod/q.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000e1', '20000000-0000-0000-0000-000000000004', 'a//twice.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000e2', '20000000-0000-0000-0000-000000000004', './dot/c.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000e3', '20000000-0000-0000-0000-000000000004', 'x/../up.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000e4', '20000000-0000-0000-0000-000000000004', '..two.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000e5', '20000000-0000-0000-0000-000000000004', 'x/...', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000e6', '20000000-0000-0000-0000-000000000004', 'mysrc/y.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000e7', '20000000-0000-0000-0000-000000000004', 'SRC/y.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000e8', '20000000-0000-0000-0000-000000000004', '/abs/src/q.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000e9', '20000000-0000-0000-0000-000000000004', '//two/q.py', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000ea', '20000000-0000-0000-0000-000000000004', 'x/dir.d/', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000eb', '20000000-0000-0000-0000-000000000004', 'index.test.ts', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c'),
  ('40000000-0000-0000-0000-0000000000ec', '20000000-0000-0000-0000-000000000004', '__init__.pyi', 'h1', 1, 'widget', 'Q.widget', 'function', 'python', 0, 1, 1, 'c');
INSERT INTO code_calls (project_id, file_path, content_hash, callee_symbol_id, callee_name, line) VALUES
  ('20000000-0000-0000-0000-000000000001', 'c/02.py', 'h1', '40000000-0000-0000-0000-000000000014', 'callee', 1),
  ('20000000-0000-0000-0000-000000000001', 'c/01.py', 'h1', '40000000-0000-0000-0000-000000000014', 'callee', 1),
  ('20000000-0000-0000-0000-000000000001', 'c/01.py', 'h1', '40000000-0000-0000-0000-000000000014', 'callee', 7),
  ('20000000-0000-0000-0000-000000000001', 'c/stale.py', 'h1', '40000000-0000-0000-0000-000000000014', 'callee', 1),
  ('20000000-0000-0000-0000-000000000001', 'c/m2.py', 'h1', '40000000-0000-0000-0000-000000000014', 'callee', 1),
  ('20000000-0000-0000-0000-000000000002', 'c/foreign.py', 'h1', '40000000-0000-0000-0000-000000000014', 'callee', 1),
  ('20000000-0000-0000-0000-000000000001', 'i/04.py', 'h1', '40000000-0000-0000-0000-000000000016', 'callee', 1),
  ('20000000-0000-0000-0000-000000000001', 'c/m2.py', 'h1', '40000000-0000-0000-0000-00000000001b', 'callee', 1);
INSERT INTO code_imports (project_id, source_file, content_hash, target_module) VALUES
  ('20000000-0000-0000-0000-000000000001', 'i/01.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'i/02.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'i/03.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'i/04.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'i/05.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'i/06.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'i/07.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'i/08.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'i/09.py', 'h1', 'def.targets'),
  ('20000000-0000-0000-0000-000000000001', 'i/10.py', 'h1', 'def/target'),
  ('20000000-0000-0000-0000-000000000001', 'i/11.py', 'h2', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'i/12.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'i/13.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/00.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/01.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/02.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/03.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/04.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/05.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/06.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/07.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/08.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/09.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/10.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/11.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/12.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/13.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/14.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/15.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/16.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/17.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/18.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/19.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/20.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/21.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/22.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/23.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/24.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/25.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/26.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/27.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/28.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/29.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/30.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/31.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/32.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/33.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/34.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/35.py', 'h1', 'def.target'),
  ('20000000-0000-0000-0000-000000000001', 'o/near.py', 'h1', 'def.target');
INSERT INTO code_content_chunks (id, project_id, file_path, content_hash, chunk_index, line_start, line_end, content) VALUES
  ('50000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000001', 'i/01.py', 'h1', 0, 1, 1, 'from def.target import imported'),
  ('50000000-0000-0000-0000-000000000002', '20000000-0000-0000-0000-000000000001', 'i/02.py', 'h1', 0, 1, 1, 'patch("def.target.imported")'),
  ('50000000-0000-0000-0000-000000000003', '20000000-0000-0000-0000-000000000001', 'i/03.py', 'h1', 0, 1, 1, 'from def.target import other'),
  ('50000000-0000-0000-0000-000000000004', '20000000-0000-0000-0000-000000000001', 'i/04.py', 'h1', 0, 1, 1, 'both(1)'),
  ('50000000-0000-0000-0000-000000000005', '20000000-0000-0000-0000-000000000001', 'i/05.py', 'h1', 0, 1, 1, 'runner rerun run_all _run'),
  ('50000000-0000-0000-0000-000000000006', '20000000-0000-0000-0000-000000000001', 'i/06.py', 'h1', 0, 1, 1, 'x.run()'),
  ('50000000-0000-0000-0000-000000000007', '20000000-0000-0000-0000-000000000001', 'i/07.py', 'h1', 0, 1, 1, 'cased'),
  ('50000000-0000-0000-0000-000000000008', '20000000-0000-0000-0000-000000000001', 'i/08.py', 'h1', 0, 1, 1, 'Cased'),
  ('50000000-0000-0000-0000-000000000009', '20000000-0000-0000-0000-000000000001', 'i/09.py', 'h1', 0, 1, 1, 'imported'),
  ('50000000-0000-0000-0000-00000000000a', '20000000-0000-0000-0000-000000000001', 'i/10.py', 'h1', 0, 1, 1, 'nothing here'),
  ('50000000-0000-0000-0000-00000000000b', '20000000-0000-0000-0000-000000000001', 'i/10.py', 'h1', 1, 1, 1, E'line one\x0aimported\x0a'),
  ('50000000-0000-0000-0000-00000000000c', '20000000-0000-0000-0000-000000000001', 'i/11.py', 'h1', 0, 1, 1, 'imported'),
  ('50000000-0000-0000-0000-00000000000d', '20000000-0000-0000-0000-000000000001', 'i/12.py', 'h1', 0, 1, 1, 'imported'),
  ('50000000-0000-0000-0000-00000000000e', '20000000-0000-0000-0000-000000000001', 'o/00.py', 'h1', 0, 1, 1, '; a.b ;'),
  ('50000000-0000-0000-0000-00000000000f', '20000000-0000-0000-0000-000000000001', 'o/01.py', 'h1', 0, 1, 1, '; a+b ;'),
  ('50000000-0000-0000-0000-000000000010', '20000000-0000-0000-0000-000000000001', 'o/02.py', 'h1', 0, 1, 1, '; a*b ;'),
  ('50000000-0000-0000-0000-000000000011', '20000000-0000-0000-0000-000000000001', 'o/03.py', 'h1', 0, 1, 1, '; a?b ;'),
  ('50000000-0000-0000-0000-000000000012', '20000000-0000-0000-0000-000000000001', 'o/04.py', 'h1', 0, 1, 1, '; a|b ;'),
  ('50000000-0000-0000-0000-000000000013', '20000000-0000-0000-0000-000000000001', 'o/05.py', 'h1', 0, 1, 1, '; a^b ;'),
  ('50000000-0000-0000-0000-000000000014', '20000000-0000-0000-0000-000000000001', 'o/06.py', 'h1', 0, 1, 1, '; a$b ;'),
  ('50000000-0000-0000-0000-000000000015', '20000000-0000-0000-0000-000000000001', 'o/07.py', 'h1', 0, 1, 1, '; a(b ;'),
  ('50000000-0000-0000-0000-000000000016', '20000000-0000-0000-0000-000000000001', 'o/08.py', 'h1', 0, 1, 1, '; a)b ;'),
  ('50000000-0000-0000-0000-000000000017', '20000000-0000-0000-0000-000000000001', 'o/09.py', 'h1', 0, 1, 1, '; a[b ;'),
  ('50000000-0000-0000-0000-000000000018', '20000000-0000-0000-0000-000000000001', 'o/10.py', 'h1', 0, 1, 1, '; a]b ;'),
  ('50000000-0000-0000-0000-000000000019', '20000000-0000-0000-0000-000000000001', 'o/11.py', 'h1', 0, 1, 1, '; a{2}b ;'),
  ('50000000-0000-0000-0000-00000000001a', '20000000-0000-0000-0000-000000000001', 'o/12.py', 'h1', 0, 1, 1, '; a}b ;'),
  ('50000000-0000-0000-0000-00000000001b', '20000000-0000-0000-0000-000000000001', 'o/13.py', 'h1', 0, 1, 1, E'; a\\b ;'),
  ('50000000-0000-0000-0000-00000000001c', '20000000-0000-0000-0000-000000000001', 'o/14.py', 'h1', 0, 1, 1, E'; a\\db ;'),
  ('50000000-0000-0000-0000-00000000001d', '20000000-0000-0000-0000-000000000001', 'o/15.py', 'h1', 0, 1, 1, '; a-b ;'),
  ('50000000-0000-0000-0000-00000000001e', '20000000-0000-0000-0000-000000000001', 'o/16.py', 'h1', 0, 1, 1, '; a&b ;'),
  ('50000000-0000-0000-0000-00000000001f', '20000000-0000-0000-0000-000000000001', 'o/17.py', 'h1', 0, 1, 1, '; a~b ;'),
  ('50000000-0000-0000-0000-000000000020', '20000000-0000-0000-0000-000000000001', 'o/18.py', 'h1', 0, 1, 1, '; a#b ;'),
  ('50000000-0000-0000-0000-000000000021', '20000000-0000-0000-0000-000000000001', 'o/19.py', 'h1', 0, 1, 1, '; a b ;'),
  ('50000000-0000-0000-0000-000000000022', '20000000-0000-0000-0000-000000000001', 'o/20.py', 'h1', 0, 1, 1, E'; a\x09b ;'),
  ('50000000-0000-0000-0000-000000000023', '20000000-0000-0000-0000-000000000001', 'o/21.py', 'h1', 0, 1, 1, E'; a\x0ab ;'),
  ('50000000-0000-0000-0000-000000000024', '20000000-0000-0000-0000-000000000001', 'o/22.py', 'h1', 0, 1, 1, E'; a\x0db ;'),
  ('50000000-0000-0000-0000-000000000025', '20000000-0000-0000-0000-000000000001', 'o/23.py', 'h1', 0, 1, 1, E'; a\x0bb ;'),
  ('50000000-0000-0000-0000-000000000026', '20000000-0000-0000-0000-000000000001', 'o/24.py', 'h1', 0, 1, 1, E'; a\x0cb ;'),
  ('50000000-0000-0000-0000-000000000027', '20000000-0000-0000-0000-000000000001', 'o/25.py', 'h1', 0, 1, 1, '; a:b ;'),
  ('50000000-0000-0000-0000-000000000028', '20000000-0000-0000-0000-000000000001', 'o/26.py', 'h1', 0, 1, 1, '; a/b ;'),
  ('50000000-0000-0000-0000-000000000029', '20000000-0000-0000-0000-000000000001', 'o/27.py', 'h1', 0, 1, 1, '; a''b ;'),
  ('50000000-0000-0000-0000-00000000002a', '20000000-0000-0000-0000-000000000001', 'o/28.py', 'h1', 0, 1, 1, '; a%b ;'),
  ('50000000-0000-0000-0000-00000000002b', '20000000-0000-0000-0000-000000000001', 'o/29.py', 'h1', 0, 1, 1, '; a"b ;'),
  ('50000000-0000-0000-0000-00000000002c', '20000000-0000-0000-0000-000000000001', 'o/30.py', 'h1', 0, 1, 1, '; $a ;'),
  ('50000000-0000-0000-0000-00000000002d', '20000000-0000-0000-0000-000000000001', 'o/31.py', 'h1', 0, 1, 1, '; a! ;'),
  ('50000000-0000-0000-0000-00000000002e', '20000000-0000-0000-0000-000000000001', 'o/32.py', 'h1', 0, 1, 1, '; * ;'),
  ('50000000-0000-0000-0000-00000000002f', '20000000-0000-0000-0000-000000000001', 'o/33.py', 'h1', 0, 1, 1, '; é ;'),
  ('50000000-0000-0000-0000-000000000030', '20000000-0000-0000-0000-000000000001', 'o/34.py', 'h1', 0, 1, 1, '; 名 ;'),
  ('50000000-0000-0000-0000-000000000031', '20000000-0000-0000-0000-000000000001', 'o/35.py', 'h1', 0, 1, 1, ';  ;'),
  ('50000000-0000-0000-0000-000000000032', '20000000-0000-0000-0000-000000000001', 'o/near.py', 'h1', 0, 1, 1, '; axb ; ab ; aab ; aabb ; a1b ; a2b ;');
CREATE TEMP TABLE module_names AS SELECT 'm/' || lpad((n - 1)::text, 3, '0') || '.py' AS path, module, n
FROM unnest(ARRAY[
  '..two',
  './..two',
  './.hidden',
  './///two/q',
  './//abs/src/q',
  './SRC/y',
  './a b/c d',
  './a.b/c.d',
  './a/src/b',
  './a/twice',
  './deep/src',
  './dir/trailing',
  './dot/c',
  './gobby/x',
  './index',
  './index.test',
  './index/mod/q',
  './krate',
  './lib',
  './lib/src/z',
  './lib/x',
  './lib/z',
  './mysrc/y',
  './noext',
  './pkg',
  './pkg/item',
  './q',
  './src',
  './src/a/src/b',
  './src/gobby/x',
  './src/index',
  './src/lib/z',
  './src/z',
  './web',
  './x',
  './x/...',
  './x/../up',
  './x/dir',
  './z',
  './ünï/é',
  '.hidden',
  '/.abs.src.q',
  '//.two.q',
  '///two/q',
  '//::two::q',
  '//abs/src/q',
  '/::abs::src::q',
  'SRC.y',
  'SRC/y',
  'SRC::y',
  'a b.c d',
  'a b/c d',
  'a b::c d',
  'a.b.c.d',
  'a.b/c.d',
  'a.b::c.d',
  'a.src.b',
  'a.twice',
  'a/src/b',
  'a/twice',
  'a::src::b',
  'a::twice',
  'crate::..two',
  'crate::.hidden',
  'crate:://::two::q',
  'crate::/::abs::src::q',
  'crate::SRC::y',
  'crate::a b::c d',
  'crate::a.b::c.d',
  'crate::a::src::b',
  'crate::a::twice',
  'crate::deep::src',
  'crate::dir::trailing',
  'crate::dot::c',
  'crate::gobby::x',
  'crate::index',
  'crate::index.test',
  'crate::index::mod::q',
  'crate::krate',
  'crate::lib',
  'crate::lib::src::z',
  'crate::lib::x',
  'crate::lib::z',
  'crate::mysrc::y',
  'crate::noext',
  'crate::pkg',
  'crate::pkg::item',
  'crate::q',
  'crate::src',
  'crate::src::a::src::b',
  'crate::src::gobby::x',
  'crate::src::index',
  'crate::src::lib::z',
  'crate::src::z',
  'crate::web',
  'crate::x',
  'crate::x::...',
  'crate::x::..::up',
  'crate::x::dir',
  'crate::z',
  'crate::ünï::é',
  'deep.src',
  'deep/src',
  'deep::src',
  'dir.trailing',
  'dir/trailing',
  'dir::trailing',
  'dot.c',
  'dot/c',
  'dot::c',
  'gobby.x',
  'gobby/x',
  'gobby::x',
  'index',
  'index.mod.q',
  'index.test',
  'index/mod/q',
  'index::mod::q',
  'krate',
  'lib',
  'lib.src.z',
  'lib.x',
  'lib.z',
  'lib/src/z',
  'lib/x',
  'lib/z',
  'lib::src::z',
  'lib::x',
  'lib::z',
  'mysrc.y',
  'mysrc/y',
  'mysrc::y',
  'noext',
  'pkg',
  'pkg.item',
  'pkg/item',
  'pkg::item',
  'q',
  'src',
  'src.a.src.b',
  'src.gobby.x',
  'src.index',
  'src.lib.z',
  'src.z',
  'src/a/src/b',
  'src/gobby/x',
  'src/index',
  'src/lib/z',
  'src/z',
  'src::a::src::b',
  'src::gobby::x',
  'src::index',
  'src::lib::z',
  'src::z',
  'web',
  'x',
  'x....',
  'x....up',
  'x.dir',
  'x/...',
  'x/../up',
  'x/dir',
  'x::...',
  'x::..::up',
  'x::dir',
  'z',
  'ünï.é',
  'ünï/é',
  'ünï::é',
  '',
  '.',
  'src/',
  'gobby',
  'x.py',
  'pkg/item.py',
  'PKG.item',
  'self::pkg::item',
  '../pkg/item']) WITH ORDINALITY AS names(module, n);
INSERT INTO code_indexed_files (id, project_id, file_path, content_hash, language)
  SELECT md5(path)::uuid, '20000000-0000-0000-0000-000000000004', path, 'h1', 'python' FROM module_names;
INSERT INTO code_indexed_file_states (machine_id, project_id, file_path, content_hash)
  SELECT '10000000-0000-0000-0000-000000000001', '20000000-0000-0000-0000-000000000004', path, 'h1' FROM module_names;
INSERT INTO code_imports (project_id, source_file, content_hash, target_module)
  SELECT '20000000-0000-0000-0000-000000000004', path, 'h1', module FROM module_names;
INSERT INTO code_content_chunks
  (id, project_id, file_path, content_hash, chunk_index, line_start, line_end, content)
  SELECT md5(path)::uuid, '20000000-0000-0000-0000-000000000004', path, 'h1', 0, 1, 1, 'widget' FROM module_names;
"#;

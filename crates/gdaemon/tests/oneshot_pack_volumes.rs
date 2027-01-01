//! Docker volume members through the real one-shot commands. Docker is absent or a fixture
//! whose volumes are directories; the commands' own shell scripts run against those.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Output;

use anyhow::Context as _;

use super::{fixture_process, pack_fixture_home, python_archive_fixture};

const FALKORDB: &str = "fixture_falkordb";
const QDRANT: &str = "fixture_qdrant";
const FALKORDB_MEMBER: &str = "gobby/docker-volumes/gobby_falkordb_data.tar.gz";
const QDRANT_MEMBER: &str = "gobby/docker-volumes/gobby_qdrant_data.tar.gz";
/// Holds both trees of a swap inside its volume.
const RECOVERY: &str = ".gobby-volume-restore";

const ARCHIVE_FIXTURE: &str = r#"
import io
import sys
import tarfile

def add(archive, name, data):
    member = tarfile.TarInfo(name)
    member.size = len(data)
    archive.addfile(member, io.BytesIO(data))

nested = io.BytesIO()
with tarfile.open(fileobj=nested, mode="w:gz") as volume:
    add(volume, sys.argv[2], b"sample volume data\n")
with tarfile.open(sys.argv[1], "w:gz") as archive:
    add(archive, "gobby/config.yaml", b"{}\n")
    for role in ("falkordb", "qdrant"):
        add(archive, f"gobby/docker-volumes/gobby_{role}_data.tar.gz", nested.getvalue())
"#;

/// One archive whose qdrant payload is wrong in the way that the argument names.
const UNSAFE_FIXTURE: &str = r#"
import io
import sys
import tarfile

def add(archive, name, data, kind=tarfile.REGTYPE, link="", mode=0o644, pax=None):
    member = tarfile.TarInfo(name)
    member.type = kind
    member.linkname = link
    member.mode = mode
    member.pax_headers = pax or {}
    member.size = len(data)
    archive.addfile(member, io.BytesIO(data))

def volume(fault):
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w:gz") as archive:
        if fault != "empty":
            add(archive, "./data", b"sample\n")
        if fault == "duplicate":
            add(archive, "data", b"other\n")
        if fault == "symlink":
            add(archive, "./link", b"", tarfile.SYMTYPE, "/etc/hosts")
        if fault == "device":
            add(archive, "./null", b"", tarfile.CHRTYPE)
        if fault == "setuid":
            add(archive, "./tool", b"", mode=0o4755)
        if fault == "setgid":
            add(archive, "./shared", b"", tarfile.DIRTYPE, mode=0o2755)
        if fault == "xattr":
            add(archive, "./tool", b"", pax={"SCHILY.xattr.security.capability": "x"})
        if fault == "reserved":
            add(archive, "./.gobby-volume-restore/swap", b"")
    value = data.getvalue()
    return value[: len(value) // 2] if fault == "truncated" else value

fault = sys.argv[2]
with tarfile.open(sys.argv[1], "w:gz") as archive:
    add(archive, "gobby/config.yaml", b"{}\n")
    add(archive, "gobby/docker-volumes/gobby_falkordb_data.tar.gz", volume(""))
    name = "gobby_postgres_data" if fault == "unknown" else "gobby_qdrant_data"
    add(archive, f"gobby/docker-volumes/{name}.tar.gz", volume(fault))
    if fault == "compose":
        add(archive, "gobby/services/docker-compose.yml", b" \n" * 2**20)
"#;

/// A volume is a directory, a container is a file named by its ID. A run is refused unless
/// every container that mounts the volume is stopped.
const DOCKER: &str = r#"#!/bin/sh
PATH=/usr/bin:/bin
printf '%s\n' "$*" | /usr/bin/head -n 1 >> "$FIXTURE_ROOT/calls"
state() {
    if [ -f "$FIXTURE_ROOT/running/$1" ]; then
        printf '{"Running":true,"ExitCode":0}\n'
    else
        printf '{"Running":false,"ExitCode":0}\n'
    fi
}
containers() {
    for file in "$FIXTURE_ROOT/containers"/*; do
        [ -f "$file" ] || continue
        read -r service volume < "$file"
        [ "$volume" = "$1" ] && printf '%s\n' "${file##*/}"
    done
}
last() { for value do :; done; printf '%s' "$value"; }
# Somebody removes the volume and creates another one of that name.
replace() {
    /bin/mv "$FIXTURE_ROOT/volumes/$1" "$FIXTURE_ROOT/removed"
    /bin/rm -f "$FIXTURE_ROOT/labels/$1"
    /bin/mkdir "$FIXTURE_ROOT/volumes/$1"
    printf 'foreign\n' > "$FIXTURE_ROOT/volumes/$1/data"
}
case "$1" in
info) exit 0 ;;
image)
    [ -f "$FIXTURE_ROOT/image" ] || exit 1
    printf 'sha256:%064d\n' 7
    exit 0
    ;;
pull)
    [ "$2" = alpine ] || exit 60
    : > "$FIXTURE_ROOT/image"
    exit 0
    ;;
volume)
    name=$(last "$@")
    if [ "$2" = ls ]; then
        case "$name" in
        label=*) ;;
        *) exec /bin/ls "$FIXTURE_ROOT/volumes" ;;
        esac
        for file in "$FIXTURE_ROOT/labels"/*; do
            [ -f "$file" ] || continue
            [ "label=$(cat "$file")" = "$name" ] && printf '%s\n' "${file##*/}"
        done
        if [ -f "$FIXTURE_ROOT/unheld" ]; then
            # Docker removes no volume that a container refers to, a stopped one included.
            # Only the check of that volume counts: after its restore anybody may replace it.
            volume=$(cat "$FIXTURE_ROOT/unheld")
            if [ "label=$(cat "$FIXTURE_ROOT/labels/$volume" 2>/dev/null)" = "$name" ] &&
                ! cat "$FIXTURE_ROOT/created"/*/volume 2>/dev/null | grep -qx "$volume"; then
                rm "$FIXTURE_ROOT/unheld"
                replace "$volume"
            fi
        fi
        exit 0
    fi
    if [ "$2" = create ]; then
        if [ -f "$FIXTURE_ROOT/competes" ] && [ "$(cat "$FIXTURE_ROOT/competes")" = "$name" ]; then
            mkdir "$FIXTURE_ROOT/volumes/$name"
            printf 'foreign\n' > "$FIXTURE_ROOT/volumes/$name/data"
        fi
        # An existing volume is no error, and it keeps the labels that it has.
        if mkdir "$FIXTURE_ROOT/volumes/$name" 2>/dev/null && [ "$3" = --label ]; then
            printf '%s\n' "$4" > "$FIXTURE_ROOT/labels/$name"
        fi
    fi
    [ -d "$FIXTURE_ROOT/volumes/$name" ] || exit 1
    printf '%s\n' "$name"
    exit 0
    ;;
ps)
    name=$(last "$@")
    name=${name#volume=}
    for id in $(containers "$name"); do
        case " $* " in
        *' --all '*) printf '%s\n' "$id" ;;
        *) if [ -f "$FIXTURE_ROOT/running/$id" ]; then printf '%s\n' "$id"; fi ;;
        esac
    done
    exit 0
    ;;
stop)
    shift 3
    for id do rm -f "$FIXTURE_ROOT/running/$id"; done
    exit 0
    ;;
create)
    previous=''
    for arg do
        if [ "$previous" = --name ]; then name=$arg; fi
        previous=$arg
        case "$arg" in
        type=volume,src=*) volume=${arg#type=volume,src=}; volume=${volume%%,*} ;;
        esac
    done
    mkdir -p "$FIXTURE_ROOT/created/$name" "$FIXTURE_ROOT/volumes/$volume"
    printf '%s\n' "$volume" > "$FIXTURE_ROOT/created/$name/volume"
    : > "$FIXTURE_ROOT/helpers/$name"
    count=0
    for arg do
        count=$((count + 1))
        printf '%s' "$arg" > "$FIXTURE_ROOT/created/$name/$count"
    done
    printf '%s\n' "$name"
    exit 0
    ;;
start)
    if [ "$2" = --attach ]; then
        created="$FIXTURE_ROOT/created/$3"
        [ -d "$created" ] || exit 1
        rm "$FIXTURE_ROOT/helpers/$3"
        set --
        count=1
        while [ -f "$created/$count" ]; do
            # The substitution drops trailing newlines, which the scripts have.
            value=$(cat "$created/$count"; printf x)
            set -- "$@" "${value%x}"
            count=$((count + 1))
        done
        rm -r "$created"
    else
        [ ! -f "$FIXTURE_ROOT/start-fails" ] || exit 70
        : > "$FIXTURE_ROOT/running/$2"
        exit 0
    fi
    ;;
rm)
    [ ! -f "$FIXTURE_ROOT/rm-fails" ] || exit 1
    name=$(last "$@")
    rm -rf "$FIXTURE_ROOT/helpers/$name" "$FIXTURE_ROOT/created/$name"
    exit 0
    ;;
inspect | container)
    id=$(last "$@")
    if [ -f "$FIXTURE_ROOT/helpers/$id" ]; then
        printf '%s\n' "$id"
        exit 0
    fi
    if [ ! -f "$FIXTURE_ROOT/containers/$id" ]; then
        printf 'Error response from daemon: No such container: %s\n' "$id" >&2
        exit 1
    fi
    read -r service volume < "$FIXTURE_ROOT/containers/$id"
    case "$*" in
    *com.docker.compose.service*) printf '%s\n' "$service" ;;
    *) state "$id" ;;
    esac
    exit 0
    ;;
run) ;;
*) exit 60 ;;
esac

volume=''
bind=''
inside=''
name=''
previous=''
for arg do
    if [ "$previous" = --name ]; then name=$arg; fi
    previous=$arg
    case "$arg" in
    type=volume,src=*)
        volume=${arg#type=volume,src=}
        volume=${volume%%,*}
        inside=${arg#*,dst=}
        inside=${inside%%,*}
        ;;
    type=bind,src=*) bind=${arg#type=bind,src=}; bind=${bind%%,*} ;;
    esac
done
[ -n "$volume" ] || exit 61
printf 'mounts %s\n' "$volume" >> "$FIXTURE_ROOT/calls"
for id in $(containers "$volume"); do
    [ "$id" = intruder ] || [ ! -f "$FIXTURE_ROOT/running/$id" ] || exit 68
done
if [ -f "$FIXTURE_ROOT/run-fails" ] && [ "$(cat "$FIXTURE_ROOT/run-fails")" = "$volume" ]; then
    exit 17
fi
while [ "$1" != -c ]; do shift; done
script=$2
if [ -f "$FIXTURE_ROOT/client-lost" ] && [ "$(cat "$FIXTURE_ROOT/client-lost")" = "$volume" ]; then
    # The client ends during the swap, and its container stays behind.
    case "$script" in
    *'undo()'*)
        : > "$FIXTURE_ROOT/helpers/$name"
        exit 125
        ;;
    esac
fi
shift 3
count=$#
while [ "$count" -gt 0 ]; do
    case "$1" in
    "$inside"*) set -- "$@" "$FIXTURE_ROOT/volumes/$volume${1#"$inside"}" ;;
    /backup*) set -- "$@" "$bind${1#/backup}" ;;
    *) set -- "$@" "$1" ;;
    esac
    shift
    count=$((count - 1))
done
export COPYFILE_DISABLE=1 PATH="$FIXTURE_ROOT/tools:/usr/bin:/bin:/usr/sbin"
if [ -f "$FIXTURE_ROOT/extract-fails" ] && [ "$(cat "$FIXTURE_ROOT/extract-fails")" = "$volume" ]; then
    PATH="$FIXTURE_ROOT/broken:$PATH"
fi
if [ -f "$FIXTURE_ROOT/intrudes" ] && [ "$(cat "$FIXTURE_ROOT/intrudes")" = "$volume" ]; then
    /bin/rm "$FIXTURE_ROOT/intrudes"
    printf 'other/app %s\n' "$volume" > "$FIXTURE_ROOT/containers/intruder"
    : > "$FIXTURE_ROOT/running/intruder"
fi
if [ -f "$FIXTURE_ROOT/replaced" ] && [ "$(cat "$FIXTURE_ROOT/replaced")" = "$volume" ]; then
    /bin/rm "$FIXTURE_ROOT/replaced"
    /bin/sh -c "$script" fixture "$@"
    code=$?
    replace "$volume"
    exit "$code"
fi
exec /bin/sh -c "$script" fixture "$@"
"#;

/// The container has busybox's `stat -c`; macOS spells the same question differently.
const STAT: &str = r#"#!/bin/sh
/usr/bin/stat -c "$2" "$3" 2>/dev/null && exit 0
case "$2" in
%u:%g) exec /usr/bin/stat -f %u:%g "$3" ;;
%a) exec /usr/bin/stat -f %Lp "$3" ;;
esac
exit 64
"#;

/// macOS marks new files with an attribute, which its tar would store and a container's does not.
const TAR: &str = r#"#!/bin/sh
mode=$1
shift
exec /usr/bin/tar --no-xattrs --no-acls "-$mode" "$@"
"#;

/// Moves until the calls that `moves-fail` names by their first and last number.
const MV: &str = r#"#!/bin/sh
if [ -f "$FIXTURE_ROOT/moves-fail" ]; then
    read -r first last < "$FIXTURE_ROOT/moves-fail"
    printf 'move\n' >> "$FIXTURE_ROOT/moves"
    call=$(($(/usr/bin/wc -l < "$FIXTURE_ROOT/moves")))
    if [ "$call" -ge "$first" ] && [ "$call" -le "$last" ]; then exit 1; fi
fi
exec /bin/mv "$@"
"#;

/// Fails after it wrote a part of the data, as tar does on a full disk.
const BROKEN_TAR: &str = r#"#!/bin/sh
while [ "$1" != -C ]; do shift; done
printf 'partial\n' > "$2/partial"
exit 1
"#;

struct Machine {
    root: tempfile::TempDir,
    home: PathBuf,
    account: PathBuf,
}

impl Machine {
    /// An installation whose Compose file renames both volumes, with running services.
    fn new() -> anyhow::Result<Self> {
        let root = tempfile::tempdir()?;
        let (home, account) = pack_fixture_home(root.path(), None)?;
        let machine = Self {
            root,
            home,
            account,
        };
        machine.compose(&format!(
            "services:\n\
             \x20 falkordb: {{volumes: ['graph:/var/lib/falkordb/data']}}\n\
             \x20 qdrant: {{volumes: ['vectors:/qdrant/storage']}}\n\
             \x20 postgres: {{volumes: ['hub:/var/lib/postgresql']}}\n\
             volumes:\n\
             \x20 graph: {{name: {FALKORDB}}}\n\
             \x20 vectors: {{name: {QDRANT}}}\n\
             \x20 hub: {{name: fixture_postgres}}\n"
        ))?;
        let docker = machine.docker();
        for directory in [
            "volumes",
            "labels",
            "containers",
            "running",
            "helpers",
            "tools",
            "broken",
        ] {
            fs::create_dir_all(docker.join(directory))?;
        }
        for (path, script) in [
            ("docker", DOCKER),
            ("tools/stat", STAT),
            ("tools/tar", TAR),
            ("tools/mv", MV),
            ("broken/tar", BROKEN_TAR),
        ] {
            fs::write(docker.join(path), script)?;
            fs::set_permissions(docker.join(path), fs::Permissions::from_mode(0o700))?;
        }
        fs::write(docker.join("image"), [])?;
        for (id, service, volume) in [("a", "falkordb", FALKORDB), ("b", "qdrant", QDRANT)] {
            let id = id.repeat(64);
            fs::write(
                docker.join("containers").join(&id),
                format!("services/{service} {volume}\n"),
            )?;
            fs::write(docker.join("running").join(&id), [])?;
            let data = machine.volume(volume);
            fs::create_dir_all(data.join("nested/deeper"))?;
            fs::write(data.join("data"), format!("{service} data\n"))?;
            fs::write(data.join(".hidden"), b"hidden\n")?;
            fs::write(data.join("nested/deeper/leaf"), b"leaf\n")?;
        }
        Ok(machine)
    }

    fn docker(&self) -> PathBuf {
        self.root.path().join("docker-fixture")
    }

    fn volume(&self, name: &str) -> PathBuf {
        self.docker().join("volumes").join(name)
    }

    fn compose(&self, text: &str) -> anyhow::Result<()> {
        fs::create_dir_all(self.home.join("services"))?;
        fs::write(self.home.join("services/docker-compose.yml"), text)?;
        Ok(())
    }

    fn fault(&self, name: &str, volume: &str) -> anyhow::Result<()> {
        fs::write(self.docker().join(name), volume)?;
        Ok(())
    }

    fn run(&self, arguments: &[&str]) -> anyhow::Result<Output> {
        let arguments: Vec<_> = arguments.iter().map(|&argument| argument.into()).collect();
        Ok(
            fixture_process(&self.account, &self.home, self.root.path(), &arguments)?
                .env("PATH", self.docker())
                .env("FIXTURE_ROOT", self.docker())
                .env("GOBBY_TEST_ALLOW_DOCKER", "1")
                .output()?,
        )
    }

    fn pack(&self) -> anyhow::Result<(PathBuf, Output)> {
        let archive = self.root.path().join("out.tar.gz");
        let output = self.run(&["pack", path(&archive)?])?;
        Ok((archive, output))
    }

    fn unpack(&self, archive: &Path) -> anyhow::Result<Output> {
        self.run(&["unpack", path(archive)?, "--no-postgres", "--force"])
    }

    fn calls(&self) -> anyhow::Result<String> {
        Ok(fs::read_to_string(self.docker().join("calls"))?)
    }

    fn running(&self) -> anyhow::Result<usize> {
        Ok(fs::read_dir(self.docker().join("running"))?.count())
    }
}

fn path(path: &Path) -> anyhow::Result<&str> {
    path.to_str().context("a UTF-8 fixture path")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn tar(arguments: &[&str]) -> anyhow::Result<Vec<u8>> {
    let output = std::process::Command::new("tar").args(arguments).output()?;
    anyhow::ensure!(output.status.success(), "tar {arguments:?}: {output:?}");
    Ok(output.stdout)
}

type Tree = Vec<(PathBuf, Option<Vec<u8>>)>;

/// Every path below `root` with the content of its files.
fn tree(root: &Path) -> anyhow::Result<Tree> {
    let mut found = Vec::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            let name = path.strip_prefix(root)?.to_path_buf();
            if path.is_dir() {
                directories.push(path);
                found.push((name, None));
            } else {
                found.push((name, Some(fs::read(path)?)));
            }
        }
    }
    found.sort();
    Ok(found)
}

#[test]
fn unpack_checks_nested_volume_paths_before_restoring_files() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let account = root.path().join("operator");
    fs::create_dir_all(account.join(".gobby"))?;
    fs::write(account.join(".gobby/bootstrap.yaml"), b"{}\n")?;

    for (nested_name, expected_success) in [("../escape", false), ("./data", true)] {
        let home = tempfile::tempdir_in(root.path())?;
        fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700))?;
        let archive = home.path().join("input.tar.gz");
        python_archive_fixture(ARCHIVE_FIXTURE, &archive, nested_name)?;
        let arguments = [
            "unpack".to_owned(),
            archive.display().to_string(),
            "--no-postgres".to_owned(),
        ];
        let output = fixture_process(&account, home.path(), root.path(), &arguments)?.output()?;
        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(
            output.status.success(),
            expected_success,
            "{nested_name}: {stderr}"
        );
        assert_eq!(home.path().join("config.yaml").exists(), expected_success);
        if expected_success {
            assert!(stderr.contains("Docker not available"), "{stderr}");
        } else {
            assert!(stderr.contains("../escape"), "{stderr}");
        }
    }
    Ok(())
}

#[test]
fn volumes_travel_under_python_member_names_while_their_services_are_stopped() -> anyhow::Result<()>
{
    let machine = Machine::new()?;
    let preview = machine.run(&["pack", "--dry-run"])?;
    let shown = text(&preview);
    for volume in [FALKORDB, QDRANT] {
        assert!(
            shown.contains(&format!("docker-volumes/{volume}.tar.gz (size unknown)")),
            "{shown}"
        );
    }
    assert!(!machine.calls()?.contains("stop "), "a preview stopped");

    let before = [FALKORDB, QDRANT].map(|volume| tree(&machine.volume(volume)));
    let (archive, output) = machine.pack()?;
    assert!(output.status.success(), "{}", text(&output));
    let archive_name = path(&archive)?;
    let members = String::from_utf8(tar(&["-tzf", archive_name])?)?;
    for member in [FALKORDB_MEMBER, QDRANT_MEMBER] {
        assert!(members.lines().any(|name| name == member), "{members}");
    }
    let manifest: serde_json::Value =
        serde_json::from_slice(&tar(&["-xOzf", archive_name, "gobby/manifest.json"])?)?;
    assert_eq!(
        manifest["docker_volumes"],
        serde_json::json!(["gobby_falkordb_data", "gobby_qdrant_data"])
    );
    let packed = machine.calls()?;
    let order = ["stop ", "mounts ", "start aaaa"].map(|call| packed.find(call));
    assert!(order.is_sorted() && order[0].is_some(), "{packed}");
    assert_eq!(machine.running()?, 2);

    for volume in [FALKORDB, QDRANT] {
        let data = machine.volume(volume);
        fs::write(data.join("data"), b"changed\n")?;
        fs::write(data.join(".stale"), b"stale\n")?;
        fs::remove_dir_all(data.join("nested"))?;
        fs::write(data.join("nested"), b"now a file\n")?;
    }
    fs::remove_file(machine.docker().join("image"))?;
    let output = machine.unpack(&archive)?;
    assert!(output.status.success(), "{}", text(&output));
    for (volume, before) in [FALKORDB, QDRANT].into_iter().zip(before) {
        assert_eq!(tree(&machine.volume(volume))?, before?, "{volume}");
    }
    let restored = machine.calls()?;
    let restored = &restored[packed.len()..];
    let order = ["pull alpine", "stop ", "mounts ", "start aaaa"].map(|call| restored.find(call));
    assert!(order.is_sorted() && order[0].is_some(), "{restored}");
    assert_eq!(machine.running()?, 2);
    Ok(())
}

#[test]
fn a_failed_import_keeps_the_old_volume_and_the_rest_continues() -> anyhow::Result<()> {
    let machine = Machine::new()?;
    let (archive, output) = machine.pack()?;
    assert!(output.status.success(), "{}", text(&output));
    for volume in [FALKORDB, QDRANT] {
        fs::write(machine.volume(volume).join("data"), b"newer\n")?;
    }
    let newer = tree(&machine.volume(FALKORDB))?;
    machine.fault("extract-fails", FALKORDB)?;

    let output = machine.unpack(&archive)?;
    // The client keeps the daemon stopped on this code, because the restore is incomplete.
    assert_eq!(output.status.code(), Some(4), "{}", text(&output));
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains(&format!("Warning: Failed to import {FALKORDB}")),
        "{stderr}"
    );
    assert_eq!(tree(&machine.volume(FALKORDB))?, newer);
    assert_eq!(
        fs::read(machine.volume(QDRANT).join("data"))?,
        b"qdrant data\n"
    );
    assert_eq!(machine.running()?, 2);
    Ok(())
}

/// An archive with older data than the volumes, and the graph volume as it is now.
fn older_archive(machine: &Machine) -> anyhow::Result<(PathBuf, Tree)> {
    let (archive, output) = machine.pack()?;
    anyhow::ensure!(output.status.success(), "{}", text(&output));
    fs::write(machine.volume(FALKORDB).join("data"), b"newer\n")?;
    let newer = tree(&machine.volume(FALKORDB))?;
    Ok((archive, newer))
}

/// The volume has three entries, so the second move is of old data and the fifth of new data.
const MOVES: [u32; 2] = [2, 5];

#[test]
fn a_failed_move_puts_the_old_volume_back() -> anyhow::Result<()> {
    for call in MOVES {
        let machine = Machine::new()?;
        let (archive, newer) = older_archive(&machine)?;
        machine.fault("moves-fail", &format!("{call} {call}\n"))?;
        let output = machine.unpack(&archive)?;
        let shown = text(&output);
        assert_eq!(output.status.code(), Some(4), "move {call}: {shown}");
        assert!(
            shown.contains(&format!("Warning: Failed to import {FALKORDB}")),
            "move {call}: {shown}"
        );
        assert_eq!(tree(&machine.volume(FALKORDB))?, newer, "move {call}");
        assert_eq!(machine.running()?, 2, "move {call}");
    }
    Ok(())
}

#[test]
fn an_incomplete_swap_keeps_both_trees_and_its_service_down() -> anyhow::Result<()> {
    for call in MOVES {
        let machine = Machine::new()?;
        let older = tree(&machine.volume(FALKORDB))?;
        let (archive, newer) = older_archive(&machine)?;
        machine.fault("moves-fail", &format!("{call} 99\n"))?;
        let output = machine.unpack(&archive)?;
        let shown = text(&output);
        assert_eq!(output.status.code(), Some(4), "move {call}: {shown}");
        assert!(shown.contains(RECOVERY), "move {call}: {shown}");
        let graph = machine.docker().join("running").join("a".repeat(64));
        assert!(!graph.exists(), "move {call}: the service was started");
        assert_eq!(machine.running()?, 1, "move {call}");

        let interrupted = tree(&machine.volume(FALKORDB))?;
        // What lies in the volume itself completes the tree that was being moved.
        let recovery = machine.volume(FALKORDB).join(RECOVERY);
        let mut previous = tree(&recovery.join("old"))?;
        let mut imported = tree(&recovery.join("new"))?;
        let moving = if call == MOVES[0] {
            &mut previous
        } else {
            &mut imported
        };
        moving.extend(
            interrupted
                .iter()
                .filter(|(name, _)| !name.starts_with(RECOVERY))
                .cloned(),
        );
        moving.sort();
        assert_eq!(previous, newer, "move {call} lost previous data");
        assert_eq!(imported, older, "move {call} lost imported data");
        // Nobody repaired the volume, yet the service was started by hand.
        fs::remove_file(machine.docker().join("moves-fail"))?;
        fs::write(&graph, [])?;
        let output = machine.unpack(&archive)?;
        let shown = text(&output);
        assert_eq!(output.status.code(), Some(4), "move {call}: {shown}");
        assert!(shown.contains(RECOVERY), "move {call}: {shown}");
        assert_eq!(tree(&machine.volume(FALKORDB))?, interrupted, "move {call}");
        assert!(!graph.exists(), "move {call}: the service was started");
    }
    Ok(())
}

#[test]
fn a_lost_client_keeps_the_service_down_until_its_container_is_gone() -> anyhow::Result<()> {
    for removable in [false, true] {
        let machine = Machine::new()?;
        let (archive, newer) = older_archive(&machine)?;
        machine.fault("client-lost", FALKORDB)?;
        if !removable {
            machine.fault("rm-fails", "")?;
        }
        let output = machine.unpack(&archive)?;
        let shown = text(&output);
        assert_eq!(output.status.code(), Some(4), "{removable}: {shown}");
        let graph = machine.docker().join("running").join("a".repeat(64));
        assert_eq!(graph.exists(), removable, "{shown}");
        // Nothing judges or cleans the volume while the lost container may still move entries.
        let calls = machine.calls()?;
        let (_, after) = calls
            .split_once("rm -f gobby-volume-restore-")
            .with_context(|| format!("the container was left alone: {calls}"))?;
        let mounts = format!("mounts {FALKORDB}");
        let touched = after.lines().any(|call| call == mounts);
        assert_eq!(touched, removable, "{after}");
        if removable {
            assert_eq!(tree(&machine.volume(FALKORDB))?, newer);
        } else {
            assert!(shown.contains(RECOVERY), "{shown}");
        }
    }
    Ok(())
}

#[test]
fn a_container_that_mounts_the_volume_during_extraction_stops_the_swap() -> anyhow::Result<()> {
    let machine = Machine::new()?;
    let (archive, newer) = older_archive(&machine)?;
    machine.fault("intrudes", FALKORDB)?;
    let output = machine.unpack(&archive)?;
    let shown = text(&output);
    assert_eq!(output.status.code(), Some(4), "{shown}");
    assert!(
        shown.contains("a running container still mounts"),
        "{shown}"
    );
    assert_eq!(tree(&machine.volume(FALKORDB))?, newer);
    assert_eq!(machine.running()?, 3);
    Ok(())
}

#[test]
fn services_that_were_stopped_stay_stopped() -> anyhow::Result<()> {
    let machine = Machine::new()?;
    for id in ["a", "b"] {
        fs::remove_file(machine.docker().join("running").join(id.repeat(64)))?;
    }
    let before = tree(&machine.volume(FALKORDB))?;
    let (archive, _) = older_archive(&machine)?;
    let output = machine.unpack(&archive)?;
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(tree(&machine.volume(FALKORDB))?, before);
    assert_eq!(machine.running()?, 0);
    let calls = machine.calls()?;
    assert!(
        !calls
            .lines()
            .any(|call| ["start aaaa", "start bbbb", "stop "]
                .iter()
                .any(|service| call.starts_with(service))),
        "{calls}"
    );
    Ok(())
}

#[test]
fn a_failed_export_is_named_and_left_out_of_the_manifest() -> anyhow::Result<()> {
    let machine = Machine::new()?;
    machine.fault("run-fails", FALKORDB)?;
    let (archive, output) = machine.pack()?;
    assert!(output.status.success(), "{}", text(&output));
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains(&format!("Warning: Failed to export {FALKORDB}")),
        "{stderr}"
    );
    let archive = path(&archive)?;
    let members = String::from_utf8(tar(&["-tzf", archive])?)?;
    assert!(!members.contains(FALKORDB_MEMBER), "{members}");
    assert!(members.contains(QDRANT_MEMBER), "{members}");
    let manifest: serde_json::Value =
        serde_json::from_slice(&tar(&["-xOzf", archive, "gobby/manifest.json"])?)?;
    assert_eq!(
        manifest["docker_volumes"],
        serde_json::json!(["gobby_qdrant_data"])
    );
    assert_eq!(machine.running()?, 2);
    Ok(())
}

#[test]
fn a_volume_that_does_not_exist_is_not_packed() -> anyhow::Result<()> {
    let machine = Machine::new()?;
    fs::remove_dir_all(machine.volume(FALKORDB))?;
    let (archive, output) = machine.pack()?;
    assert!(output.status.success(), "{}", text(&output));
    let members = String::from_utf8(tar(&["-tzf", path(&archive)?])?)?;
    assert!(!members.contains(FALKORDB_MEMBER), "{members}");
    assert!(members.contains(QDRANT_MEMBER), "{members}");
    Ok(())
}

#[test]
fn a_failed_service_restart_fails_the_pack_after_the_archive_is_written() -> anyhow::Result<()> {
    let machine = Machine::new()?;
    machine.fault("start-fails", "")?;
    let (archive, output) = machine.pack()?;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(text(&output).contains("restart"), "{}", text(&output));
    let members = String::from_utf8(tar(&["-tzf", path(&archive)?])?)?;
    assert!(members.contains(QDRANT_MEMBER), "{members}");
    Ok(())
}

#[test]
fn unsafe_volume_payloads_are_refused_before_anything_changes() -> anyhow::Result<()> {
    let machine = Machine::new()?;
    let before = tree(&machine.volume(FALKORDB))?;
    for (fault, expected) in [
        ("duplicate", "more than once"),
        ("symlink", "linked or special member"),
        ("device", "linked or special member"),
        ("setuid", "setuid or setgid"),
        ("setgid", "setuid or setgid"),
        ("xattr", "extended attributes"),
        ("reserved", RECOVERY),
        ("empty", "0 members"),
        ("truncated", "gobby_qdrant_data"),
        ("unknown", "gobby_postgres_data"),
        ("compose", "too large"),
    ] {
        let archive = machine.root.path().join(format!("{fault}.tar.gz"));
        python_archive_fixture(UNSAFE_FIXTURE, &archive, fault)?;
        let output = machine.unpack(&archive)?;
        assert_eq!(output.status.code(), Some(1), "{fault}: {}", text(&output));
        assert!(
            text(&output).contains(expected),
            "{fault}: {}",
            text(&output)
        );
        assert!(!machine.home.join("config.yaml").exists(), "{fault}");
        assert!(!machine.docker().join("calls").exists(), "{fault}");
    }
    assert_eq!(tree(&machine.volume(FALKORDB))?, before);

    let archive = machine.root.path().join("unknown.tar.gz");
    let output = machine.run(&["unpack", path(&archive)?, "--no-postgres", "--no-docker"])?;
    assert!(output.status.success(), "{}", text(&output));
    assert!(machine.home.join("config.yaml").exists());
    assert_eq!(tree(&machine.volume(FALKORDB))?, before);
    Ok(())
}

#[test]
fn compose_volumes_that_are_not_two_own_named_volumes_are_refused() -> anyhow::Result<()> {
    let machine = Machine::new()?;
    let archive = machine.root.path().join("input.tar.gz");
    python_archive_fixture(ARCHIVE_FIXTURE, &archive, "./data")?;
    for (source, name) in [
        ("/var/lib/shared", FALKORDB),
        ("./data", FALKORDB),
        ("${GRAPH_VOLUME}", FALKORDB),
        ("missing", FALKORDB),
        ("graph", "${GRAPH_VOLUME}"),
        ("graph", "../escape"),
        ("graph", "fixture_postgres"),
        ("graph", QDRANT),
        ("hub", FALKORDB),
    ] {
        machine.compose(&format!(
            "services:\n\
             \x20 falkordb: {{volumes: ['{source}:/var/lib/falkordb/data']}}\n\
             \x20 qdrant: {{volumes: ['vectors:/qdrant/storage']}}\n\
             \x20 postgres: {{volumes: ['hub:/var/lib/postgresql']}}\n\
             volumes:\n\
             \x20 graph: {{name: '{name}'}}\n\
             \x20 vectors: {{name: {QDRANT}}}\n\
             \x20 hub: {{name: fixture_postgres}}\n"
        ))?;
        for output in [machine.unpack(&archive)?, machine.pack()?.1] {
            let shown = text(&output);
            assert_eq!(output.status.code(), Some(1), "{source} as {name}: {shown}");
            assert!(shown.contains("falkordb"), "{source} as {name}: {shown}");
        }
        assert!(!machine.home.join("config.yaml").exists());
        assert!(!machine.root.path().join("out.tar.gz").exists());
        assert!(!machine.docker().join("calls").exists(), "Docker was asked");
    }
    Ok(())
}

#[test]
fn an_archived_compose_file_names_only_new_or_own_volumes() -> anyhow::Result<()> {
    let machine = Machine::new()?;
    let before = tree(&machine.volume(FALKORDB))?;
    let (archive, newer) = older_archive(&machine)?;
    let compose = machine.home.join("services/docker-compose.yml");
    let archived = fs::read_to_string(&compose)?;
    let installed = archived.replace("fixture_", "installed_");
    machine.compose(&installed)?;

    // To this installation the archived names are volumes of somebody else.
    let output = machine.unpack(&archive)?;
    let shown = text(&output);
    assert_eq!(output.status.code(), Some(1), "{shown}");
    assert!(shown.contains(FALKORDB), "{shown}");
    assert_eq!(fs::read_to_string(&compose)?, installed);
    assert_eq!(tree(&machine.volume(FALKORDB))?, newer);
    assert_eq!(machine.running()?, 2);

    for volume in [FALKORDB, QDRANT] {
        fs::remove_dir_all(machine.volume(volume))?;
    }
    let output = machine.unpack(&archive)?;
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(fs::read_to_string(&compose)?, archived);
    assert_eq!(tree(&machine.volume(FALKORDB))?, before);
    assert!(!machine.volume("installed_falkordb").exists());
    Ok(())
}

/// Unpacks an archive whose volume names are new here, while somebody else wants the name of the
/// graph volume in the way that `fault` names.
fn contested_unpack(fault: &str) -> anyhow::Result<(Machine, Output)> {
    let machine = Machine::new()?;
    let (archive, _) = older_archive(&machine)?;
    let compose = machine.home.join("services/docker-compose.yml");
    let installed = fs::read_to_string(&compose)?.replace("fixture_", "installed_");
    machine.compose(&installed)?;
    for volume in [FALKORDB, QDRANT] {
        fs::remove_dir_all(machine.volume(volume))?;
    }
    fs::remove_file(machine.docker().join("calls"))?;
    machine.fault(fault, FALKORDB)?;
    let output = machine.unpack(&archive)?;
    Ok((machine, output))
}

/// The volume of somebody else stays as it is, and only `runs` containers ever used the name.
fn a_volume_of_somebody_else_is_left_alone(fault: &str, runs: usize) -> anyhow::Result<()> {
    let (machine, output) = contested_unpack(fault)?;
    let shown = text(&output);
    assert_eq!(output.status.code(), Some(4), "{shown}");
    assert!(
        shown.contains(&format!("Warning: Failed to import {FALKORDB}")),
        "{shown}"
    );
    assert_eq!(
        tree(&machine.volume(FALKORDB))?,
        [(PathBuf::from("data"), Some(b"foreign\n".to_vec()))]
    );
    let calls = machine.calls()?;
    let mounts = format!("mounts {FALKORDB}");
    let used = calls.lines().filter(|call| *call == mounts).count();
    assert_eq!(used, runs, "{calls}");
    let helpers = fs::read_dir(machine.docker().join("helpers"))?.count();
    assert_eq!(helpers, 0, "{calls}");
    assert_eq!(
        fs::read(machine.volume(QDRANT).join("data"))?,
        b"qdrant data\n"
    );
    assert_eq!(machine.running()?, 2);
    Ok(())
}

#[test]
fn a_volume_that_somebody_else_creates_first_is_left_alone() -> anyhow::Result<()> {
    a_volume_of_somebody_else_is_left_alone("competes", 0)
}

#[test]
fn a_volume_that_is_replaced_before_the_swap_is_left_alone() -> anyhow::Result<()> {
    a_volume_of_somebody_else_is_left_alone("replaced", 1)
}

#[test]
fn nobody_can_replace_a_volume_between_its_check_and_its_use() -> anyhow::Result<()> {
    let (machine, output) = contested_unpack("unheld")?;
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(
        fs::read(machine.volume(FALKORDB).join("data"))?,
        b"falkordb data\n"
    );
    let labels = "volume ls --quiet --filter label=";
    let calls = machine.calls()?;
    assert!(calls.contains(labels), "{calls}");
    Ok(())
}

#[test]
fn an_installed_compose_file_must_be_a_small_regular_file() -> anyhow::Result<()> {
    let machine = Machine::new()?;
    let compose = machine.home.join("services/docker-compose.yml");
    let valid = fs::read_to_string(&compose)?;
    let other = machine.root.path().join("other.yml");
    fs::write(&other, &valid)?;
    for linked in [false, true] {
        fs::remove_file(&compose)?;
        if linked {
            std::os::unix::fs::symlink(&other, &compose)?;
        } else {
            fs::write(&compose, format!("{valid}{}", "#\n".repeat(1 << 20)))?;
        }
        let (archive, output) = machine.pack()?;
        let shown = text(&output);
        assert_eq!(output.status.code(), Some(1), "linked {linked}: {shown}");
        assert!(
            shown.contains("docker-compose.yml"),
            "linked {linked}: {shown}"
        );
        assert!(!archive.exists(), "linked {linked}");
        assert!(!machine.docker().join("calls").exists(), "Docker was asked");
    }
    Ok(())
}

#[test]
fn a_new_machine_gets_the_default_volumes() -> anyhow::Result<()> {
    let machine = Machine::new()?;
    fs::remove_dir_all(machine.home.join("services"))?;
    let archive = machine.root.path().join("input.tar.gz");
    python_archive_fixture(ARCHIVE_FIXTURE, &archive, "./data")?;
    let output = machine.unpack(&archive)?;
    assert!(output.status.success(), "{}", text(&output));
    for volume in ["gobby_falkordb_data", "gobby_qdrant_data"] {
        assert_eq!(
            fs::read(machine.volume(volume).join("data"))?,
            b"sample volume data\n"
        );
    }
    assert!(!machine.calls()?.contains("stop "), "{}", machine.calls()?);
    Ok(())
}

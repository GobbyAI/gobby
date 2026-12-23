//! Windows stored-script publication and the authority retained by the ordinary caller.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind, Read, Write};
use std::path::Path;

use gobby_core::files_home::{Identity, WindowsCacheDir, WindowsCacheStage, cache_component};
use gobby_core::json;
use serde_json::Value;
use uuid::Uuid;

use super::{
    MaterializeError, PreparedPublication, PublishedScripts, SCRIPTS_DIR, SCRIPTS_PREFIX,
    ScriptSnapshot, prepare_publication,
};
use crate::script_cache::{
    self as cache, OWNER_FILE, PROVENANCE_FILE, SCRIPTS_NAMESPACE, ScriptsOwner,
};

pub(crate) struct PinnedPublishedScripts {
    pub(crate) published: PublishedScripts,
    destination: WindowsCacheDir,
    identity: Identity,
    scripts: WindowsCacheDir,
}

impl PinnedPublishedScripts {
    #[cfg(test)]
    pub(crate) fn replace_expected_identity(&mut self, identity: Identity) {
        self.identity = identity;
    }

    pub(crate) fn verify_path(&self) -> Result<(), MaterializeError> {
        if self.destination.root_identity() != self.identity {
            return Err(MaterializeError::UnsafePath(
                self.destination.path().display().to_string(),
            ));
        }
        self.scripts.verify_path()?;
        Ok(())
    }
}

pub(crate) fn publish_pinned(
    home: &Path,
    snapshot: &ScriptSnapshot<'_>,
) -> Result<PinnedPublishedScripts, MaterializeError> {
    validate_payload_paths(snapshot)?;
    let prepared = prepare_publication(snapshot)?;
    let image = generation_image(&prepared)?;
    let home = WindowsCacheDir::hold_home(home)?;
    let namespace = home
        .open_or_create_child(OsStr::new("cache"))?
        .open_or_create_child(OsStr::new(SCRIPTS_NAMESPACE))?;
    let name = OsStr::new(snapshot.skill_id);
    loop {
        if let Some(root) = open_existing(&namespace, name)? {
            let _lock = cache::windows::lock_root_in(&namespace, snapshot.skill_id)?;
            validate_owner(&root, snapshot)?;
            let generation = publish_generation(&namespace, &root, &prepared, &image)?;
            return finish(&root, generation.clone(), generation, &prepared);
        }
        let _lock = cache::windows::lock_namespace_in(&namespace)?;
        if open_existing(&namespace, name)?.is_some() {
            continue;
        }
        let mut stage = begin_stage(&namespace, "root")?;
        let owner_path = [OsString::from(OWNER_FILE)];
        let owner = cache::json_line(
            &cache::scripts_owner_value(&ScriptsOwner {
                skill_id: snapshot.skill_id.to_owned(),
                skill_name: snapshot.skill_name.to_owned(),
                source_origin: snapshot.source_type.map(str::to_owned),
            }),
            cache::SORTED,
        )?;
        write_stage_file(&mut stage, &owner_path, owner.as_bytes())?;
        let prefix = [OsString::from(&prepared.digest)];
        stage.create_child(&prefix)?;
        image.write(&mut stage, &prefix)?;
        let names: BTreeSet<_> = stage.names(&[])?.into_iter().collect();
        if names != BTreeSet::from([owner_path[0].clone(), prefix[0].clone()])
            || read_bytes(stage.open_file(&owner_path)?)? != owner.as_bytes()
        {
            return Err(MaterializeError::Io(ErrorKind::InvalidData));
        }
        let root = match stage.publish_into(name) {
            Ok(root) => {
                validate_owner(&root, snapshot)?;
                root
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                let root = namespace.open_child(name)?;
                validate_owner(&root, snapshot)?;
                validate_generation(&root.open_child(OsStr::new(&prepared.digest))?, &image)?;
                namespace.sync()?;
                root.sync()?;
                root
            }
            Err(error) => return Err(error.into()),
        };
        let generation = root.open_child(OsStr::new(&prepared.digest))?;
        validate_generation(&generation, &image)?;
        return finish(&root, root.clone(), generation, &prepared);
    }
}

fn validate_payload_paths(snapshot: &ScriptSnapshot<'_>) -> Result<(), MaterializeError> {
    let unsafe_path = |path: &str| MaterializeError::UnsafePath(path.to_owned());
    cache_component(OsStr::new(snapshot.skill_id)).map_err(|_| unsafe_path(snapshot.skill_id))?;
    cache_component(OsStr::new(&format!(
        ".{}.gobby-root.lock",
        snapshot.skill_id
    )))
    .map_err(|_| unsafe_path(snapshot.skill_id))?;
    for file in snapshot.files {
        let relative = file
            .path
            .strip_prefix(SCRIPTS_PREFIX)
            .ok_or_else(|| unsafe_path(file.path))?;
        for part in relative.split('/') {
            cache_component(OsStr::new(part)).map_err(|_| unsafe_path(file.path))?;
        }
    }
    Ok(())
}

fn publish_generation(
    namespace: &WindowsCacheDir,
    root: &WindowsCacheDir,
    prepared: &PreparedPublication<'_>,
    image: &GenerationImage<'_>,
) -> Result<WindowsCacheDir, MaterializeError> {
    let name = OsStr::new(&prepared.digest);
    if let Some(existing) = open_existing(root, name)? {
        validate_generation(&existing, image)?;
        namespace.sync()?;
        root.sync()?;
        return Ok(existing);
    }
    // A previous root rename can survive a failed namespace flush. Prove the
    // root entry durable before appending any different generation beneath it.
    namespace.sync()?;
    let mut stage = begin_stage(root, "generation")?;
    image.write(&mut stage, &[])?;
    publish_generation_stage(root, name, image, stage)
}

fn publish_generation_stage(
    root: &WindowsCacheDir,
    name: &OsStr,
    image: &GenerationImage<'_>,
    stage: WindowsCacheStage,
) -> Result<WindowsCacheDir, MaterializeError> {
    match stage.publish_into(name) {
        Ok(generation) => Ok(generation),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let winner = root.open_child(name)?;
            validate_generation(&winner, image)?;
            root.sync()?;
            Ok(winner)
        }
        Err(error) => Err(error.into()),
    }
}

fn finish(
    root: &WindowsCacheDir,
    destination: WindowsCacheDir,
    generation: WindowsCacheDir,
    prepared: &PreparedPublication<'_>,
) -> Result<PinnedPublishedScripts, MaterializeError> {
    let scripts = generation.open_child(OsStr::new(SCRIPTS_DIR))?;
    let pinned = PinnedPublishedScripts {
        published: PublishedScripts {
            scripts_dir: scripts.path().to_path_buf(),
            root: root.path().to_path_buf(),
            generation: generation.path().to_path_buf(),
            files_written: prepared.payloads.len(),
            node_floor: prepared.runtime.node_floor.clone(),
            runtime_warning: prepared.runtime.warning.clone(),
            warnings: Vec::new(),
        },
        identity: destination.root_identity(),
        destination,
        scripts,
    };
    pinned.verify_path()?;
    Ok(pinned)
}

fn open_existing(parent: &WindowsCacheDir, name: &OsStr) -> io::Result<Option<WindowsCacheDir>> {
    match parent.open_child(name) {
        Ok(child) => Ok(Some(child)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn validate_owner(
    root: &WindowsCacheDir,
    snapshot: &ScriptSnapshot<'_>,
) -> Result<(), MaterializeError> {
    let file = match root.open_file(OsStr::new(OWNER_FILE)) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Err(MaterializeError::Unowned(root.path().to_path_buf()));
        }
        Err(error) => return Err(error.into()),
    };
    let record = read_bytes(file)?;
    if cache::parse_scripts_owner(&record).is_some_and(|owner| {
        owner.skill_id == snapshot.skill_id && owner.skill_name == snapshot.skill_name
    }) {
        return Ok(());
    }
    Err(MaterializeError::Unowned(root.path().to_path_buf()))
}

fn read_bytes(mut file: std::fs::File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn begin_stage(parent: &WindowsCacheDir, kind: &str) -> io::Result<WindowsCacheStage> {
    let name = cache::stage_name(kind, &Uuid::new_v4().simple().to_string())?;
    parent.begin_stage(OsStr::new(&name))
}

fn write_stage_file(
    stage: &mut WindowsCacheStage,
    path: &[OsString],
    bytes: &[u8],
) -> io::Result<()> {
    let mut file = stage.create_file(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

struct GenerationImage<'a> {
    directories: BTreeMap<Vec<OsString>, BTreeSet<OsString>>,
    files: BTreeMap<Vec<OsString>, Cow<'a, [u8]>>,
}

fn generation_image<'a>(
    prepared: &'a PreparedPublication<'_>,
) -> Result<GenerationImage<'a>, MaterializeError> {
    let mut image = GenerationImage {
        directories: BTreeMap::from([
            (
                Vec::new(),
                BTreeSet::from([SCRIPTS_DIR.into(), PROVENANCE_FILE.into()]),
            ),
            (vec![SCRIPTS_DIR.into()], BTreeSet::new()),
        ]),
        files: BTreeMap::from([(
            vec![PROVENANCE_FILE.into()],
            Cow::Owned(cache::json_line(&prepared.provenance, json::CANONICAL)?.into_bytes()),
        )]),
    };
    for payload in &prepared.payloads {
        let mut path = vec![SCRIPTS_DIR.into()];
        for part in &payload.relative {
            image
                .directories
                .entry(path.clone())
                .or_default()
                .insert((*part).into());
            path.push((*part).into());
        }
        if image
            .files
            .insert(path, Cow::Borrowed(payload.content.as_bytes()))
            .is_some()
        {
            return Err(MaterializeError::UnsafePath(payload.path.to_owned()));
        }
    }
    if let Some(conflict) = image
        .directories
        .keys()
        .find(|path| image.files.contains_key(*path))
    {
        return Err(MaterializeError::UnsafePath(
            conflict
                .iter()
                .collect::<std::path::PathBuf>()
                .display()
                .to_string(),
        ));
    }
    Ok(image)
}

impl GenerationImage<'_> {
    fn write(&self, stage: &mut WindowsCacheStage, prefix: &[OsString]) -> io::Result<()> {
        for directory in self.directories.keys().filter(|path| !path.is_empty()) {
            stage.create_child(&[prefix, directory].concat())?;
        }
        for (path, bytes) in &self.files {
            write_stage_file(stage, &[prefix, path].concat(), bytes)?;
        }
        for (directory, names) in &self.directories {
            let actual: BTreeSet<_> = stage
                .names(&[prefix, directory].concat())?
                .into_iter()
                .collect();
            if &actual != names {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "Windows cache stage entries changed",
                ));
            }
        }
        for (path, bytes) in &self.files {
            if read_bytes(stage.open_file(&[prefix, path].concat())?)? != bytes.as_ref() {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "Windows cache stage content changed",
                ));
            }
        }
        Ok(())
    }
}

fn validate_generation(
    generation: &WindowsCacheDir,
    image: &GenerationImage<'_>,
) -> Result<(), MaterializeError> {
    let cache_error = || MaterializeError::Io(ErrorKind::InvalidData);
    let mut admitted = BTreeMap::from([(Vec::new(), generation.clone())]);
    for (directory, names) in &image.directories {
        let dir = admitted.get(directory).ok_or_else(cache_error)?;
        let actual: BTreeSet<_> = dir.names()?.into_iter().collect();
        if &actual != names {
            return Err(cache_error());
        }
        let dir = dir.clone();
        for name in names {
            let mut entry = directory.clone();
            entry.push(name.clone());
            if let Some(bytes) = image.files.get(&entry) {
                let actual = read_bytes(dir.open_file(name)?)?;
                let exact = if directory.is_empty() && name == OsStr::new(PROVENANCE_FILE) {
                    let expected =
                        serde_json::from_slice::<Value>(bytes).map_err(|_| cache_error())?;
                    serde_json::from_slice::<Value>(&actual).ok().as_ref() == Some(&expected)
                } else {
                    actual == bytes.as_ref()
                };
                if !exact {
                    return Err(cache_error());
                }
            } else {
                admitted.insert(entry, dir.open_child(name)?);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn windows_generation_collision_uses_independent_winner() -> anyhow::Result<()> {
    struct Home(std::path::PathBuf);

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let path = std::env::temp_dir().join(format!("gobby-windows-collision-{}", Uuid::new_v4()));
    std::fs::create_dir(&path)?;
    let home = Home(path);
    let mut snapshot = ScriptSnapshot {
        skill_id: "collision-test",
        skill_name: "collision-test",
        source_type: None,
        external: false,
        body: "# Collision",
        files: &[],
        metadata: None,
    };
    let initial = publish_pinned(&home.0, &snapshot)?;
    let root = &initial.destination;
    let files = [crate::scanner::ScanFile {
        path: "scripts/report.py",
        content: "print('winner')\n",
    }];
    snapshot.files = &files;
    let prepared = prepare_publication(&snapshot)?;
    let image = generation_image(&prepared)?;
    let name = OsStr::new(&prepared.digest);
    assert!(open_existing(root, name)?.is_none());

    let mut stage = begin_stage(root, "generation")?;
    image.write(&mut stage, &[])?;
    let independent = publish_pinned(&home.0, &snapshot)?;
    let accepted = publish_generation_stage(root, name, &image, stage)?;
    assert_eq!(accepted.root_identity(), independent.identity);
    assert_eq!(accepted.path(), independent.published.generation());
    Ok(())
}

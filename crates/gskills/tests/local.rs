use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::Result;
use gobby_skills::local::{EffectTarget, LocalEffectError, LocalRoot};
use uuid::Uuid;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> io::Result<Self> {
        let root = std::env::temp_dir().join(format!("gobby-skills-local-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        Ok(Self(root))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn effects_fail_closed_for_foreign_scope_or_unavailable_node() -> Result<()> {
    let fixture = Fixture::new()?;
    let missing_checkout = fixture.path().join("foreign-checkout");
    let fallback = fixture.path().join("hub-fallback");
    fs::create_dir(&fallback)?;
    let sentinel = fallback.join("sentinel.md");
    fs::write(&sentinel, "fallback intact")?;

    let caller = Uuid::new_v4();
    let foreign = LocalRoot::open(
        caller,
        Uuid::new_v4(),
        EffectTarget::Standalone,
        &missing_checkout,
    );
    let unavailable = LocalRoot::open(caller, caller, EffectTarget::UnavailableNode, &fallback);

    assert!(!missing_checkout.exists());
    assert_eq!(fs::read_to_string(sentinel)?, "fallback intact");
    assert_eq!(fs::read_dir(fallback)?.count(), 1);
    assert_eq!(
        (foreign.err(), unavailable.err()),
        (
            Some(LocalEffectError::ForeignProject),
            Some(LocalEffectError::NodeUnavailable),
        )
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn confined_file_effect_rejects_escape_and_link_swap() -> Result<()> {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new()?;
    let checkout = fixture.path().join("checkout");
    let selected_dir = checkout.join("selected");
    let original_dir = checkout.join("original");
    let alternate_dir = checkout.join("alternate");
    fs::create_dir_all(&selected_dir)?;
    fs::create_dir(&alternate_dir)?;
    fs::write(selected_dir.join("entry.md"), "original")?;
    fs::write(alternate_dir.join("entry.md"), "alternate")?;
    let outside = fixture.path().join("outside.md");
    fs::write(&outside, "external")?;
    symlink(&outside, checkout.join("external-link.md"))?;

    let project = Uuid::new_v4();
    let root = LocalRoot::open(project, project, EffectTarget::NodeLocal, &checkout)?;
    let traversal = root.select_file(Path::new("../outside.md"));
    let symlink_escape = root.select_file(Path::new("external-link.md"));
    let selected = root.select_file(Path::new("selected/entry.md"))?;
    let before_swap = root.read(&selected)?;

    fs::rename(&selected_dir, &original_dir)?;
    symlink(&alternate_dir, &selected_dir)?;
    let swapped_read = root.read(&selected);
    let swapped_write = root.write(&selected, b"should never be written");

    assert_eq!(fs::read_to_string(&outside)?, "external");
    assert_eq!(
        fs::read_to_string(original_dir.join("entry.md"))?,
        "original"
    );
    assert_eq!(
        fs::read_to_string(alternate_dir.join("entry.md"))?,
        "alternate"
    );
    assert_eq!(
        (
            traversal.err(),
            symlink_escape.err(),
            swapped_read.err(),
            swapped_write.err()
        ),
        (
            Some(LocalEffectError::UnsafePath),
            Some(LocalEffectError::UnsafePath),
            Some(LocalEffectError::IdentityChanged),
            Some(LocalEffectError::IdentityChanged),
        )
    );
    assert_eq!(before_swap, b"original");
    Ok(())
}

#[cfg(unix)]
#[test]
fn checkout_link_is_refused_and_write_replaces_whole_file() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let fixture = Fixture::new()?;
    let checkout = fixture.path().join("checkout");
    fs::create_dir(&checkout)?;
    let entry = checkout.join("entry.md");
    fs::write(&entry, "before")?;
    fs::set_permissions(&entry, fs::Permissions::from_mode(0o640))?;
    let linked = fixture.path().join("linked-checkout");
    symlink(&checkout, &linked)?;

    let project = Uuid::new_v4();
    let through_link = [linked.clone(), linked.join(""), linked.join(".")]
        .map(|path| LocalRoot::open(project, project, EffectTarget::Standalone, &path).err());
    let root = LocalRoot::open(project, project, EffectTarget::Standalone, &checkout)?;
    let selected = root.select_file(Path::new("entry.md"))?;
    root.write(&selected, b"after")?;
    let spent = root.read(&selected);
    let reselected = root.select_file(Path::new("entry.md"))?;

    assert_eq!(
        through_link,
        [const { Some(LocalEffectError::UnsafePath) }; 3]
    );
    assert_eq!(root.read(&reselected)?, b"after");
    assert_eq!(spent.err(), Some(LocalEffectError::IdentityChanged));
    assert_eq!(fs::metadata(&entry)?.permissions().mode() & 0o7777, 0o640);
    assert_eq!(fs::read_dir(&checkout)?.count(), 1);
    Ok(())
}

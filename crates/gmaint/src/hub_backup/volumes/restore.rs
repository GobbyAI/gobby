//! Replaces the content of a Docker volume, or leaves it as it was.
//!
//! The archive is extracted into a private folder inside the volume first. A second container
//! then exchanges both trees by renames under a mark that it wrote to the disk before.

use std::ffi::OsString;
use std::io;
use std::path::Path;

use gobby_core::child::{CancelSignal, ProviderEnvironment};

use super::{
    ARCHIVE_LIMIT, CONTROL_LIMIT, Capture, Held, RUN_LABEL, ServiceControl, VolumeServices,
    docker_error, interrupted, invalid, mount_source, validate_inputs, volume_archive_error,
};
use crate::services::docker_guard::{Docker, Output};

/// The folder that every restore uses, so that a leftover one is always found.
pub(crate) const RECOVERY: &str = ".gobby-volume-restore";

/// An unfinished exchange, which only the operator can resolve.
const INCOMPLETE: i32 = 74;
/// A folder without an exchange in it: the volume itself is complete.
const LEFTOVER: i32 = 73;
/// The new data is in place, but the old data could not be removed.
const NOT_REMOVED: i32 = 75;

/// Arguments of the scripts: the volume, the ID of this restore, and for the first one the
/// archive. Each script ends with a code of its own.
const EXTRACT: &str = r#"
r=$1/.gobby-volume-restore
if [ -e "$r/swap" ]; then exit 74; fi
if [ -e "$r" ] || [ -L "$r" ]; then exit 73; fi
mkdir -m 700 "$r" && mkdir "$r/stage-$2" "$r/new" "$r/old" || exit 1
chown "$(stat -c %u:%g "$1")" "$r/new" && chmod "$(stat -c %a "$1")" "$r/new" || exit 1
tar xzf "$3" -C "$r/new" || exit 1
"#;

/// Every move is a rename inside one filesystem. `sync` separates the mark from the moves on
/// both sides, so that a volume without the mark is complete after a power loss too.
const SWAP: &str = r#"
t=$1 r=$1/.gobby-volume-restore phase=old
[ -e "$r/stage-$2" ] && [ ! -e "$r/swap" ] || exit 1
owner=$(stat -c %u:%g "$t") && mode=$(stat -c %a "$t") || exit 1
move() {
    for entry in "$1"/* "$1"/.[!.]* "$1"/..?*; do
        [ "$entry" != "$r" ] || continue
        [ -e "$entry" ] || [ -L "$entry" ] || continue
        mv "$entry" "$2/" || return 1
    done
}
undo() {
    if [ "$phase" = new ]; then move "$t" "$r/new" || exit 74; fi
    move "$r/old" "$t" && chown "$owner" "$t" && chmod "$mode" "$t" || exit 74
    sync && rm "$r/swap" && sync || exit 74
    exit 1
}
trap '' HUP INT TERM
sync && : > "$r/swap" && sync || exit 1
move "$t" "$r/old" || undo
phase=new
move "$r/new" "$t" || undo
chown "$(stat -c %u:%g "$r/new")" "$t" && chmod "$(stat -c %a "$r/new")" "$t" || undo
sync && rm "$r/swap" && sync || exit 74
rm -rf "$r" || exit 75
"#;

/// Removes what this restore extracted. It never touches an exchange.
const DISCARD: &str = r#"
r=$1/.gobby-volume-restore
if [ -e "$r/swap" ]; then exit 74; fi
[ -e "$r/stage-$2" ] || exit 0
rm -rf "$r" || exit 1
"#;

impl Held {
    fn hold(&self, containers: &[&str]) {
        self.ids()
            .extend(containers.iter().map(|id| (*id).to_owned()));
    }

    fn release(&self, containers: &[&str]) {
        self.ids().retain(|id| !containers.contains(&id.as_str()));
    }
}

/// Restores volumes inside one cold window.
pub(crate) struct VolumeRestore<'a> {
    pub docker: &'a Docker,
    pub environment: &'a ProviderEnvironment,
    /// Holds the archives, readable by the operator only.
    pub staging: &'a Path,
    pub image: &'a str,
    pub cancel: &'a CancelSignal,
    pub held: &'a Held,
}

/// The volume of one restore.
struct Target<'a> {
    volume: &'a str,
    id: String,
    /// The label of a volume that this restore itself must have created.
    label: Option<String>,
}

impl VolumeRestore<'_> {
    /// Replaces the content of `volume` with the staged archive `file`. Its containers stay
    /// held unless the volume is known to be complete, with its old or its new content.
    /// With `new`, a volume that this restore did not create is left alone.
    pub(crate) async fn volume(
        &self,
        volume: &str,
        new: bool,
        file: &str,
        services: &VolumeServices<'_>,
    ) -> io::Result<()> {
        validate_inputs(&[volume], self.image)?;
        if self.cancel.is_cancelled() {
            return Err(interrupted());
        }
        self.held.hold(services.containers);
        let id = uuid::Uuid::new_v4().to_string();
        let label = new.then(|| format!("{RUN_LABEL}={id}"));
        let target = Target { volume, id, label };
        let failure = match self.exchange(&target, file, services).await {
            Ok(0) => {
                self.held.release(services.containers);
                return Ok(());
            }
            Ok(NOT_REMOVED) => {
                self.held.release(services.containers);
                return Err(io::Error::other(format!(
                    "the new data is in place, but the previous data could not be removed. \
                     Remove the folder {RECOVERY} inside the volume {volume}"
                )));
            }
            Ok(LEFTOVER) => {
                self.held.release(services.containers);
                return Err(io::Error::other(format!(
                    "an earlier import left the folder {RECOVERY} inside the volume {volume}. \
                     The volume is unchanged. Check and remove that folder, then try again"
                )));
            }
            Ok(INCOMPLETE) => return Err(incomplete(volume, None)),
            Ok(code) => io::Error::other(format!("the data could not be exchanged (exit {code})")),
            Err(Failure::MayRun(error)) => return Err(incomplete(volume, Some(&error))),
            Err(Failure::NotOurs) => {
                self.held.release(services.containers);
                return Err(not_ours(volume));
            }
            Err(Failure::Ended(error)) => error,
        };
        // The scripts tell a complete volume from an unfinished exchange, whatever cut them off.
        let fresh = CancelSignal::new();
        match self.script(&target, DISCARD, None, &fresh).await {
            Ok(output) if output.code == 0 => {
                self.held.release(services.containers);
                Err(failure)
            }
            Err(Failure::NotOurs) => {
                self.held.release(services.containers);
                Err(not_ours(volume))
            }
            _ => Err(incomplete(volume, Some(&failure))),
        }
    }

    async fn exchange(
        &self,
        target: &Target<'_>,
        file: &str,
        services: &VolumeServices<'_>,
    ) -> Result<i32, Failure> {
        let capture = self.capture();
        let mut create = vec!["volume", "create"];
        if let Some(label) = &target.label {
            create.extend(["--label", label]);
        }
        create.push(target.volume);
        let create = create.into_iter().map(OsString::from).collect();
        let created = capture
            .run(create, CONTROL_LIMIT, self.cancel)
            .await
            .map_err(docker_error)?;
        if created.code != 0 {
            return Err(io::Error::other("the Docker volume could not be created").into());
        }
        let extracted = self
            .script(target, EXTRACT, Some(file), self.cancel)
            .await?;
        match extracted.code {
            0 => {}
            code @ (LEFTOVER | INCOMPLETE) => return Ok(code),
            _ => return Err(volume_archive_error(&extracted).into()),
        }
        // The extraction can take long enough for another container to start.
        let control = ServiceControl {
            docker: self.docker,
            environment: self.environment,
            home: services.home,
            limits: services.limits,
        };
        control.unmounted(target.volume, self.cancel).await?;
        if self.cancel.is_cancelled() {
            return Err(interrupted().into());
        }
        // An interrupt from here on would only leave the exchange half done.
        let swapped = self
            .script(target, SWAP, None, &CancelSignal::new())
            .await?;
        Ok(swapped.code)
    }

    /// `volume create` succeeds for an existing volume too, which keeps the labels that it has.
    async fn confirm(&self, target: &Target<'_>, cancel: &CancelSignal) -> Result<(), Failure> {
        let Some(label) = &target.label else {
            return Ok(());
        };
        let filter = format!("label={label}");
        let list = ["volume", "ls", "--quiet", "--filter", &filter]
            .map(OsString::from)
            .to_vec();
        let listed = self
            .capture()
            .run(list, CONTROL_LIMIT, cancel)
            .await
            .map_err(docker_error)?;
        if listed.code != 0 || listed.stdout_cut {
            return Err(io::Error::other("the Docker volumes could not be listed").into());
        }
        let names = String::from_utf8_lossy(&listed.stdout);
        if names.lines().any(|name| name.trim() == target.volume) {
            Ok(())
        } else {
            Err(Failure::NotOurs)
        }
    }

    /// Runs one script in a container of its own, and returns only when that container is gone.
    async fn script(
        &self,
        target: &Target<'_>,
        script: &str,
        archive: Option<&str>,
        cancel: &CancelSignal,
    ) -> Result<Output, Failure> {
        let name = format!("gobby-volume-restore-{}", uuid::Uuid::new_v4());
        let label = format!("{RUN_LABEL}={name}");
        let mount = format!(
            "type=volume,src={},dst=/target,volume-nocopy",
            target.volume
        );
        let mut args = vec![
            "create",
            "--rm",
            "--name",
            &name,
            "--label",
            &label,
            "--pull",
            "never",
            "--network",
            "none",
            "--cap-drop",
            "ALL",
            // The archive keeps the owners and modes of the services that wrote it.
            "--cap-add",
            "CHOWN",
            "--cap-add",
            "FOWNER",
            // On Linux the staging folder belongs to the operator with mode 0700, and the
            // folders of a volume can belong to the user of its service.
            "--cap-add",
            "DAC_OVERRIDE",
            "--security-opt",
            "no-new-privileges",
            "--read-only",
            "--mount",
            &mount,
        ];
        let paths = archive
            .map(|file| {
                if !file.bytes().all(|byte| byte.is_ascii_graphic()) || file.contains('/') {
                    return Err(invalid("invalid volume archive name"));
                }
                let stage = mount_source(self.staging)?;
                io::Result::Ok((
                    format!("type=bind,src={stage},dst=/backup,readonly"),
                    format!("/backup/{file}"),
                ))
            })
            .transpose()?;
        if let Some((source, _)) = &paths {
            args.extend(["--mount", source]);
        }
        args.extend(["--entrypoint", "/bin/sh", self.image, "-c", script]);
        args.extend(["volume-restore", "/target", &target.id]);
        if let Some((_, path)) = &paths {
            args.push(path);
        }
        let create = args.into_iter().map(OsString::from).collect();
        let run = self.run(target, &name, create, cancel).await;
        // The end of the client proves nothing about its container, which can still move entries.
        self.capture()
            .remove_owned_container(&name)
            .await
            .map_err(Failure::MayRun)?;
        match run {
            Ok(output) if output.code != 0 && cancel.is_cancelled() => Err(interrupted().into()),
            run => run,
        }
    }

    /// Docker removes no volume that a container refers to, a stopped one included. So the
    /// container is created first, and it starts only on the volume that was checked.
    async fn run(
        &self,
        target: &Target<'_>,
        name: &str,
        create: Vec<OsString>,
        cancel: &CancelSignal,
    ) -> Result<Output, Failure> {
        let capture = self.capture();
        let created = capture
            .run(create, CONTROL_LIMIT, cancel)
            .await
            .map_err(docker_error)?;
        if created.code != 0 {
            return Err(io::Error::other("the restore container could not be created").into());
        }
        self.confirm(target, cancel).await?;
        let start = ["start", "--attach", name].map(OsString::from).to_vec();
        let output = capture.run(start, ARCHIVE_LIMIT, cancel).await;
        Ok(output.map_err(docker_error)?)
    }

    fn capture(&self) -> Capture<'_> {
        Capture {
            docker: self.docker,
            environment: self.environment,
            root: self.staging,
            image: self.image,
            cancel: self.cancel,
        }
    }
}

/// Why a step has no exit code of its own.
enum Failure {
    /// The container of the step may still run, so nobody can judge the volume yet.
    MayRun(io::Error),
    /// The volume of that name is not the one that this restore created.
    NotOurs,
    Ended(io::Error),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Ended(error)
    }
}

fn not_ours(volume: &str) -> io::Error {
    io::Error::other(format!(
        "another program created, replaced or removed the Docker volume {volume} during the \
         restore, so it was left alone. If it was removed, Docker may have created an empty volume \
         of that name; check its content before you remove it"
    ))
}

fn incomplete(volume: &str, cause: Option<&io::Error>) -> io::Error {
    let cause = cause.map_or_else(String::new, |cause| format!("{cause}. "));
    io::Error::other(format!(
        "{cause}The volume {volume} may be incomplete, so its service stays stopped. \
         The folder {RECOVERY} inside the volume keeps the previous data in old and the \
         imported data in new; entries that were already moved are in the volume itself"
    ))
}

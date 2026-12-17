//! The take-out of the old version of a droplet the state already records,
//! before the new version is laid down: an upgrade, a downgrade
//! or the repair of a `partial` record all go through it, so they behave
//! alike.
//!
//! The writers only create (a file is never replaced), so the new version
//! can only be laid down once the old one is gone. The take-out is a
//! disable without its history entry, and with a list of packages to keep:
//!
//! 1. every patch file, whole file and folder the record holds is removed
//!    by its proof, as a disable does. A folder that holds other
//!    things is not in the way: it stays, and the new record carries it
//!    ([`Carried::dirs`]);
//! 2. if anything else is left (a file edited by hand, a patch recorded
//!    without a creation proof), nothing is laid down. The record stays,
//!    `partial`, with only what is left, and the error names each thing and
//!    the way out ([`DropletError::ReplaceBlocked`]);
//! 3. otherwise the packages the old version added, and the new one does
//!    not list, are removed with the rule of a disable
//!    ([`packages_to_remove`]): added by this droplet, listed by no other.
//!    The ones the new version lists too stay installed and are carried
//!    ([`Carried::packages`]);
//! 4. the droplet stays in the state, `partial`, with no patch and no file
//!    ([`AppliedDroplet::is_taken_out`]): the version, the `repo` and the
//!    manifest pin (`source_sha256`) of the copy being laid down, the run of
//!    the old version, the packages carried as `packages_added`, the folders
//!    carried in `dirs`. The caller then lays the new version down by the
//!    ordinary journaled install, which starts from that record and
//!    replaces it when it ends.
//!
//! The record names the new copy, never the old one: a droplet of the
//! catalogue that is `partial` is repaired only from the copy its record
//! pins, and the index may no longer list the old one. The record is the
//! same in the three ends of the take-out (everything removed, pacman
//! refused a package, something left in place).
//!
//! Because the record stays, a `disable` after a cut at any point still
//! removes the carried packages, and a rollback or a resume of the laying
//! down merges what it keeps into the record instead of losing it. A cut
//! before the state is written leaves the old record, whose files are
//! gone: the next run takes it out again and finds them missing, which
//! counts as removed.
//!
//! If the state cannot be written, it is put back in memory as it was before
//! the call, so that a droplet later in the same pass never writes what the
//! disk does not hold. A journal on disk refuses the take-out before
//! anything is removed.
//!
//! This file starts no program: the package removal is the caller's
//! [`PackageRemoval`].

use crate::core::types::{PackageName, PatchTarget};
use crate::engine::atomic_write::{DirRemoval, FileRemoval, Writer, STAGING_DIR};
use crate::engine::disable::{packages_to_remove, PackageRemoval};
use crate::engine::files;
use crate::engine::journal::{check_lock, check_no_journal, Carried, DropletWrites};
use crate::engine::lock::RunLock;
use crate::engine::patcher;
use crate::engine::state::{
    AppliedDir, AppliedDroplet, DisableLeft, DropletStatus, Kept, State, STATE_FILE,
};
use crate::error::{package_list, DropletError};

/// What the take-out left for the new version, and what it removed.
#[derive(Debug, Clone, Default)]
pub(crate) struct TakenOut {
    pub carried: Carried,
    /// Packages the old version added that the new one does not list.
    pub packages_removed: Vec<PackageName>,
}

/// What was found in the way, as one instruction each, and what is left.
#[derive(Default)]
struct Lift {
    steps: Vec<String>,
    left: DisableLeft,
    /// Folders of the old version that hold other things.
    shared_dirs: Vec<AppliedDir>,
}

impl Lift {
    /// Notes something left in place: `record` is kept with `step` as its
    /// reason, and `step` is one line of the way out.
    fn block<T>(&mut self, step: String, record: T, keep: impl FnOnce(&mut DisableLeft, Kept<T>)) {
        keep(
            &mut self.left,
            Kept {
                record,
                reason: step.clone(),
            },
        );
        self.steps.push(step);
    }
}

/// Takes the old version of `new.name` out at the arrival of `new`, the copy
/// about to be laid down (see the module). The old version's packages that
/// `new.packages` lists are carried, never removed. The state is written,
/// and the droplet stays in it, `partial`, naming `new` (its version, its
/// `repo`, its `source_sha256`): with only what is left when something is,
/// with the packages and folders carried when it all went. A journal on disk
/// refuses the call before anything is removed. If the state cannot be
/// written, `state` is as it was before the call.
pub(crate) fn take_out_old(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    new: &DropletWrites,
    packages: &dyn PackageRemoval,
) -> Result<TakenOut, DropletError> {
    let (name, to_version, keep) = (&new.name, new.version, &new.packages);
    check_lock(writer, lock)?;
    check_no_journal(writer)?;
    let applied = state
        .get_droplet(name)
        .cloned()
        .ok_or_else(|| DropletError::DropletNotFound(name.to_string()))?;
    let before = state.clone();
    let route_end = format!(
        "Then run `hyprnux-droplet install --only {name}` again: it repairs the droplet and \
         lays version {to_version} down."
    );
    let blocked = |steps: &[String]| DropletError::ReplaceBlocked {
        droplet: name.to_string(),
        from: applied.version,
        to: to_version,
        route: format!("{}. {route_end}", steps.join("; ")),
    };

    let mut found = lift(writer, &applied);
    if !found.steps.is_empty() {
        // Still recorded, `partial`, with only what is left in place.
        for dir in std::mem::take(&mut found.shared_dirs) {
            found.left.dirs.push(Kept {
                record: dir,
                reason: "something else lives in it".to_string(),
            });
        }
        let left = match state.finish_disable(name, found.left) {
            // The record it left in the state, to be named for the new copy.
            Err(DropletError::DisableIncomplete { .. }) => state.remove_droplet(name),
            Err(other) => {
                *state = before;
                return Err(other);
            }
            // Steps but nothing kept: not expected. The record is never lost.
            Ok(record) => Some(record),
        };
        if let Some(record) = left {
            state.add_droplet(AppliedDroplet {
                status: DropletStatus::Partial,
                ..naming(record, new)
            });
        }
        save_or_put_back(writer, state, before)?;
        return Err(blocked(&found.steps));
    }

    // Out of the state in memory, to apply the rule of a disable to the
    // droplets that are left; it goes back in below, whatever happens.
    let removed = state.finish_disable(name, DisableLeft::default())?;
    let carried: Vec<PackageName> = removed
        .packages_added
        .iter()
        .filter(|p| keep.contains(p))
        .cloned()
        .collect();
    let to_remove: Vec<PackageName> = packages_to_remove(&removed, state)
        .into_iter()
        .filter(|p| !keep.contains(p))
        .collect();
    let absent = if to_remove.is_empty() {
        Ok(Vec::new())
    } else {
        packages.remove(&to_remove)
    };
    let absent = match absent {
        Ok(absent) => absent,
        Err(cause) => {
            // The files are gone and the packages are not: recorded again,
            // `partial`, with those packages and the carried ones, so that
            // the next run takes them out again.
            let step = format!(
                "pacman could not remove {} ({cause}): fix that first",
                package_list(&to_remove)
            );
            let packages_added = removed
                .packages_added
                .iter()
                .filter(|p| to_remove.contains(p) || carried.contains(p))
                .cloned()
                .collect();
            let record = taken_out(removed, new, packages_added, found.shared_dirs);
            state.add_droplet(record);
            save_or_put_back(writer, state, before)?;
            return Err(blocked(&[step]));
        }
    };
    writer.checkpoint();
    let record = taken_out(removed, new, carried.clone(), found.shared_dirs.clone());
    state.add_droplet(record);
    save_or_put_back(writer, state, before)?;
    writer.checkpoint();
    Ok(TakenOut {
        carried: Carried {
            packages: carried,
            dirs: found.shared_dirs,
        },
        packages_removed: to_remove
            .into_iter()
            .filter(|p| !absent.contains(p))
            .collect(),
    })
}

/// `record` naming the copy `new` that is being laid down instead of the old
/// one: its version, its `repo` and its manifest pin. The rest, the run
/// included, stays as the old version recorded it.
fn naming(record: AppliedDroplet, new: &DropletWrites) -> AppliedDroplet {
    AppliedDroplet {
        version: new.version,
        repo: new.repo.clone(),
        source_sha256: new.source_sha256.clone(),
        ..record
    }
}

/// The record a replacement leaves in the state while the new version is not
/// laid down: `removed` naming the copy `new` (see [`naming`]) with the run of
/// the old version, `partial`, with no patch and no file, holding only the
/// packages and the folders the new version goes on with.
fn taken_out(
    removed: AppliedDroplet,
    new: &DropletWrites,
    packages_added: Vec<PackageName>,
    dirs: Vec<AppliedDir>,
) -> AppliedDroplet {
    AppliedDroplet {
        patches: Vec::new(),
        files: Vec::new(),
        dirs,
        packages_added,
        packages_listed: Vec::new(),
        status: DropletStatus::Partial,
        ..naming(removed, new)
    }
}

/// Writes `state`. If that fails, `state` goes back to `before`: the disk
/// keeps the old record, and the memory must not hold what the disk does
/// not, since a droplet later in the same pass writes the whole state.
fn save_or_put_back(writer: &Writer, state: &mut State, before: State) -> Result<(), DropletError> {
    match state.save_with(writer) {
        Ok(_) => Ok(()),
        Err(error) => {
            *state = before;
            Err(error)
        }
    }
}

/// Removes what `applied` records, each only while it is what was written,
/// and says what stayed: one instruction for each thing the administrator
/// must deal with.
fn lift(writer: &Writer, applied: &AppliedDroplet) -> Lift {
    let name = &applied.name;
    let own = PatchTarget::for_droplet(name);
    let mut lift = Lift::default();

    for patch in &applied.patches {
        let path = patch.target.to_string_lossy().to_string();
        let step = if patch.target.to_str() == Some(own.as_str()) {
            match patcher::revert_patch(writer, name, patch) {
                Ok(FileRemoval::Removed | FileRemoval::Missing) => None,
                Ok(other) => Some(file_step(&path, &other)),
                Err(e) => Some(failed_step(&path, &e.to_string())),
            }
        } else {
            // A record of another file than the droplet's own patch file
            // (an install by an older version): its block is lifted by hand.
            patcher::foreign_left(writer, name, patch).map(|_| {
                format!(
                    "remove from {path} the block between DROPLET:{name}:BEGIN and \
                     DROPLET:{name}:END, the two marker lines included"
                )
            })
        };
        if let Some(step) = step {
            lift.block(step, patch.clone(), |left, kept| left.patches.push(kept));
        }
    }

    let report = match files::revert_files(writer, &applied.files, &applied.dirs) {
        Ok(report) => report,
        Err(e) => {
            // A recorded path outside the allow-list: nothing was removed,
            // and no run lifts it as it stands.
            let step = format!(
                "the state records a path the engine will not touch ({e}): remove what it \
                 names by hand, then the entry of '{name}' in {STATE_FILE}"
            );
            for file in &applied.files {
                lift.left.files.push(Kept {
                    record: file.clone(),
                    reason: step.clone(),
                });
            }
            for dir in &applied.dirs {
                lift.left.dirs.push(Kept {
                    record: dir.clone(),
                    reason: step.clone(),
                });
            }
            lift.steps.push(step);
            return lift;
        }
    };
    let failure = |path: &str| {
        report.failed.iter().find(|(p, _)| p == path).map_or_else(
            || format!("{path} was not removed: run the command named at the end again"),
            |(_, e)| failed_step(path, e),
        )
    };

    for file in &applied.files {
        let path = file.target.to_string_lossy().to_string();
        let step = match report.files.iter().find(|(p, _)| *p == path) {
            Some((_, FileRemoval::Removed | FileRemoval::Missing)) => continue,
            Some((_, other)) => file_step(&path, other),
            None => failure(&path),
        };
        lift.block(step, file.clone(), |left, kept| left.files.push(kept));
    }
    for dir in &applied.dirs {
        let path = dir.path.to_string_lossy().to_string();
        let step = match report.dirs.iter().find(|(p, _)| *p == path) {
            Some((_, DirRemoval::Removed | DirRemoval::Missing)) => continue,
            Some((_, DirRemoval::NotEmpty)) => {
                lift.shared_dirs.push(dir.clone());
                continue;
            }
            Some((_, DirRemoval::Changed(why))) => format!(
                "{path} is not the folder the install made ({why}): put an ordinary folder \
                 there, or remove it if it is not wanted"
            ),
            None => failure(&path),
        };
        lift.block(step, dir.clone(), |left, kept| left.dirs.push(kept));
    }
    lift
}

/// The way out for a file or patch file that was not removed.
fn file_step(path: &str, outcome: &FileRemoval) -> String {
    match outcome {
        FileRemoval::Changed(why) => format!(
            "remove the file {path} ({why}); copy it elsewhere first if you want to keep \
             its changes, the new version writes its own file there"
        ),
        FileRemoval::Replaced => format!(
            "{path} was swapped during the removal and put back: nothing to do by hand, \
             run the command named at the end again"
        ),
        FileRemoval::LeftInStaging(moved) => format!(
            "{path} was swapped during the removal; the moved file is left in \
             {STAGING_DIR} as {moved}: look at it, remove {path} if it is not wanted"
        ),
        FileRemoval::Removed | FileRemoval::Missing => format!("{path} is gone"),
    }
}

fn failed_step(path: &str, error: &str) -> String {
    format!("the removal of {path} failed ({error}): fix that first")
}

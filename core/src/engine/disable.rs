//! Disable and the real undo of the last install.
//!
//! A disable removes, under the run lock, the patch files, whole files and
//! folders the state records for one droplet, each only while it is still
//! what was written; anything else is kept and the droplet stays
//! recorded `partial` with it, and with its packages. Only once nothing is
//! kept does it leave the state, and only then are packages removed: those
//! its install added, and none that another recorded droplet still lists
//! ([`packages_to_remove`]). One already absent counts as removed, so a
//! disable cut midway, or after a package removed by hand, is run again
//! and finishes.
//!
//! `undo` reverts the last `install` command only, by the disable of the
//! droplets it recorded, last applied first. It refuses, with nothing
//! written, when there is nothing to undo or when the last run was not an
//! install. A droplet with something kept stays `partial`: undo then fails,
//! and running it again finishes what is left once that is resolved.
//!
//! This file starts no program: package removal is the caller's
//! [`PackageRemoval`].

use chrono::{DateTime, Utc};

use crate::core::types::{DropletName, PackageName};
use crate::engine::atomic_write::Writer;
use crate::engine::files;
use crate::engine::install::{NoProgress, Progress};
use crate::engine::journal::check_lock;
use crate::engine::lock::RunLock;
use crate::engine::packages::Pacman;
use crate::engine::patcher;
use crate::engine::state::{AppliedDroplet, DisableLeft, DropletStatus, State};
use crate::error::{package_list, DropletError};

/// The package removal of a disable, given by the caller (the system
/// package manager; tests give a fake).
pub trait PackageRemoval {
    /// Removes `names`, which an install recorded as added, and returns
    /// those already absent (never removed again). A failure is never
    /// retried with other options.
    fn remove(&self, names: &[PackageName]) -> Result<Vec<PackageName>, DropletError>;
}

impl PackageRemoval for Pacman {
    fn remove(&self, names: &[PackageName]) -> Result<Vec<PackageName>, DropletError> {
        Pacman::remove(self, names)
    }
}

/// A droplet a disable took out of the state, the packages removed, and
/// those already absent (removed by hand, or by a disable cut before it
/// wrote the state).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disabled {
    pub name: DropletName,
    pub packages_removed: Vec<PackageName>,
    pub packages_absent: Vec<PackageName>,
}

/// Disables `name` (see the module), then notes it in the history and
/// writes the state. A droplet with something kept stays recorded,
/// `partial`, the state written, and the error names each kept path with
/// why ([`DropletError::DisableIncomplete`]) or the packages kept
/// ([`DropletError::PackagesKept`]).
pub fn disable_droplet(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    name: &DropletName,
    packages: &dyn PackageRemoval,
) -> Result<Disabled, DropletError> {
    let done = take_out(writer, lock, state, name, packages)?;
    state.record_run("disable", name, "");
    state.save_with(writer)?;
    Ok(done)
}

/// One disable, without its history entry. The state is written when
/// something is kept; otherwise the caller writes it.
fn take_out(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    name: &DropletName,
    packages: &dyn PackageRemoval,
) -> Result<Disabled, DropletError> {
    check_lock(writer, lock)?;
    let applied = state
        .get_droplet(name)
        .cloned()
        .ok_or_else(|| DropletError::DropletNotFound(name.to_string()))?;
    let (files, dirs) = files::revert_recorded(writer, &applied.files, &applied.dirs);
    let left = DisableLeft {
        patches: patcher::revert_patches(writer, &applied),
        files,
        dirs,
    };
    // A droplet with something left in place stays
    // recorded, with its packages; the error says, for each, what to do.
    let removed = match state.finish_disable(name, left) {
        Ok(removed) => removed,
        Err(e) => {
            state.save_with(writer)?;
            return Err(e);
        }
    };
    let to_remove = packages_to_remove(&removed, state);
    let absent = match packages.remove(&to_remove) {
        Ok(absent) => absent,
        Err(cause) => {
            let kept = package_list(&to_remove);
            state.add_droplet(kept_packages(removed, to_remove));
            state.save_with(writer)?;
            return Err(DropletError::PackagesKept {
                droplet: name.to_string(),
                cause: Box::new(cause),
                kept,
            });
        }
    };
    Ok(Disabled {
        name: name.clone(),
        packages_removed: to_remove
            .into_iter()
            .filter(|name| !absent.contains(name))
            .collect(),
        packages_absent: absent,
    })
}

/// The packages a disable removes: only those the install proved it added,
/// and none that a droplet still in
/// `state` lists, added or not. Listed names are never removed.
pub fn packages_to_remove(removed: &AppliedDroplet, state: &State) -> Vec<PackageName> {
    removed
        .packages_added
        .iter()
        .filter(|name| {
            !state.applied_droplets.iter().any(|other| {
                other.name != removed.name
                    && (other.packages_added.contains(name) || other.packages_listed.contains(name))
            })
        })
        .cloned()
        .collect()
}

/// A disabled droplet whose package removal failed: recorded again,
/// partial, with nothing but the packages kept.
fn kept_packages(removed: AppliedDroplet, kept: Vec<PackageName>) -> AppliedDroplet {
    AppliedDroplet {
        patches: Vec::new(),
        files: Vec::new(),
        dirs: Vec::new(),
        packages_added: kept,
        packages_listed: Vec::new(),
        status: DropletStatus::Partial,
        ..removed
    }
}

/// What undo reverts: the droplets the last install command recorded and
/// the state still holds, last applied first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoPlan {
    /// The install command, 32 lower-case hex digits.
    pub command: String,
    /// When that install recorded its first droplet.
    pub installed_at: DateTime<Utc>,
    pub droplets: Vec<DropletName>,
}

/// The last install command of `state`, as an [`UndoPlan`].
/// Pure: refused with [`DropletError::NothingToUndo`] when there is no
/// install left to undo (none recorded, the last run an undo, or every
/// droplet already gone), with [`DropletError::UndoRefused`] when the last
/// run was something else (a disable, the resume of a cut run) or an
/// install recorded by an older version (no command id).
pub fn undo_plan(state: &State) -> Result<UndoPlan, DropletError> {
    let Some(last) = state.history.last() else {
        return Err(DropletError::NothingToUndo);
    };
    match last.operation.as_str() {
        "install" | "rollback" => {}
        "undo" => return Err(DropletError::NothingToUndo),
        other => {
            return Err(DropletError::UndoRefused(format!(
                "the last run was a {other}: undo only reverts an install"
            )))
        }
    }
    if last.command.is_empty() {
        return Err(DropletError::UndoRefused(
            "the last install was recorded by an older version, which undo cannot \
             group: disable its droplets by name"
                .to_string(),
        ));
    }
    let entries: Vec<_> = state
        .history
        .iter()
        .rev()
        .take_while(|entry| entry.command == last.command)
        .collect();
    let mut names: Vec<&str> = Vec::new();
    for entry in entries.iter().rev() {
        for name in &entry.droplets {
            if !names.contains(&name.as_str()) {
                names.push(name);
            }
        }
    }
    let droplets: Vec<DropletName> = names
        .iter()
        .rev()
        .filter_map(|name| {
            state
                .applied_droplets
                .iter()
                .find(|d| d.name.as_str() == *name)
                .map(|d| d.name.clone())
        })
        .collect();
    if droplets.is_empty() {
        return Err(DropletError::NothingToUndo);
    }
    let installed_at = entries.last().map_or(last.timestamp, |e| e.timestamp);
    Ok(UndoPlan {
        command: last.command.clone(),
        installed_at,
        droplets,
    })
}

/// What an undo did: the droplets disabled, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undone {
    pub reverted: Vec<Disabled>,
}

/// Reverts `plan` (see [`undo_plan`]): each droplet disabled in its order,
/// the state written after each one. A droplet that keeps something stays
/// `partial` and the next one is still tried; the undo then fails with
/// [`DropletError::UndoIncomplete`] and the history is left as it was, so
/// that a later undo finishes the rest. Once every droplet is gone, one
/// `undo` entry closes the history: a second undo has nothing to undo.
pub fn undo(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    plan: &UndoPlan,
    packages: &dyn PackageRemoval,
) -> Result<Undone, DropletError> {
    undo_observed(writer, lock, state, plan, packages, &mut NoProgress)
}

/// [`undo`], telling `progress` after each droplet of the plan has been
/// handled, whether it was disabled or kept something (it stays `partial`):
/// `done` counts the droplets handled so far, out of the plan's droplets.
/// A droplet that stops the undo with another error is not told, and nothing
/// is told when the undo is refused before any write.
pub fn undo_observed(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    plan: &UndoPlan,
    packages: &dyn PackageRemoval,
    progress: &mut dyn Progress,
) -> Result<Undone, DropletError> {
    check_lock(writer, lock)?;
    if undo_plan(state)? != *plan {
        return Err(DropletError::UndoRefused(
            "the state changed since the undo was planned: nothing is reverted".to_string(),
        ));
    }
    let mut reverted = Vec::new();
    let mut left = Vec::new();
    for (index, name) in plan.droplets.iter().enumerate() {
        match take_out(writer, lock, state, name, packages) {
            Ok(done) => {
                state.save_with(writer)?;
                reverted.push(done);
            }
            Err(
                e @ (DropletError::DisableIncomplete { .. } | DropletError::PackagesKept { .. }),
            ) => {
                left.push(e.to_string());
            }
            Err(e) => return Err(e),
        }
        progress.droplet_done(name, index + 1, plan.droplets.len());
    }
    if !left.is_empty() {
        return Err(DropletError::UndoIncomplete {
            reverted: reverted.len(),
            total: plan.droplets.len(),
            left: left.join("; "),
        });
    }
    for done in &reverted {
        state.record_run("undo", &done.name, &plan.command);
    }
    state.save_with(writer)?;
    Ok(Undone { reverted })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::atomic_write::OwnerPolicy;
    use crate::test_dirs::scratch;
    use std::cell::RefCell;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use tempfile::TempDir;

    fn pkg(name: &str) -> PackageName {
        PackageName::new(name.to_string()).unwrap()
    }

    fn droplet(name: &str) -> DropletName {
        DropletName::new(name.to_string()).unwrap()
    }

    fn applied(name: &str, added: &[&str], listed: &[&str]) -> AppliedDroplet {
        AppliedDroplet {
            name: droplet(name),
            version: 1,
            applied_at: chrono::Utc::now(),
            patches: Vec::new(),
            packages_added: added.iter().map(|p| pkg(p)).collect(),
            packages_listed: listed.iter().map(|p| pkg(p)).collect(),
            repo: "system".to_string(),
            source_sha256: None,
            files: Vec::new(),
            dirs: Vec::new(),
            status: Default::default(),
            run: String::new(),
        }
    }

    /// A test root with the engine's folder, `0755`, owned by the user
    /// running the tests.
    struct Root {
        dir: TempDir,
        uid: u32,
    }

    impl Root {
        fn new() -> Self {
            let dir = scratch("disable-");
            fs::create_dir_all(dir.path().join("etc/hyprnux/droplets")).unwrap();
            for part in ["etc", "etc/hyprnux", "etc/hyprnux/droplets"] {
                fs::set_permissions(dir.path().join(part), Permissions::from_mode(0o755)).unwrap();
            }
            let uid = fs::metadata(dir.path()).unwrap().uid();
            Self { dir, uid }
        }

        fn writer(&self) -> Writer {
            Writer::with_root(self.dir.path(), OwnerPolicy::with_uid(self.uid))
        }

        fn state_bytes(&self) -> Option<Vec<u8>> {
            fs::read(self.dir.path().join("etc/hyprnux/droplets/state.yaml")).ok()
        }
    }

    /// A package removal that records each call, failing on one name.
    #[derive(Default)]
    struct FakeRemoval {
        calls: RefCell<Vec<Vec<String>>>,
        fail_on: Option<&'static str>,
    }

    impl PackageRemoval for FakeRemoval {
        fn remove(&self, names: &[PackageName]) -> Result<Vec<PackageName>, DropletError> {
            let text: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            self.calls.borrow_mut().push(text.clone());
            if self
                .fail_on
                .is_some_and(|bad| text.iter().any(|n| n == bad))
            {
                return Err(DropletError::PacmanFailed {
                    action: "-R",
                    status: "exit 1".to_string(),
                    outcome: "nothing is retried".to_string(),
                });
            }
            Ok(Vec::new())
        }
    }

    const ONE: &str = "0123456789abcdef0123456789abcdef";

    /// A state where the install command `ONE` recorded `names`, in order.
    fn installed(names: &[(&str, &[&str])]) -> State {
        let mut state = State::new();
        for (name, added) in names {
            state.add_droplet(applied(name, added, &[]));
            state.record_run("install", &droplet(name), ONE);
        }
        state
    }

    // A disable removes only the packages the
    // install added; names listed by a version-1 state never reach pacman.
    #[test]
    fn test_disable_removes_only_added_packages() {
        let mut applied = applied("cam", &[], &["libcamera-ipa"]);
        let state = State::new();
        assert!(packages_to_remove(&applied, &state).is_empty());
        applied.packages_added = vec![pkg("x-tools")];
        assert_eq!(packages_to_remove(&applied, &state), vec![pkg("x-tools")]);
    }

    // Plan 3.1: two droplets ask for the same package; the disable of one
    // never removes it while the other is applied, added or listed there.
    #[test]
    fn test_shared_package_kept_while_another_droplet_lists_it() {
        let removed = applied("cam", &["t-dkms", "t-tools"], &[]);
        for other in [
            applied("ir", &["t-dkms"], &[]),
            applied("ir", &[], &["t-dkms"]),
        ] {
            let mut state = State::new();
            state.add_droplet(other);
            assert_eq!(packages_to_remove(&removed, &state), vec![pkg("t-tools")]);
        }
    }

    // A failed removal records the droplet again, partial, with the
    // packages kept only, so a later disable removes them.
    #[test]
    fn test_failed_removal_records_the_packages_kept() {
        let mut removed = applied("cam", &["t-tools"], &["t-data"]);
        removed.run = "r".repeat(32);
        let kept = kept_packages(removed, vec![pkg("t-tools")]);
        assert_eq!(kept.status, DropletStatus::Partial);
        assert_eq!(kept.packages_added, vec![pkg("t-tools")]);
        assert!(kept.packages_listed.is_empty() && kept.patches.is_empty());
        assert_eq!(kept.run, "r".repeat(32));
    }

    // A disable through the core: the added package is removed, the
    // droplet leaves the state, the history says `disable`; a failed
    // removal keeps the droplet partial with its packages, written.
    #[test]
    fn test_disable_droplet_removes_added_packages_or_keeps_them() {
        let root = Root::new();
        let w = root.writer();
        let lock = w.lock().unwrap();
        let mut state = installed(&[("cam", &["t-cam"])]);
        let removal = FakeRemoval::default();
        let done = disable_droplet(&w, &lock, &mut state, &droplet("cam"), &removal).unwrap();
        assert_eq!(done.packages_removed, vec![pkg("t-cam")]);
        assert!(state.applied_droplets.is_empty());
        assert_eq!(state.history.last().unwrap().operation, "disable");
        assert!(root.state_bytes().is_some());

        let mut state = installed(&[("cam", &["t-cam"])]);
        let removal = FakeRemoval {
            fail_on: Some("t-cam"),
            ..FakeRemoval::default()
        };
        let error = disable_droplet(&w, &lock, &mut state, &droplet("cam"), &removal)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("droplet 'cam' is partial (packages kept: t-cam)"),
            "{error}"
        );
        let kept = state.get_droplet(&droplet("cam")).unwrap();
        assert_eq!(kept.status, DropletStatus::Partial);
        assert_eq!(kept.packages_added, vec![pkg("t-cam")]);
    }

    // Undo with nothing to undo → a clear error, never a success,
    // never « Reverted »; nothing written.
    #[test]
    fn test_nothing_to_undo() {
        let root = Root::new();
        let w = root.writer();
        let lock = w.lock().unwrap();
        // No history at all.
        assert!(matches!(
            undo_plan(&State::new()),
            Err(DropletError::NothingToUndo)
        ));
        // The last run was an undo.
        let mut state = installed(&[("cam", &[])]);
        let plan = undo_plan(&state).unwrap();
        undo(&w, &lock, &mut state, &plan, &FakeRemoval::default()).unwrap();
        let after = root.state_bytes();
        let error = undo_plan(&state).unwrap_err();
        assert!(matches!(error, DropletError::NothingToUndo), "{error}");
        let text = error.to_string();
        assert_eq!(text, "nothing to undo");
        assert!(!text.contains("Reverted") && !text.contains('✓'));
        assert_eq!(root.state_bytes(), after);
        // Every droplet of the last install is already gone.
        let mut state = installed(&[("cam", &[])]);
        state.remove_droplet(&droplet("cam"));
        assert!(matches!(
            undo_plan(&state),
            Err(DropletError::NothingToUndo)
        ));
    }

    // Undo after a disable, a resume or an install recorded without a command id
    // → refused, with why; nothing written.
    #[test]
    fn test_undo_of_a_disable_refused() {
        let root = Root::new();
        let w = root.writer();
        let lock = w.lock().unwrap();
        let mut state = installed(&[("cam", &[]), ("ir", &[])]);
        disable_droplet(
            &w,
            &lock,
            &mut state,
            &droplet("ir"),
            &FakeRemoval::default(),
        )
        .unwrap();
        let before = root.state_bytes();
        let error = undo_plan(&state).unwrap_err().to_string();
        assert_eq!(
            error,
            "the last run was a disable: undo only reverts an install"
        );
        assert_eq!(root.state_bytes(), before);

        let mut resumed = installed(&[("cam", &[])]);
        resumed.record_run("resume", &droplet("x"), "");
        let error = undo_plan(&resumed).unwrap_err().to_string();
        assert!(error.starts_with("the last run was a resume:"), "{error}");

        let mut old = State::new();
        old.add_droplet(applied("cam", &[], &[]));
        old.add_snapshot("install".to_string(), vec!["cam".to_string()]);
        let error = undo_plan(&old).unwrap_err().to_string();
        assert!(error.contains("disable its droplets by name"), "{error}");
    }

    // Undo reverts the whole last command, last applied first,
    // rolled-back leftovers included, and nothing of an earlier install.
    #[test]
    fn test_undo_reverts_the_last_command_last_first() {
        let root = Root::new();
        let w = root.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        state.add_droplet(applied("old", &["t-old"], &[]));
        state.record_run("install", &droplet("old"), &"f".repeat(32));
        for name in ["a", "b"] {
            state.add_droplet(applied(name, &[&format!("t-{name}")], &[]));
            state.record_run("install", &droplet(name), ONE);
        }
        let mut c = applied("c", &["t-c"], &[]);
        c.status = DropletStatus::Partial;
        state.add_droplet(c);
        state.record_run("rollback", &droplet("c"), ONE);

        let plan = undo_plan(&state).unwrap();
        let names: Vec<&str> = plan.droplets.iter().map(|d| d.as_str()).collect();
        assert_eq!(names, ["c", "b", "a"]);
        assert_eq!(plan.command, ONE);

        let removal = FakeRemoval::default();
        let done = undo(&w, &lock, &mut state, &plan, &removal).unwrap();
        assert_eq!(done.reverted.len(), 3);
        assert_eq!(*removal.calls.borrow(), [["t-c"], ["t-b"], ["t-a"]]);
        let left: Vec<&str> = state
            .applied_droplets
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(left, ["old"]);
        let last = state.history.last().unwrap();
        assert_eq!(last.operation, "undo");
        assert_eq!(last.droplets, ["c", "b", "a"]);
    }

    // At the package step: a droplet whose packages cannot be
    // removed stays partial, the next one is still undone, the undo fails
    // and a second undo finishes once pacman succeeds.
    #[test]
    fn test_undo_partial_then_finished_by_a_second_undo() {
        let root = Root::new();
        let w = root.writer();
        let lock = w.lock().unwrap();
        let mut state = installed(&[("a", &["t-a"]), ("b", &["t-b"])]);
        let plan = undo_plan(&state).unwrap();
        let failing = FakeRemoval {
            fail_on: Some("t-b"),
            ..FakeRemoval::default()
        };
        let error = undo(&w, &lock, &mut state, &plan, &failing).unwrap_err();
        let text = error.to_string();
        assert!(
            matches!(error, DropletError::UndoIncomplete { .. }),
            "{text}"
        );
        assert!(text.starts_with("undo disabled 1 of 2 droplets"), "{text}");
        assert!(text.contains("droplet 'b' is partial"), "{text}");
        assert!(!state.is_applied(&droplet("a")));
        assert_eq!(state.history.last().unwrap().operation, "install");

        let plan = undo_plan(&state).unwrap();
        let names: Vec<&str> = plan.droplets.iter().map(|d| d.as_str()).collect();
        assert_eq!(names, ["b"]);
        undo(&w, &lock, &mut state, &plan, &FakeRemoval::default()).unwrap();
        assert!(state.applied_droplets.is_empty());
        assert!(matches!(
            undo_plan(&state),
            Err(DropletError::NothingToUndo)
        ));
    }

    /// The droplets an observer was told about, with the counts.
    #[derive(Default)]
    struct Told(Vec<(String, usize, usize)>);

    impl Progress for Told {
        fn droplet_done(&mut self, name: &DropletName, done: usize, total: usize) {
            self.0.push((name.to_string(), done, total));
        }
    }

    // The observer is told each droplet in the undo's order, the one that
    // kept something (b stays partial) as well as the ones taken out.
    #[test]
    fn test_undo_observed_counts_every_droplet() {
        let root = Root::new();
        let w = root.writer();
        let lock = w.lock().unwrap();
        let mut state = installed(&[("a", &["t-a"]), ("b", &["t-b"]), ("c", &["t-c"])]);
        let plan = undo_plan(&state).unwrap();
        let failing = FakeRemoval {
            fail_on: Some("t-b"),
            ..FakeRemoval::default()
        };
        let mut told = Told::default();
        let error = undo_observed(&w, &lock, &mut state, &plan, &failing, &mut told).unwrap_err();
        assert!(
            matches!(error, DropletError::UndoIncomplete { .. }),
            "{error}"
        );
        let expected: Vec<(String, usize, usize)> = plan
            .droplets
            .iter()
            .enumerate()
            .map(|(at, name)| (name.to_string(), at + 1, 3))
            .collect();
        assert_eq!(expected.len(), 3);
        assert_eq!(told.0, expected);
    }

    // An undo refused before any write tells nothing.
    #[test]
    fn test_undo_observed_tells_nothing_when_refused() {
        let root = Root::new();
        let w = root.writer();
        let lock = w.lock().unwrap();
        let mut state = installed(&[("a", &[])]);
        let mut plan = undo_plan(&state).unwrap();
        plan.droplets.clear();
        let mut told = Told::default();
        let result = undo_observed(
            &w,
            &lock,
            &mut state,
            &plan,
            &FakeRemoval::default(),
            &mut told,
        );
        assert!(result.is_err());
        assert!(told.0.is_empty());
    }

    // A plan made on another state is refused before anything is undone.
    #[test]
    fn test_undo_refuses_a_stale_plan() {
        let root = Root::new();
        let w = root.writer();
        let lock = w.lock().unwrap();
        let mut state = installed(&[("a", &[])]);
        let mut plan = undo_plan(&state).unwrap();
        plan.droplets.clear();
        let error = undo(&w, &lock, &mut state, &plan, &FakeRemoval::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("the state changed"), "{error}");
        assert!(state.is_applied(&droplet("a")));
        assert!(root.state_bytes().is_none());
    }
}

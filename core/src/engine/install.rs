//! The real install: the steps of the
//! shared [`Plan`], in its order, and nothing else.
//!
//! The caller holds the run lock and has read, at `/`, in this same run,
//! after the lock: the state, the edition, the hardware, the system facts
//! and the discovery of the system source ([`install_sources`]). It builds
//! the plan with [`super::plan::plan`], the function `install --dry-run`
//! prints (or [`super::plan::plan_with_updates`], which also takes what
//! pacman says about pending system updates), then calls [`install`]:
//!
//! 1. [`select_for_install`], the last check before any write: a name
//!    found twice, a step that is not a system droplet with its folder
//!    open, a droplet whose checks do not pass on these facts, a droplet
//!    with packages while the pacman database is unreadable → the whole
//!    install is refused, nothing is written;
//! 2. [`prepare`]: every payload read by the one payload reader, then every
//!    `droplet.yaml` read again from its open folder and compared with the
//!    one planned → any refusal stops the install before any write;
//! 3. [`apply`]: each droplet journaled by [`journal::apply_droplet_in`],
//!    in order, under one command id. A droplet the state already records
//!    (an upgrade, a downgrade or a repair) is taken out first by
//!    [`replace`], then laid down the same way; except a whole record at the
//!    shipped version (a DKMS module not built), which only has its `*-dkms`
//!    packages installed again (`journal::reinstall_repair`): nothing is
//!    taken out, laid down or recorded. A failure is rolled back and
//!    the install goes on: the droplets that do not depend on the
//!    failed one are still tried, and the ones that do, directly or through
//!    another, are skipped and named with the droplet they wait for. Only a
//!    journal a failure leaves behind stops the loop: the next run finishes
//!    that one first.
//!
//! Patches, `files:` and packages are all written: this install reads the
//! system source only, and disable removes only the packages an install
//! added. [`crate::engine::disable::undo`] reverts the last one.
//!
//! With `local_apply` set by root in repos.yaml, the
//! `local_dirs` folders are read first and their droplets are applied like
//! the system ones; the state records them as `local:<folder>`.
//!
//! [`install_sources`]: crate::core::discovery::install_sources

use std::collections::HashSet;

use crate::core::discovery::{DiscoveredDroplet, Discovery};
use crate::core::system::{self, SystemFacts, SystemVerdict};
use crate::core::types::DropletName;
use crate::engine::atomic_write::{random_name, EngineFile, Writer};
use crate::engine::journal::{self, Carried, DropletWrites, FileWrite, PackageStep, PatchWrite};
use crate::engine::lock::RunLock;
use crate::engine::operation::is_interruption;
use crate::engine::plan::{unmet_requirement, Plan};
use crate::engine::replace;
use crate::engine::state::{AppliedDroplet, DropletStatus, State, STATE_FILE};
use crate::error::DropletError;

/// What an install did: the droplets applied, in order; each one that
/// failed, in order, with its error (rolled back); each one not tried
/// because a droplet it requires failed or was not tried; and
/// one line for each droplet applied without a package it can do without.
#[derive(Debug)]
pub struct InstallOutcome {
    pub applied: Vec<AppliedDroplet>,
    pub failed: Vec<(DropletName, DropletError)>,
    pub skipped: Vec<Skipped>,
    pub notes: Vec<String>,
}

/// A droplet the install did not try, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub name: DropletName,
    /// Why it is not tried, in a few words: it starts with "it requires",
    /// "the run of" or "stopped".
    pub why: String,
}

/// Told, by an install or an undo, each droplet its run has finished with,
/// so that a caller can show how far the run is without the engine knowing
/// what shows it. The grain is the droplet: nothing is said while one is
/// being laid down, since a package manager step has no known length.
pub trait Progress {
    /// `name` was handled: applied, failed or skipped by an install, taken
    /// out by an undo. `done` counts the droplets handled so far, this one
    /// included (1 to `total`); `total` is every droplet the run handles.
    fn droplet_done(&mut self, name: &DropletName, done: usize, total: usize);
}

/// The observer that ignores everything, for the callers that show no
/// progress.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoProgress;

impl Progress for NoProgress {
    fn droplet_done(&mut self, _name: &DropletName, _done: usize, _total: usize) {}
}

/// Selects, prepares and applies the steps of `plan` (see the module).
/// `Err` means nothing was written.
pub fn install(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    plan: &Plan,
    discovery: &Discovery,
    system: &SystemFacts,
    packages: &dyn PackageStep,
) -> Result<InstallOutcome, DropletError> {
    install_observed(
        writer,
        lock,
        state,
        plan,
        discovery,
        system,
        packages,
        &mut NoProgress,
    )
}

/// [`install`], telling `progress` each droplet the run has finished with
/// (see [`apply_observed`]). Nothing is said when the install is refused
/// before any write.
#[allow(clippy::too_many_arguments)]
pub fn install_observed(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    plan: &Plan,
    discovery: &Discovery,
    system: &SystemFacts,
    packages: &dyn PackageStep,
    progress: &mut dyn Progress,
) -> Result<InstallOutcome, DropletError> {
    let selected = select_for_install(plan, discovery, system)?;
    let writes = prepare(&selected)?;
    let command = random_name("").map_err(|source| DropletError::WriteFailed {
        path: STATE_FILE.to_string(),
        step: "naming the install",
        source,
    })?;
    Ok(apply_observed(
        writer, lock, state, &writes, packages, &command, progress,
    ))
}

/// The droplets of the plan's steps, in its order, as discovered, after
/// the last checks before any write. Pure.
pub fn select_for_install<'a>(
    plan: &Plan,
    discovery: &'a Discovery,
    system: &SystemFacts,
) -> Result<Vec<&'a DiscoveredDroplet>, DropletError> {
    let refuse = |why: String| Err(DropletError::InstallRefused(why));
    let mut seen = HashSet::new();
    for found in &discovery.droplets {
        if !seen.insert(&found.droplet.name) {
            return refuse(format!(
                "droplet '{}' is found more than once",
                found.droplet.name
            ));
        }
    }

    let mut selected = Vec::new();
    for step in &plan.steps {
        // The copy the plan was made from: the copy of the package when the
        // catalogue copy of the same name was not kept in the resolution.
        let listed = discovery
            .droplets
            .iter()
            .find(|d| d.droplet.name.as_str() == step.name);
        let Some(found) = listed.map(|d| {
            let in_force = plan.result.copy_in_force(discovery, &d.droplet.name);
            in_force.unwrap_or(d)
        }) else {
            return refuse(format!(
                "droplet '{}' is planned but not discovered",
                step.name
            ));
        };
        let droplet = &found.droplet;
        let name = &droplet.name;
        if !found.applies() || found.access.is_none() {
            return refuse(format!(
                "droplet '{name}' comes from a non-system source ({}): it is listed, \
                 never applied",
                found.source.label()
            ));
        }
        if droplet.needs_system_check()
            && !matches!(system::check(droplet, system), SystemVerdict::Ok)
        {
            return refuse(format!(
                "droplet '{name}' needs checks that did not pass in this run"
            ));
        }
        if !droplet.packages.install.is_empty() && system.packages.is_err() {
            return refuse(format!(
                "the pacman database cannot be read: droplets with packages are refused \
                 ('{name}')"
            ));
        }
        selected.push(found);
    }
    Ok(selected)
}

/// Reads every payload of `selected` by its open folder, then checks every
/// `droplet.yaml` is still the one planned. Writes nothing.
pub fn prepare(selected: &[&DiscoveredDroplet]) -> Result<Vec<DropletWrites>, DropletError> {
    let mut all = Vec::new();
    for found in selected {
        let droplet = &found.droplet;
        let access = found.access.as_ref().ok_or_else(|| {
            DropletError::InstallRefused(format!(
                "droplet '{}' has no open folder: it is never applied",
                droplet.name
            ))
        })?;
        let mut patches = Vec::new();
        for (target, config) in &droplet.patches {
            patches.push(PatchWrite {
                target: target.clone(),
                content: access.read(&config.file)?.bytes,
                config: config.clone(),
            });
        }
        let mut files = Vec::new();
        for spec in &droplet.files {
            files.push(FileWrite {
                spec: spec.clone(),
                content: access.read(&spec.source)?.bytes,
            });
        }
        all.push(DropletWrites {
            name: droplet.name.clone(),
            version: droplet.version.as_u32(),
            // `local:<folder>` for a local droplet, `catalog` for one of
            // the catalogue: the state keeps where it came from.
            repo: found.origin(),
            // The sha256 of the manifest a catalogue droplet was verified
            // through; none for a droplet of any other source.
            source_sha256: found.source_sha256().map(str::to_string),
            patches,
            files,
            packages: droplet.packages.install.clone(),
            dkms_built: droplet.kernel.as_ref().and_then(|k| k.dkms_built.clone()),
            carried: Carried::default(),
            requires: droplet.requires.clone(),
        });
    }
    // After the last payload read: each yaml is still the one planned, so
    // the payloads and the plan come from the same folder and file.
    for found in selected {
        if let Some(access) = &found.access {
            access.check_yaml()?;
        }
    }
    Ok(all)
}

/// Why the droplets after an interrupted one are not tried.
const INTERRUPTED_SKIP: &str = "stopped: the system asked to stop during a package update";

/// Applies `writes` in order, each journaled as part of the install
/// `command` (one history entry, which undo reverts whole). A droplet that
/// fails is rolled back by its journal and the loop goes on: a
/// droplet is skipped only when one it requires failed or was skipped in
/// this run, or is not applied whole in the state. A failure that leaves its
/// journal on disk (the rollback itself could not finish) stops the loop,
/// and every droplet after it is skipped: the next run resumes that journal
/// before anything else is written. A failure that is an interruption (the
/// system asked to stop while pacman ran) stops the loop the same way: the
/// signal handler only lives around each pacman call, so a droplet started
/// after it would run a transaction nothing can interrupt any more.
pub fn apply(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    writes: &[DropletWrites],
    packages: &dyn PackageStep,
    command: &str,
) -> InstallOutcome {
    apply_observed(
        writer,
        lock,
        state,
        writes,
        packages,
        command,
        &mut NoProgress,
    )
}

/// [`apply`], telling `progress` after each droplet of `writes` that it has
/// been handled, whether it was applied, failed or skipped (so a skipped
/// droplet counts: `done` reaches `writes.len()` at the end of every run).
/// It is told once the droplet's state is written, never in the middle of
/// one.
pub fn apply_observed(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    writes: &[DropletWrites],
    packages: &dyn PackageStep,
    command: &str,
    progress: &mut dyn Progress,
) -> InstallOutcome {
    let mut outcome = InstallOutcome {
        applied: Vec::new(),
        failed: Vec::new(),
        skipped: Vec::new(),
        notes: Vec::new(),
    };
    let mut journal_left_by: Option<DropletName> = None;
    let mut interrupted = false;
    for (index, droplet) in writes.iter().enumerate() {
        let why = match &journal_left_by {
            Some(by) => Some(format!(
                "the run of '{by}' left its journal: the next run finishes it first"
            )),
            None if interrupted => Some(INTERRUPTED_SKIP.to_string()),
            None => why_skipped(droplet, &outcome, state),
        };
        if let Some(why) = why {
            outcome.skipped.push(Skipped {
                name: droplet.name.clone(),
                why,
            });
            progress.droplet_done(&droplet.name, index + 1, writes.len());
            continue;
        }
        match apply_one(writer, lock, state, droplet, packages, command) {
            Ok((done, note)) => {
                outcome.applied.push(done);
                outcome.notes.extend(note);
            }
            Err(error) => {
                interrupted = is_interruption(&error);
                outcome.failed.push((droplet.name.clone(), error));
                if !matches!(writer.read(EngineFile::Journal), Ok(None)) {
                    journal_left_by = Some(droplet.name.clone());
                }
            }
        }
        progress.droplet_done(&droplet.name, index + 1, writes.len());
    }
    outcome
}

/// Why `droplet` is not tried in this run, when a droplet it requires failed
/// or was skipped earlier in it (so that a chain of dependants is skipped
/// whole), or is not applied whole in the state; `None` when all of them are.
fn why_skipped(droplet: &DropletWrites, outcome: &InstallOutcome, state: &State) -> Option<String> {
    let mut waits = Vec::new();
    for r in &droplet.requires {
        if outcome.failed.iter().any(|(name, _)| name == r) {
            waits.push(format!("{r} (failed in this run)"));
        } else if outcome.skipped.iter().any(|s| &s.name == r) {
            waits.push(format!("{r} (not tried)"));
        } else if let Some(text) = unmet_requirement(r, state) {
            waits.push(if state.is_applied(r) {
                text
            } else {
                format!("{text} (not applied)")
            });
        }
    }
    (!waits.is_empty()).then(|| format!("it requires {}", waits.join(", ")))
}

/// One droplet of the install `command`, journaled: the packages it can do
/// without are dropped first when no bootable kernel is of its series.
/// `Ok` carries what was recorded and the lines to say (the
/// packages dropped, the packages a replacement removed); `Err` is the
/// failure, the droplet's journal rolled back.
///
/// A droplet the state records is replaced, whatever the plan
/// called it (upgrade, downgrade or repair), except a whole record at the
/// shipped version, which only has its DKMS packages installed again (see
/// below): after the series check, which
/// leaves the recorded version whole when it fails, the old version is
/// taken out ([`replace::take_out_old`]) and the new one is laid down by the
/// ordinary journaled install. The take-out leaves the droplet in the state,
/// `partial`, with what the old version left that this one goes on with, and
/// naming the copy being laid down (its version, its `repo`, its manifest
/// pin), so if the laying down fails, or is cut, that record is still there,
/// the next plan proposes a repair of this copy, and a catalogue that no
/// longer lists the old one does not stop it.
///
/// That check fails the same way for a record that is `partial`, which
/// stays as it is, but the error is then made partial
/// ([`DropletError::into_partial`]): a repair is still to finish, so it is
/// no "not applicable" (exit 1).
///
/// A whole record at the shipped version is in the plan for one reason, a
/// DKMS module not built: [`journal::reinstall_repair`] installs its `*-dkms`
/// packages again and nothing else, so the record is returned as it is (no
/// history entry, no write). Its failure leaves everything as it was.
///
/// `skip_when_uncovered` is for a first laying down only: a droplet the
/// state records keeps its old version whole when no bootable kernel is of
/// its series, whatever packages that key names, since leaving one out
/// would have the replacement remove it from a working machine.
fn apply_one(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    droplet: &DropletWrites,
    packages: &dyn PackageStep,
    command: &str,
) -> Result<(AppliedDroplet, Vec<String>), DropletError> {
    let Some(record) = state.get_droplet(&droplet.name).cloned() else {
        // A first laying down: the packages the droplet can do without
        // are dropped when no bootable kernel is of its series.
        let adapted = journal::without_uncovered_packages(writer, droplet);
        let (now, note) = match &adapted {
            Some((adapted, note)) => (adapted, Some(note.clone())),
            None => (droplet, None),
        };
        let done = journal::apply_droplet_in(writer, lock, state, now, packages, Some(command))?;
        return Ok((done, note.into_iter().collect()));
    };

    let (from, status) = (record.version, record.status);

    // A whole record at the shipped version is in the plan for one reason, a DKMS module not
    // built: only its DKMS packages are installed again, nothing is taken out or laid down.
    let whole_at_shipped = status == DropletStatus::Applied && from == droplet.version;
    if let Some(spec) = droplet.dkms_built.as_ref().filter(|_| whole_at_shipped) {
        let again = journal::reinstall_repair(writer, lock, spec, droplet, packages)?;
        let notes = if again.is_empty() {
            Vec::new()
        } else {
            vec![format!(
                "droplet {}: its DKMS packages installed again, the module is built: {}",
                droplet.name,
                crate::error::package_list(&again)
            )]
        };
        return Ok((record, notes));
    }

    // A replacement: the series check runs on the droplet as shipped. A
    // record that is partial has a repair to finish: no "not applicable".
    if let Some(spec) = &droplet.dkms_built {
        journal::check_series_covered(writer, spec, &droplet.name, Some((from, status))).map_err(
            |error| match status {
                DropletStatus::Partial => error.into_partial(),
                DropletStatus::Applied => error,
            },
        )?;
    }
    let taken = replace::take_out_old(writer, lock, state, droplet, packages)?;
    let mut notes: Vec<String> = Vec::new();
    if !taken.packages_removed.is_empty() {
        notes.push(format!(
            "droplet {}: version {from} taken out, its packages removed: {}",
            droplet.name,
            crate::error::package_list(&taken.packages_removed)
        ));
    }
    let mut laid = droplet.clone();
    laid.carried = taken.carried;
    match journal::apply_droplet_in(writer, lock, state, &laid, packages, Some(command)) {
        Ok(done) => Ok((done, notes)),
        // The record the take-out left is still in the state, `partial`
        // (merged with what the rollback kept): a new run repairs it, so
        // this is no "not applicable" whatever the cause was.
        Err(error) => Err(said_after_take_out(error, &laid, from).into_partial()),
    }
}

/// The series can go away between the first check and the laying down (a
/// kernel gone with the packages of the old version, say): the laying down
/// then meets the check again, and its text, "Nothing was installed or
/// removed", is that of a check that comes first. Here version `from` was
/// taken out, so the error says so. Any other error is returned
/// as it is.
fn said_after_take_out(error: DropletError, laid: &DropletWrites, from: u32) -> DropletError {
    match error {
        DropletError::KernelSeriesNotCovered {
            modules,
            series,
            detail,
            ..
        } => DropletError::KernelSeriesNotCovered {
            modules,
            series,
            detail,
            removal: format!(
                "Version {from} was taken out first, and nothing of version {} was laid down",
                laid.version
            ),
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::admit::test_support as catalog_bench;
    use crate::catalog::build::test_support as published;
    use crate::catalog::load::{load, LoadRequest};
    use crate::catalog::reader::read_catalog;
    use crate::core::discovery::{discover, SourceSpec, Trust, SYSTEM_DROPLETS_DIR};
    use crate::core::edition::Edition;
    use crate::core::hardware::{CpuInfo, DmiInfo, Hardware, PciDevice};
    use crate::core::resolver::ExclusionReason;
    use crate::core::system::SystemUpdates;
    use crate::core::types::{PackageName, PciClass, PciDeviceId, PciVendorId};
    use crate::engine::atomic_write::{OwnerPolicy, STAGING_DIR};
    use crate::engine::disable::{disable_droplet, undo, undo_plan, PackageRemoval};
    use crate::engine::journal::JOURNAL_FILE;
    use crate::engine::patcher;
    use crate::engine::plan::{plan, plan_with_updates, DropletAction};
    use crate::engine::state::{AppliedFile, AppliedPatch, DisableLeft, DropletStatus};
    use crate::test_dirs::scratch;
    use hyprnux_settings_attest::ids::UnixTime;
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::path::PathBuf;
    use tempfile::TempDir;
    use walkdir::WalkDir;

    const HEAD: &str = "version: 1\ndescription: \"test\"\n\
                        selectors:\n  - type: pci\n    vendor: \"8086\"\n";

    /// A test root: the engine's folders, the system droplet folder and a
    /// local droplet folder, all `0755`, owned by the user running the tests.
    struct Bench {
        dir: TempDir,
        uid: u32,
    }

    impl Bench {
        fn new() -> Self {
            let dir = scratch("install-");
            for part in [
                "etc/hyprnux/droplets",
                "etc/hyprnux/hyprland.d",
                SYSTEM_DROPLETS_DIR,
                "var/local/official",
                "home/local",
            ] {
                fs::create_dir_all(dir.path().join(part)).unwrap();
            }
            for entry in WalkDir::new(dir.path()).min_depth(1) {
                let entry = entry.unwrap();
                fs::set_permissions(entry.path(), Permissions::from_mode(0o755)).unwrap();
            }
            let uid = fs::metadata(dir.path()).unwrap().uid();
            Self { dir, uid }
        }

        fn trust(&self) -> Trust {
            Trust {
                owners: vec![self.uid],
            }
        }

        fn writer(&self) -> Writer {
            Writer::with_root(self.dir.path(), OwnerPolicy::with_uid(self.uid))
        }

        /// Writes `<base>/<name>/droplet.yaml` and its `extra` files.
        fn droplet(&self, base: &str, name: &str, tail: &str, extra: &[(&str, &[u8])]) -> PathBuf {
            self.droplet_at(base, name, 1, tail, extra)
        }

        /// [`Bench::droplet`] at `version`.
        fn droplet_at(
            &self,
            base: &str,
            name: &str,
            version: u32,
            tail: &str,
            extra: &[(&str, &[u8])],
        ) -> PathBuf {
            let folder = self.dir.path().join(base).join(name);
            fs::create_dir(&folder).unwrap();
            fs::set_permissions(&folder, Permissions::from_mode(0o755)).unwrap();
            let head = HEAD.replacen("version: 1", &format!("version: {version}"), 1);
            fs::write(
                folder.join("droplet.yaml"),
                format!("name: {name}\n{head}{tail}"),
            )
            .unwrap();
            for (rel, body) in extra {
                let path = folder.join(rel);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::set_permissions(path.parent().unwrap(), Permissions::from_mode(0o755)).unwrap();
                fs::write(&path, body).unwrap();
            }
            folder
        }

        fn system(&self, name: &str, tail: &str) -> PathBuf {
            self.droplet(SYSTEM_DROPLETS_DIR, name, tail, &[])
        }

        /// The system droplet `name` as its package ships it at `version`:
        /// the folder of an earlier version is replaced.
        fn ship(&self, name: &str, version: u32, tail: &str, extra: &[(&str, &[u8])]) {
            let folder = self.dir.path().join(SYSTEM_DROPLETS_DIR).join(name);
            if folder.exists() {
                fs::remove_dir_all(&folder).unwrap();
            }
            self.droplet_at(SYSTEM_DROPLETS_DIR, name, version, tail, extra);
        }

        fn journal_exists(&self) -> bool {
            fs::symlink_metadata(self.dir.path().join(JOURNAL_FILE.trim_start_matches('/'))).is_ok()
        }

        fn staging_names(&self) -> Vec<String> {
            match fs::read_dir(self.dir.path().join(STAGING_DIR.trim_start_matches('/'))) {
                Ok(entries) => entries
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect(),
                Err(_) => Vec::new(),
            }
        }

        fn discover(&self, with_others: bool) -> Discovery {
            let mut specs = vec![SourceSpec::system(self.dir.path(), self.trust())];
            if with_others {
                specs.push(SourceSpec::dir(
                    self.dir.path().join("var/local/official"),
                    self.trust(),
                ));
            }
            discover(&specs)
        }

        /// Every entry under the root but the engine's own folder.
        fn tree(&self) -> Vec<String> {
            WalkDir::new(self.dir.path())
                .sort_by_file_name()
                .into_iter()
                .map(|e| e.unwrap())
                .filter(|e| {
                    !e.path()
                        .strip_prefix(self.dir.path())
                        .unwrap()
                        .starts_with("etc/hyprnux/droplets")
                })
                .map(|e| {
                    let meta = fs::symlink_metadata(e.path()).unwrap();
                    let size = if meta.is_file() { meta.len() } else { 0 };
                    format!("{} {:o} {size}", e.path().display(), meta.mode())
                })
                .collect()
        }

        fn state(&self) -> State {
            State::load_under(self.dir.path(), &[self.uid]).unwrap()
        }
    }

    fn hardware() -> Hardware {
        Hardware {
            pci_devices: vec![PciDevice {
                slot: "0000:00:05.0".to_string(),
                vendor: PciVendorId::new("8086".to_string()).unwrap(),
                device: PciDeviceId::new("7d19".to_string()).unwrap(),
                class: PciClass::new("0480".to_string()).unwrap(),
            }],
            acpi_devices: Vec::new(),
            fingerprint_reader: false,
            dmi: DmiInfo {
                sys_vendor: String::new(),
                product_name: String::new(),
                product_version: String::new(),
                product_family: String::new(),
                bios_version: String::new(),
            },
            cpu: CpuInfo {
                vendor_id: String::new(),
                family: 0,
                model: 0,
                model_name: String::new(),
            },
        }
    }

    fn facts(installed: Result<&[&str], &str>) -> SystemFacts {
        SystemFacts {
            kernels: Ok(Vec::new()),
            packages: installed
                .map(|names| names.iter().map(|n| n.to_string()).collect::<BTreeSet<_>>())
                .map_err(str::to_string),
            notes: Vec::new(),
        }
    }

    /// A package step that records each call, keeps the set of installed
    /// names, and adds every name not installed yet.
    #[derive(Default)]
    struct FakePacman {
        calls: RefCell<Vec<Vec<String>>>,
        fail_on: Option<&'static str>,
        /// The failure of `fail_on` says a signal was noted while pacman ran.
        interrupt: bool,
        /// A removal that names this package fails (pacman -R refuses).
        fail_remove_on: Option<&'static str>,
        /// Any removal takes this folder away first (a kernel that goes
        /// with the packages of the old version).
        drop_on_remove: Option<PathBuf>,
        installed: RefCell<BTreeSet<String>>,
        removed: RefCell<Vec<Vec<String>>>,
        /// The names of each reinstall asked for.
        reinstalled: RefCell<Vec<Vec<String>>>,
        /// The `modules.dep` that gets the line of a built module when a
        /// reinstall runs: the DKMS hook of the package.
        builds_on_reinstall: RefCell<Option<PathBuf>>,
        /// Any reinstall fails (pacman -S refuses), after it is noted and
        /// before the DKMS hook builds anything.
        fail_reinstall: bool,
    }

    impl PackageStep for FakePacman {
        fn install(&self, names: &[PackageName]) -> Result<Vec<PackageName>, DropletError> {
            let names_text: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            self.calls.borrow_mut().push(names_text.clone());
            if self
                .fail_on
                .is_some_and(|bad| names_text.iter().any(|n| n == bad))
            {
                let status = if self.interrupt {
                    "exit status: 1; signal 15 noted while it ran"
                } else {
                    "exit status: 1"
                };
                return Err(DropletError::PacmanFailed {
                    action: "-S",
                    status: status.to_string(),
                    outcome: "nothing added".to_string(),
                });
            }
            let mut installed = self.installed.borrow_mut();
            Ok(names
                .iter()
                .filter(|name| installed.insert(name.to_string()))
                .cloned()
                .collect())
        }

        fn reinstall(&self, names: &[PackageName]) -> Result<(), DropletError> {
            let names_text: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            self.reinstalled.borrow_mut().push(names_text);
            if self.fail_reinstall {
                return Err(DropletError::PacmanFailed {
                    action: "-S",
                    status: "exit status: 1".to_string(),
                    outcome: "nothing was added, so nothing is rolled back".to_string(),
                });
            }
            if let Some(dep) = &*self.builds_on_reinstall.borrow() {
                fs::write(dep, BUILT_DEP).unwrap();
            }
            Ok(())
        }
    }

    impl PackageRemoval for FakePacman {
        fn remove(&self, names: &[PackageName]) -> Result<Vec<PackageName>, DropletError> {
            let names_text: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            self.removed.borrow_mut().push(names_text.clone());
            if let Some(dir) = &self.drop_on_remove {
                fs::remove_dir_all(dir).unwrap();
            }
            if self
                .fail_remove_on
                .is_some_and(|bad| names_text.iter().any(|n| n == bad))
            {
                return Err(DropletError::PacmanFailed {
                    action: "-R",
                    status: "exit status: 1".to_string(),
                    outcome: "nothing removed".to_string(),
                });
            }
            let mut installed = self.installed.borrow_mut();
            for name in &names_text {
                installed.remove(name);
            }
            Ok(Vec::new())
        }
    }

    fn step_names(plan: &Plan) -> Vec<&str> {
        plan.steps.iter().map(|s| s.name.as_str()).collect()
    }

    fn applied_names(outcome: &InstallOutcome) -> Vec<String> {
        outcome.applied.iter().map(|a| a.name.to_string()).collect()
    }

    struct Run {
        lock: RunLock,
        state: State,
    }

    fn start(bench: &Bench, writer: &Writer) -> Run {
        let lock = writer.lock().unwrap();
        Run {
            lock,
            state: bench.state(),
        }
    }

    // The real install applies exactly the steps of the plan the
    // dry run prints, in the same order, and records each one.
    #[test]
    fn test_real_install_applies_the_plan_steps_in_order() {
        let b = Bench::new();
        b.system("c-base", "packages:\n  install: [t-base]\n");
        b.system(
            "a-tools",
            "requires: [c-base]\npackages:\n  install: [t-tools]\n",
        );
        b.system("b-data", "packages:\n  install: [t-data, t-present]\n");
        let discovery = b.discover(false);
        let system = facts(Ok(&["t-present"]));
        let w = b.writer();
        let mut run = start(&b, &w);
        let plan = plan(
            &discovery,
            &hardware(),
            &system,
            &run.state,
            Edition::Community,
        )
        .unwrap();
        assert_eq!(step_names(&plan), ["b-data", "c-base", "a-tools"]);

        let pacman = FakePacman::default();
        let outcome = install(
            &w,
            &run.lock,
            &mut run.state,
            &plan,
            &discovery,
            &system,
            &pacman,
        )
        .unwrap();
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(applied_names(&outcome), step_names(&plan));
        assert_eq!(
            *pacman.calls.borrow(),
            [vec!["t-data", "t-present"], vec!["t-base"], vec!["t-tools"]]
        );
        // No droplet asks for a DKMS module: nothing is installed again.
        assert!(pacman.reinstalled.borrow().is_empty());
        let state = b.state();
        for name in step_names(&plan) {
            let recorded = state
                .applied_droplets
                .iter()
                .find(|d| d.name.as_str() == name)
                .unwrap();
            assert_eq!(recorded.repo, "system");
            assert_eq!(recorded.status, DropletStatus::Applied);
        }
    }

    // A local droplet next to the system one is listed excluded by
    // the plan, never applied; its packages never reach pacman. The system
    // copy is applied.
    #[test]
    fn test_local_droplet_listed_never_applied() {
        let b = Bench::new();
        b.system("cam", "packages:\n  install: [t-cam]\n");
        b.droplet(
            "var/local/official",
            "localcam",
            "packages:\n  install: [t-local-only]\n",
            &[],
        );
        let discovery = b.discover(true);
        assert_eq!(discovery.droplets.len(), 2, "{:?}", discovery.issues);
        let system = facts(Ok(&[]));
        let w = b.writer();
        let mut run = start(&b, &w);
        let plan = plan(
            &discovery,
            &hardware(),
            &system,
            &run.state,
            Edition::Community,
        )
        .unwrap();
        assert_eq!(step_names(&plan), ["cam"]);
        assert!(plan
            .result
            .excluded
            .iter()
            .any(|e| e.name.as_str() == "localcam"
                && e.reason
                    == ExclusionReason::NonSystemSource {
                        source: "local".to_string()
                    }));

        let pacman = FakePacman::default();
        let outcome = install(
            &w,
            &run.lock,
            &mut run.state,
            &plan,
            &discovery,
            &system,
            &pacman,
        )
        .unwrap();
        assert_eq!(applied_names(&outcome), ["cam"]);
        assert_eq!(*pacman.calls.borrow(), [vec!["t-cam"]]);
        assert!(!b
            .state()
            .is_applied(&DropletName::new("localcam".to_string()).unwrap()));
    }

    // A plan whose step is not a system droplet (a `--droplets-dir`
    // preview, a local droplet) is refused whole by the real install, before
    // anything is written or installed.
    #[test]
    fn test_non_system_step_refused_nothing_written() {
        let b = Bench::new();
        b.droplet(
            "home/local",
            "local",
            "packages:\n  install: [t-local]\n",
            &[],
        );
        let discovery = discover(&[SourceSpec::dir(b.dir.path().join("home/local"), b.trust())]);
        let system = facts(Ok(&[]));
        let w = b.writer();
        let mut run = start(&b, &w);
        // A folder read alone is a preview: it is planned.
        let plan = plan(
            &discovery,
            &hardware(),
            &system,
            &run.state,
            Edition::Community,
        )
        .unwrap();
        assert_eq!(step_names(&plan), ["local"]);
        let before = b.tree();

        let pacman = FakePacman::default();
        let error = install(
            &w,
            &run.lock,
            &mut run.state,
            &plan,
            &discovery,
            &system,
            &pacman,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            error,
            "droplet 'local' comes from a non-system source (local): it is listed, never \
             applied: nothing is installed"
        );
        assert!(pacman.calls.borrow().is_empty());
        assert_eq!(b.tree(), before);
        assert!(b.state().applied_droplets.is_empty());
    }

    // A local folder read first and applied (`local_apply`)
    // wins over the system copy of the same name; the real install applies
    // the local copy and the state records its folder.
    #[test]
    fn test_local_applied_wins_and_records_its_folder() {
        let b = Bench::new();
        b.system("cam", "packages:\n  install: [t-sys]\n");
        let folder = b.droplet(
            "home/local",
            "cam",
            "packages:\n  install: [t-local]\n",
            &[],
        );
        let discovery = discover(&[
            SourceSpec::dir(b.dir.path().join("home/local"), b.trust()).applied(),
            SourceSpec::system(b.dir.path(), b.trust()),
        ]);
        assert_eq!(discovery.droplets.len(), 1);
        assert!(discovery.droplets[0].is_local_applied());
        let system = facts(Ok(&[]));
        let w = b.writer();
        let mut run = start(&b, &w);
        let plan = plan(
            &discovery,
            &hardware(),
            &system,
            &run.state,
            Edition::Community,
        )
        .unwrap();
        assert_eq!(step_names(&plan), ["cam"]);

        let pacman = FakePacman::default();
        let outcome = install(
            &w,
            &run.lock,
            &mut run.state,
            &plan,
            &discovery,
            &system,
            &pacman,
        )
        .unwrap();
        assert_eq!(applied_names(&outcome), ["cam"]);
        assert_eq!(*pacman.calls.borrow(), [vec!["t-local"]]);
        let state = b.state();
        assert_eq!(
            state.applied_droplets[0].repo,
            format!("local:{}", folder.display())
        );
    }

    // The pacman database cannot be read → a droplet with
    // packages is refused, pacman never started, nothing written.
    #[test]
    fn test_unreadable_package_db_refuses_droplet_with_packages() {
        let b = Bench::new();
        b.system("plain", "");
        b.system("cam", "packages:\n  install: [t-cam]\n");
        let discovery = b.discover(false);
        let system = facts(Err("no local database"));
        let w = b.writer();
        let mut run = start(&b, &w);
        let plan = plan(
            &discovery,
            &hardware(),
            &system,
            &run.state,
            Edition::Community,
        )
        .unwrap();
        assert!(!plan.packages_known);
        let before = b.tree();

        let pacman = FakePacman::default();
        let error = install(
            &w,
            &run.lock,
            &mut run.state,
            &plan,
            &discovery,
            &system,
            &pacman,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("the pacman database cannot be read") && error.contains("'cam'"),
            "{error}"
        );
        assert!(pacman.calls.borrow().is_empty());
        assert_eq!(b.tree(), before);
        assert!(b.state().applied_droplets.is_empty());
    }

    // A kernel too old excludes the droplet from the plan, so
    // from the real install too: nothing applied.
    #[test]
    fn test_kernel_too_old_excluded_on_both_sides() {
        let b = Bench::new();
        b.system(
            "cam",
            "conditions:\n  kernel:\n    min: \"6.0\"\npackages:\n  install: [t-cam]\n",
        );
        let discovery = b.discover(false);
        let system = facts(Ok(&[]));
        let w = b.writer();
        let mut run = start(&b, &w);
        let plan = plan(
            &discovery,
            &hardware(),
            &system,
            &run.state,
            Edition::Community,
        )
        .unwrap();
        assert!(plan.steps.is_empty());
        assert!(matches!(
            plan.result.excluded[0].reason,
            ExclusionReason::KernelTooOld { .. }
        ));
        let pacman = FakePacman::default();
        let outcome = install(
            &w,
            &run.lock,
            &mut run.state,
            &plan,
            &discovery,
            &system,
            &pacman,
        )
        .unwrap();
        assert!(outcome.applied.is_empty() && outcome.failed.is_empty());
        assert!(pacman.calls.borrow().is_empty());
    }

    // Facts on which the droplet's checks do not pass (here the
    // package database turned unreadable) refuse the planned step, before
    // anything is written.
    #[test]
    fn test_unchecked_verdict_refused_nothing_written() {
        let b = Bench::new();
        b.system("cam", "packages:\n  absent: [t-old-dkms]\n");
        let discovery = b.discover(false);
        let w = b.writer();
        let mut run = start(&b, &w);
        let plan = plan(
            &discovery,
            &hardware(),
            &facts(Ok(&[])),
            &run.state,
            Edition::Community,
        )
        .unwrap();
        assert_eq!(step_names(&plan), ["cam"]);
        let before = b.tree();

        for bad in [facts(Err("unreadable")), facts(Ok(&["t-old-dkms"]))] {
            let pacman = FakePacman::default();
            let error = install(
                &w,
                &run.lock,
                &mut run.state,
                &plan,
                &discovery,
                &bad,
                &pacman,
            )
            .unwrap_err()
            .to_string();
            assert_eq!(
                error,
                "droplet 'cam' needs checks that did not pass in this run: nothing is installed"
            );
            assert!(pacman.calls.borrow().is_empty());
        }
        assert_eq!(b.tree(), before);
        assert!(b.state().applied_droplets.is_empty());
    }

    // The droplet.yaml changed after the plan → refused before any
    // write; the packages never reach pacman.
    #[test]
    fn test_yaml_changed_since_the_plan_refused() {
        let b = Bench::new();
        let folder = b.system("cam", "packages:\n  install: [t-cam]\n");
        let discovery = b.discover(false);
        let system = facts(Ok(&[]));
        let w = b.writer();
        let mut run = start(&b, &w);
        let plan = plan(
            &discovery,
            &hardware(),
            &system,
            &run.state,
            Edition::Community,
        )
        .unwrap();
        fs::write(
            folder.join("droplet.yaml"),
            format!("name: cam\n{HEAD}packages:\n  install: [t-other]\n"),
        )
        .unwrap();
        let before = b.tree();

        let pacman = FakePacman::default();
        let error = install(
            &w,
            &run.lock,
            &mut run.state,
            &plan,
            &discovery,
            &system,
            &pacman,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("changed since the plan"), "{error}");
        assert!(pacman.calls.borrow().is_empty());
        assert_eq!(b.tree(), before);
        assert!(b.state().applied_droplets.is_empty());
    }

    const WITH_PAYLOADS: &str = "patches:\n  /etc/hyprnux/hyprland.d/40-droplet-cam.lua:\n    \
                                 mode: append\n    file: patches/p.lua\n\
                                 files:\n  - source: files/x.yaml\n    \
                                 target: /etc/libcamera/ipa/simple/x.yaml\n";

    fn payload_droplet(b: &Bench) -> PathBuf {
        b.droplet(
            SYSTEM_DROPLETS_DIR,
            "cam",
            WITH_PAYLOADS,
            &[
                ("patches/p.lua", b"x = 1\n"),
                ("files/x.yaml", b"version: 1\n"),
            ],
        )
    }

    // The payloads are read from the folder the yaml was read from,
    // and the buffers read are the ones handed on to be written.
    #[test]
    fn test_prepare_reads_each_payload_from_the_open_folder() {
        let b = Bench::new();
        let folder = payload_droplet(&b);
        let discovery = b.discover(false);
        // The folder moved after discovery: the payload comes from the
        // folder opened then, never from the path.
        let moved = b.dir.path().join("moved");
        fs::rename(&folder, &moved).unwrap();
        let selected: Vec<_> = discovery.droplets.iter().collect();
        let writes = prepare(&selected).unwrap();
        assert_eq!(writes[0].patches[0].content, b"x = 1\n");
        assert_eq!(writes[0].files[0].content, b"version: 1\n");
        assert_eq!(writes[0].repo, "system");
        assert_eq!(writes[0].source_sha256, None);
    }

    // A payload turned into a link, or a yaml changed, after the
    // plan → refused before any write.
    #[test]
    fn test_payload_or_yaml_changed_after_the_plan_refused() {
        let b = Bench::new();
        let folder = payload_droplet(&b);
        let discovery = b.discover(false);
        fs::write(b.dir.path().join("secret"), b"root only\n").unwrap();
        fs::remove_file(folder.join("files/x.yaml")).unwrap();
        symlink(b.dir.path().join("secret"), folder.join("files/x.yaml")).unwrap();
        let selected: Vec<_> = discovery.droplets.iter().collect();
        let error = prepare(&selected).unwrap_err().to_string();
        assert!(
            error.contains("files/x.yaml") && error.contains("link"),
            "{error}"
        );

        let b = Bench::new();
        let folder = payload_droplet(&b);
        let discovery = b.discover(false);
        let yaml = fs::read_to_string(folder.join("droplet.yaml")).unwrap();
        fs::write(folder.join("droplet.yaml"), format!("{yaml}# changed\n")).unwrap();
        let selected: Vec<_> = discovery.droplets.iter().collect();
        let error = prepare(&selected).unwrap_err().to_string();
        assert!(error.contains("changed since the plan"), "{error}");
    }

    // A planned droplet with patches and
    // files is applied by the real install, its patch and file written.
    #[test]
    fn test_planned_droplet_with_payloads_applied() {
        let b = Bench::new();
        payload_droplet(&b);
        let discovery = b.discover(false);
        let system = facts(Ok(&[]));
        let w = b.writer();
        let mut run = start(&b, &w);
        let plan = plan(
            &discovery,
            &hardware(),
            &system,
            &run.state,
            Edition::Community,
        )
        .unwrap();
        assert_eq!(step_names(&plan), ["cam"]);
        let pacman = FakePacman::default();
        let outcome = install(
            &w,
            &run.lock,
            &mut run.state,
            &plan,
            &discovery,
            &system,
            &pacman,
        )
        .unwrap();
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(
            fs::read_to_string(
                b.dir
                    .path()
                    .join("etc/hyprnux/hyprland.d/40-droplet-cam.lua")
            )
            .unwrap(),
            "-- >>> DROPLET:cam:BEGIN\nx = 1\n-- <<< DROPLET:cam:END\n"
        );
        assert_eq!(
            fs::read(b.dir.path().join("etc/libcamera/ipa/simple/x.yaml")).unwrap(),
            b"version: 1\n"
        );
    }

    /// A system droplet `cam` with a patch, a whole file under a folder
    /// to create, and two packages, the second already installed.
    fn full_droplet(b: &Bench) {
        b.droplet(
            SYSTEM_DROPLETS_DIR,
            "cam",
            &format!("{WITH_PAYLOADS}packages:\n  install: [t-cam, t-present]\n"),
            &[
                ("patches/p.lua", b"x = 1\n"),
                ("files/x.yaml", b"version: 1\n"),
            ],
        );
        b.system("base", "packages:\n  install: [t-base]\n");
    }

    /// Plans and installs everything on the bench, as `install` does.
    fn install_all(b: &Bench, w: &Writer, run: &mut Run, pacman: &FakePacman) {
        let discovery = b.discover(false);
        let system = facts(Ok(&["t-present"]));
        let plan = plan(
            &discovery,
            &hardware(),
            &system,
            &run.state,
            Edition::Community,
        )
        .unwrap();
        assert_eq!(step_names(&plan), ["base", "cam"]);
        let outcome = install(
            w,
            &run.lock,
            &mut run.state,
            &plan,
            &discovery,
            &system,
            pacman,
        )
        .unwrap();
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
    }

    // Install then undo → the tree and the packages of before. The
    // package installed before the install stays; the history ends with
    // the undo, so a second undo has nothing to undo.
    #[test]
    fn test_install_then_undo_gives_back_the_tree_and_packages() {
        let b = Bench::new();
        full_droplet(&b);
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        pacman
            .installed
            .borrow_mut()
            .insert("t-present".to_string());
        let tree_before = b.tree();
        let packages_before = pacman.installed.borrow().clone();

        install_all(&b, &w, &mut run, &pacman);
        assert_ne!(b.tree(), tree_before);
        let cam = run
            .state
            .get_droplet(&DropletName::new("cam".to_string()).unwrap())
            .unwrap()
            .clone();
        assert_eq!(
            cam.packages_added,
            [PackageName::new("t-cam".to_string()).unwrap()]
        );
        // /etc/libcamera, its ipa folder and ipa/simple: all three created.
        assert_eq!(cam.dirs.len(), 3, "{:?}", cam.dirs);

        let plan = undo_plan(&run.state).unwrap();
        let names: Vec<&str> = plan.droplets.iter().map(|d| d.as_str()).collect();
        assert_eq!(names, ["cam", "base"]);
        let done = undo(&w, &run.lock, &mut run.state, &plan, &pacman).unwrap();
        assert_eq!(done.reverted.len(), 2);

        assert_eq!(b.tree(), tree_before);
        assert_eq!(*pacman.installed.borrow(), packages_before);
        assert_eq!(*pacman.removed.borrow(), [vec!["t-cam"], vec!["t-base"]]);
        let state = b.state();
        assert!(state.applied_droplets.is_empty());
        assert_eq!(state.history.last().unwrap().operation, "undo");
        assert!(matches!(
            undo_plan(&state),
            Err(DropletError::NothingToUndo)
        ));
    }

    // A file changed since the install is kept by undo: its
    // droplet stays partial with that file, its folder and its packages;
    // the rest of the install is undone, and undo says what was kept.
    #[test]
    fn test_undo_keeps_a_changed_file_partial() {
        let b = Bench::new();
        full_droplet(&b);
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        install_all(&b, &w, &mut run, &pacman);
        let file = b.dir.path().join("etc/libcamera/ipa/simple/x.yaml");
        fs::write(&file, b"version: 2\n").unwrap();

        let plan = undo_plan(&run.state).unwrap();
        let error = undo(&w, &run.lock, &mut run.state, &plan, &pacman).unwrap_err();
        let text = error.to_string();
        assert!(
            matches!(error, DropletError::UndoIncomplete { .. }),
            "{text}"
        );
        assert!(text.contains("/etc/libcamera/ipa/simple/x.yaml"), "{text}");
        assert!(text.contains("changed since the install"), "{text}");
        assert_eq!(fs::read(&file).unwrap(), b"version: 2\n");
        assert!(!b
            .dir
            .path()
            .join("etc/hyprnux/hyprland.d/40-droplet-cam.lua")
            .exists());

        let state = b.state();
        let names: Vec<&str> = state
            .applied_droplets
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(names, ["cam"]);
        let cam = &state.applied_droplets[0];
        assert_eq!(cam.status, DropletStatus::Partial);
        assert_eq!(cam.files.len(), 1);
        assert!(cam.patches.is_empty());
        assert_eq!(*pacman.removed.borrow(), [vec!["t-base"]]);
        assert!(pacman.installed.borrow().contains("t-cam"));
        assert_eq!(state.history.last().unwrap().operation, "install");
    }

    // Two droplets of the same name stop the install.
    #[test]
    fn test_duplicate_name_refused() {
        let b = Bench::new();
        b.system("cam", "");
        let mut discovery = b.discover(false);
        let system = facts(Ok(&[]));
        let w = b.writer();
        let run = start(&b, &w);
        let plan = plan(
            &discovery,
            &hardware(),
            &system,
            &run.state,
            Edition::Community,
        )
        .unwrap();
        discovery.droplets.push(discovery.droplets[0].clone());
        let error = select_for_install(&plan, &discovery, &system)
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "droplet 'cam' is found more than once: nothing is installed"
        );
    }

    fn failed_names(outcome: &InstallOutcome) -> Vec<String> {
        outcome.failed.iter().map(|(n, _)| n.to_string()).collect()
    }

    fn state_names(b: &Bench) -> Vec<String> {
        let mut names: Vec<String> = b
            .state()
            .applied_droplets
            .iter()
            .map(|d| d.name.to_string())
            .collect();
        names.sort();
        names
    }

    /// `kernel.dkms_built` for series 7.3 on a test root with no kernel at
    /// all: the droplet fails before pacman, as on a 7.4-only machine.
    const NEEDS_7_3: &str = "kernel:\n  dkms_built:\n    series: \"7.3\"\n    modules: [hm1092]\n";

    /// What DKMS leaves in `modules.dep` once `hm1092` is built.
    const BUILT_DEP: &str = "updates/dkms/hm1092.ko.zst:\n";

    /// A bootable kernel of the bench root with `dep` as its `modules.dep`;
    /// returns that file.
    fn put_kernel(b: &Bench, release: &str, dep: &str) -> PathBuf {
        let kernel = b.dir.path().join(system::MODULES_DIR).join(release);
        fs::create_dir_all(&kernel).unwrap();
        fs::write(kernel.join(system::KERNEL_IMAGE), "").unwrap();
        fs::write(kernel.join("modules.dep"), dep).unwrap();
        fs::write(kernel.join("modules.builtin"), "").unwrap();
        kernel.join("modules.dep")
    }

    // A failure does not stop the install. The droplet that
    // failed is rolled back, the ones before it stay applied, and the ones
    // after it that do not need it are applied all the same.
    #[test]
    fn test_failure_does_not_stop_the_independent_droplets() {
        let b = Bench::new();
        b.system("a", "packages:\n  install: [t-a]\n");
        b.system("b", "packages:\n  install: [t-bad]\n");
        b.system("c", "packages:\n  install: [t-c]\n");
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman {
            fail_on: Some("t-bad"),
            ..FakePacman::default()
        };
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(step_names(&planned), ["a", "b", "c"]);
        assert_eq!(applied_names(&outcome), ["a", "c"]);
        assert_eq!(failed_names(&outcome), ["b"]);
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert_eq!(pacman.calls.borrow().len(), 3);
        assert!(!pacman.installed.borrow().contains("t-bad"));
        assert_eq!(state_names(&b), ["a", "c"]);
        assert!(!b.journal_exists());
    }

    // The droplets that require a failed one are skipped and
    // named with it, a chain of them whole (c requires the failed b, d
    // requires c); the ones that need only an applied droplet go on (e
    // requires a). Nothing of a skipped droplet reaches pacman.
    #[test]
    fn test_dependants_of_a_failed_droplet_are_skipped_and_named() {
        let b = Bench::new();
        b.system("a", "packages:\n  install: [t-a]\n");
        b.system("b", "packages:\n  install: [t-bad]\n");
        b.system("c", "requires: [b]\npackages:\n  install: [t-c]\n");
        b.system("d", "requires: [c]\npackages:\n  install: [t-d]\n");
        b.system("e", "requires: [a]\npackages:\n  install: [t-e]\n");
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman {
            fail_on: Some("t-bad"),
            ..FakePacman::default()
        };
        let (_, outcome) = plan_install(&b, &w, &mut run, &pacman);
        let mut applied = applied_names(&outcome);
        applied.sort();
        assert_eq!(applied, ["a", "e"]);
        assert_eq!(failed_names(&outcome), ["b"]);
        let skipped: Vec<(&str, &str)> = outcome
            .skipped
            .iter()
            .map(|s| (s.name.as_str(), s.why.as_str()))
            .collect();
        assert_eq!(
            skipped,
            [
                ("c", "it requires b (failed in this run)"),
                ("d", "it requires c (not tried)"),
            ]
        );
        let mut calls: Vec<String> = pacman.calls.borrow().iter().map(|c| c.join(" ")).collect();
        calls.sort();
        assert_eq!(calls, ["t-a", "t-bad", "t-e"]);
        assert_eq!(state_names(&b), ["a", "e"]);
        assert!(!b.journal_exists());
    }

    /// The droplets an observer was told about, with the counts.
    #[derive(Default)]
    struct Told(Vec<(String, usize, usize)>);

    impl Progress for Told {
        fn droplet_done(&mut self, name: &DropletName, done: usize, total: usize) {
            self.0.push((name.to_string(), done, total));
        }
    }

    // The observer is told each droplet once, in the plan's order, whether it
    // was applied (a), failed (b) or skipped (c requires the failed b), and
    // the count reaches the total.
    #[test]
    fn test_install_observed_counts_applied_failed_and_skipped() {
        let b = Bench::new();
        b.system("a", "packages:\n  install: [t-a]\n");
        b.system("b", "packages:\n  install: [t-bad]\n");
        b.system("c", "requires: [b]\npackages:\n  install: [t-c]\n");
        b.system("d", "packages:\n  install: [t-d]\n");
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman {
            fail_on: Some("t-bad"),
            ..FakePacman::default()
        };
        let discovery = b.discover(false);
        let system = facts(Ok(&[]));
        let planned = plan(
            &discovery,
            &hardware(),
            &system,
            &run.state,
            Edition::Community,
        )
        .unwrap();
        let mut told = Told::default();
        let outcome = install_observed(
            &w,
            &run.lock,
            &mut run.state,
            &planned,
            &discovery,
            &system,
            &pacman,
            &mut told,
        )
        .unwrap();
        assert_eq!(failed_names(&outcome), ["b"]);
        assert_eq!(outcome.skipped.len(), 1, "{:?}", outcome.skipped);
        let expected: Vec<(String, usize, usize)> = step_names(&planned)
            .iter()
            .enumerate()
            .map(|(at, name)| (name.to_string(), at + 1, 4))
            .collect();
        assert_eq!(expected.len(), 4);
        assert_eq!(told.0, expected);
    }

    // A refused install tells nothing: it wrote nothing either.
    #[test]
    fn test_install_observed_tells_nothing_when_refused() {
        let b = Bench::new();
        b.system("a", "packages:\n  install: [t-a]\n");
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        let mut discovery = b.discover(false);
        let system = facts(Ok(&[]));
        let planned = plan(
            &discovery,
            &hardware(),
            &system,
            &run.state,
            Edition::Community,
        )
        .unwrap();
        discovery.droplets.push(discovery.droplets[0].clone());
        let mut told = Told::default();
        let result = install_observed(
            &w,
            &run.lock,
            &mut run.state,
            &planned,
            &discovery,
            &system,
            &pacman,
            &mut told,
        );
        assert!(result.is_err());
        assert!(told.0.is_empty());
        assert!(pacman.calls.borrow().is_empty());
    }

    // The first droplet has no kernel of its
    // series (exit 20 for the command), and the next one is still applied.
    // The droplet that requires the first is skipped and named.
    #[test]
    fn test_uncovered_series_does_not_stop_the_next_droplet() {
        let b = Bench::new();
        b.system("a", &format!("{NEEDS_7_3}packages:\n  install: [t-a]\n"));
        b.system("b", "packages:\n  install: [t-b]\n");
        b.system("c", "requires: [a]\npackages:\n  install: [t-c]\n");
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(step_names(&planned), ["a", "b", "c"]);
        assert_eq!(applied_names(&outcome), ["b"]);
        assert_eq!(failed_names(&outcome), ["a"]);
        let (_, error) = outcome.failed.first().unwrap();
        assert!(error.is_kernel_series_not_covered(), "{error:?}");
        assert_eq!(outcome.skipped.len(), 1, "{:?}", outcome.skipped);
        assert_eq!(outcome.skipped[0].name.as_str(), "c");
        assert_eq!(outcome.skipped[0].why, "it requires a (failed in this run)");
        // The uncovered droplet never reached pacman: only b did.
        assert_eq!(*pacman.calls.borrow(), [vec!["t-b"]]);
        assert_eq!(state_names(&b), ["b"]);
        assert!(!b.journal_exists());
    }

    // Every failure of the run is returned, in order, each with
    // its own error: a droplet without a kernel of its series, a droplet
    // pacman refuses, and the one after them applied.
    #[test]
    fn test_several_failures_are_all_returned() {
        let b = Bench::new();
        b.system("a", &format!("{NEEDS_7_3}packages:\n  install: [t-a]\n"));
        b.system("b", "packages:\n  install: [t-bad]\n");
        b.system("c", "packages:\n  install: [t-c]\n");
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman {
            fail_on: Some("t-bad"),
            ..FakePacman::default()
        };
        let (_, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(applied_names(&outcome), ["c"]);
        assert_eq!(failed_names(&outcome), ["a", "b"]);
        assert!(outcome.failed[0].1.is_kernel_series_not_covered());
        assert!(!outcome.failed[1].1.is_kernel_series_not_covered());
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert_eq!(state_names(&b), ["c"]);
    }

    // A failure that leaves its journal on disk (its rollback
    // could not finish) stops the loop: nothing else is written before the
    // next run resumes it, and every droplet after it is skipped and named.
    // The journal is put there by hand: the run that refuses to begin
    // because of it leaves it as it found it, as an unfinished rollback does.
    #[test]
    fn test_a_journal_left_by_a_failure_stops_the_loop() {
        let b = Bench::new();
        b.system("a", "packages:\n  install: [t-a]\n");
        b.system("b", "packages:\n  install: [t-b]\n");
        let journal = b.dir.path().join(JOURNAL_FILE.trim_start_matches('/'));
        fs::write(&journal, b"x: 1\n").unwrap();
        fs::set_permissions(&journal, Permissions::from_mode(0o600)).unwrap();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        let (_, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert!(outcome.applied.is_empty());
        assert_eq!(failed_names(&outcome), ["a"]);
        assert_eq!(outcome.skipped.len(), 1, "{:?}", outcome.skipped);
        assert_eq!(outcome.skipped[0].name.as_str(), "b");
        assert_eq!(
            outcome.skipped[0].why,
            "the run of 'a' left its journal: the next run finishes it first"
        );
        assert!(pacman.calls.borrow().is_empty());
        assert!(b.journal_exists());
        assert!(state_names(&b).is_empty());
    }

    // A failure that is an interruption stops the loop: no other droplet
    // reaches pacman, each is skipped with the reason, and the run still
    // carries the interruption as a failure.
    #[test]
    fn test_an_interruption_starts_no_further_droplet() {
        let b = Bench::new();
        b.system("a", "packages:\n  install: [t-a]\n");
        b.system("b", "packages:\n  install: [t-b]\n");
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman {
            fail_on: Some("t-a"),
            interrupt: true,
            ..FakePacman::default()
        };
        let (_, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert!(outcome.applied.is_empty());
        assert_eq!(failed_names(&outcome), ["a"]);
        assert!(
            is_interruption(&outcome.failed[0].1),
            "{}",
            outcome.failed[0].1
        );
        assert_eq!(outcome.skipped.len(), 1, "{:?}", outcome.skipped);
        assert_eq!(outcome.skipped[0].name.as_str(), "b");
        assert_eq!(
            outcome.skipped[0].why,
            "stopped: the system asked to stop during a package update"
        );
        assert_eq!(*pacman.calls.borrow(), [["t-a"]]);
        assert!(state_names(&b).is_empty());
    }

    // A failure that is no interruption leaves the next independent
    // droplet to run, as before.
    #[test]
    fn test_a_plain_failure_still_lets_the_next_droplet_run() {
        let b = Bench::new();
        b.system("a", "packages:\n  install: [t-a]\n");
        b.system("b", "packages:\n  install: [t-b]\n");
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman {
            fail_on: Some("t-a"),
            ..FakePacman::default()
        };
        let (_, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert!(!is_interruption(&outcome.failed[0].1));
        assert_eq!(failed_names(&outcome), ["a"]);
        assert_eq!(applied_names(&outcome), ["b"]);
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert_eq!(pacman.calls.borrow().len(), 2);
    }

    // A state record whose patch target is relative, or not the
    // droplet's own file, is never written by disable: every file stays
    // as it was, whatever the record says.
    #[test]
    fn test_disable_writes_nothing_to_a_bad_recorded_target() {
        let b = Bench::new();
        let w = b.writer();
        fs::create_dir_all(b.dir.path().join("etc/x")).unwrap();
        fs::write(b.dir.path().join("etc/x/y.lua"), b"keep\n").unwrap();
        let other = b
            .dir
            .path()
            .join("etc/hyprnux/hyprland.d/40-droplet-other.lua");
        fs::write(&other, b"other = 1\n").unwrap();
        for bad in [
            "etc/hyprnux/hyprland.d/40-droplet-cam.lua",
            "/etc/x/y.lua",
            "/etc/hyprnux/hyprland.d/40-droplet-other.lua",
        ] {
            let name = DropletName::new("cam".to_string()).unwrap();
            let mut state = State::new();
            let record: AppliedPatch = serde_yaml::from_str(&format!(
                "target: {bad}\nchecksum: \"{0}\"\ncreated: true\nsha256: \"{0}\"\n",
                "0".repeat(64)
            ))
            .unwrap();
            state.add_droplet(AppliedDroplet {
                name: name.clone(),
                version: 1,
                applied_at: chrono::Utc::now(),
                patches: vec![record],
                packages_added: Vec::new(),
                packages_listed: Vec::new(),
                repo: "system".to_string(),
                source_sha256: None,
                files: Vec::new(),
                dirs: Vec::new(),
                status: DropletStatus::Applied,
                run: String::new(),
            });
            let before = b.tree();
            let applied = state.get_droplet(&name).unwrap().clone();
            let left = DisableLeft {
                patches: patcher::revert_patches(&w, &applied),
                files: Vec::new(),
                dirs: Vec::new(),
            };
            let _ = state.finish_disable(&name, left);
            assert_eq!(b.tree(), before, "{bad}");
        }
        assert_eq!(
            fs::read(b.dir.path().join("etc/x/y.lua")).unwrap(),
            b"keep\n"
        );
        assert_eq!(fs::read(&other).unwrap(), b"other = 1\n");
    }

    // Helpers: the droplet `cam` as its package ships it at each
    // version, and a plan then an install on the bench's state.

    const CAM_PATCH: &str = "etc/hyprnux/hyprland.d/40-droplet-cam.lua";
    const CAM_FILE: &str = "etc/libcamera/ipa/simple/x.yaml";

    fn cam() -> DropletName {
        DropletName::new("cam".to_string()).unwrap()
    }

    /// Package names, sorted, as text.
    fn sorted(names: &[PackageName]) -> Vec<String> {
        let mut text: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        text.sort();
        text
    }

    /// What the patch file of `cam` holds once `version` is laid down.
    fn patch_text(version: u32) -> String {
        format!("-- >>> DROPLET:cam:BEGIN\nx = {version}\n-- <<< DROPLET:cam:END\n")
    }

    /// `cam` at `version`: a patch and a file that say the version, the
    /// package `t-keep` every version lists, `own`, the one only this
    /// version lists, and `more` (more yaml, after the packages).
    fn ship_cam(b: &Bench, version: u32, own: &str, more: &str) {
        let patch = format!("x = {version}\n");
        let file = format!("version: {version}\n");
        b.ship(
            "cam",
            version,
            &format!("{WITH_PAYLOADS}packages:\n  install: [t-keep, {own}]\n{more}"),
            &[
                ("patches/p.lua", patch.as_bytes()),
                ("files/x.yaml", file.as_bytes()),
            ],
        );
    }

    /// The steps of `plan`: name, action, version recorded.
    fn actions(plan: &Plan) -> Vec<(&str, DropletAction, Option<u32>)> {
        plan.steps
            .iter()
            .map(|s| (s.name.as_str(), s.action, s.from_version))
            .collect()
    }

    fn plan_of(b: &Bench, run: &Run) -> Plan {
        plan(
            &b.discover(false),
            &hardware(),
            &facts(Ok(&[])),
            &run.state,
            Edition::Community,
        )
        .unwrap()
    }

    /// Plans on the state of `run` and installs the plan, as `install` does.
    fn plan_install(
        b: &Bench,
        w: &Writer,
        run: &mut Run,
        pacman: &FakePacman,
    ) -> (Plan, InstallOutcome) {
        plan_install_found(&b.discover(false), w, run, pacman)
    }

    /// [`plan_install`] on the droplets `discovery` found.
    fn plan_install_found(
        discovery: &Discovery,
        w: &Writer,
        run: &mut Run,
        pacman: &FakePacman,
    ) -> (Plan, InstallOutcome) {
        let system = facts(Ok(&[]));
        let planned = plan(
            discovery,
            &hardware(),
            &system,
            &run.state,
            Edition::Community,
        )
        .unwrap();
        let outcome = install(
            w,
            &run.lock,
            &mut run.state,
            &planned,
            discovery,
            &system,
            pacman,
        )
        .unwrap();
        (planned, outcome)
    }

    // The plan reads the record. Nothing recorded installs; a whole
    // record of the shipped version is left alone; another version is an
    // upgrade or a downgrade, whichever way the numbers go; a partial record
    // is a repair, at the shipped version and at another.
    #[test]
    fn test_plan_action_follows_the_record_and_the_shipped_version() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();

        ship_cam(&b, 2, "t-old", "");
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(actions(&planned), [("cam", DropletAction::Install, None)]);
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);

        let planned = plan_of(&b, &run);
        assert!(planned.steps.is_empty());
        assert_eq!(planned.already_applied, ["cam"]);

        ship_cam(&b, 6, "t-new", "");
        let planned = plan_of(&b, &run);
        assert_eq!(
            actions(&planned),
            [("cam", DropletAction::Upgrade, Some(2))]
        );
        assert_eq!(
            (planned.steps[0].version, planned.steps[0].from_version),
            (6, Some(2))
        );
        assert!(planned.already_applied.is_empty());

        ship_cam(&b, 1, "t-old", "");
        let planned = plan_of(&b, &run);
        assert_eq!(
            actions(&planned),
            [("cam", DropletAction::Downgrade, Some(2))]
        );

        let mut partial = run.state.get_droplet(&cam()).unwrap().clone();
        partial.status = DropletStatus::Partial;
        run.state.add_droplet(partial);
        for shipped in [1, 2, 6] {
            ship_cam(&b, shipped, "t-old", "");
            let planned = plan_of(&b, &run);
            assert_eq!(
                actions(&planned),
                [("cam", DropletAction::Repair, Some(2))],
                "shipped {shipped}"
            );
            assert!(planned.already_applied.is_empty());
        }
    }

    // An upgrade takes the old version out by proof and lays the new
    // one down. Its patch and file are the new ones; the package only the old
    // version listed is removed; the one both list stays, and a later disable
    // still removes it. A downgrade goes the same way. The take-out leaves no
    // history entry of its own.
    #[test]
    fn test_upgrade_and_downgrade_replace_files_and_packages() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();

        ship_cam(&b, 1, "t-old", "");
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(actions(&planned), [("cam", DropletAction::Install, None)]);
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(
            sorted(&run.state.get_droplet(&cam()).unwrap().packages_added),
            ["t-keep", "t-old"]
        );

        ship_cam(&b, 2, "t-new", "");
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(
            actions(&planned),
            [("cam", DropletAction::Upgrade, Some(1))]
        );
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(applied_names(&outcome), ["cam"]);
        assert_eq!(outcome.applied[0].version, 2);
        assert!(
            outcome
                .notes
                .iter()
                .any(|n| n.contains("version 1 taken out") && n.contains("t-old")),
            "{:?}",
            outcome.notes
        );
        let now = b.state().get_droplet(&cam()).unwrap().clone();
        assert_eq!((now.version, now.status), (2, DropletStatus::Applied));
        assert_eq!(
            (now.patches.len(), now.files.len(), now.dirs.len()),
            (1, 1, 3)
        );
        assert_eq!(sorted(&now.packages_added), ["t-keep", "t-new"]);
        assert!(now.packages_listed.is_empty());
        assert_eq!(
            fs::read_to_string(b.dir.path().join(CAM_PATCH)).unwrap(),
            patch_text(2)
        );
        assert_eq!(
            fs::read(b.dir.path().join(CAM_FILE)).unwrap(),
            b"version: 2\n"
        );
        assert_eq!(*pacman.removed.borrow(), [vec!["t-old"]]);
        assert_eq!(
            *pacman.calls.borrow(),
            [vec!["t-keep", "t-old"], vec!["t-keep", "t-new"]]
        );
        assert_eq!(
            *pacman.installed.borrow(),
            BTreeSet::from(["t-keep".to_string(), "t-new".to_string()])
        );

        ship_cam(&b, 1, "t-old", "");
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(
            actions(&planned),
            [("cam", DropletAction::Downgrade, Some(2))]
        );
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        let now = b.state().get_droplet(&cam()).unwrap().clone();
        assert_eq!((now.version, now.status), (1, DropletStatus::Applied));
        assert_eq!(sorted(&now.packages_added), ["t-keep", "t-old"]);
        assert_eq!(
            fs::read_to_string(b.dir.path().join(CAM_PATCH)).unwrap(),
            patch_text(1)
        );
        assert_eq!(
            fs::read(b.dir.path().join(CAM_FILE)).unwrap(),
            b"version: 1\n"
        );
        assert_eq!(*pacman.removed.borrow(), [vec!["t-old"], vec!["t-new"]]);

        // No history entry for a removal: three installs, nothing else.
        let operations: Vec<String> = b
            .state()
            .history
            .iter()
            .map(|h| h.operation.clone())
            .collect();
        assert_eq!(operations, ["install", "install", "install"]);

        // The package both versions list is still the droplet's own: a
        // disable removes it with the one the version added.
        disable_droplet(&w, &run.lock, &mut run.state, &cam(), &pacman).unwrap();
        let mut last = pacman.removed.borrow().last().unwrap().clone();
        last.sort();
        assert_eq!(last, ["t-keep", "t-old"]);
        assert!(pacman.installed.borrow().is_empty());
        assert!(b.state().applied_droplets.is_empty());
        assert!(!b.dir.path().join(CAM_PATCH).exists());
        assert!(!b.dir.path().join(CAM_FILE).exists());
        assert!(!b.dir.path().join("etc/libcamera").exists());
    }

    // A file or a patch file of the old version edited by hand is
    // never removed. Nothing of the new version is written, the droplet stays
    // recorded partial with what is left, the error is not the "series" one
    // (exit 1), and its message gives the way out: the file, what to do with
    // it, the command to run again. Once that is done, the repair goes through.
    #[test]
    fn test_edited_file_blocks_with_the_manual_route_then_repair_succeeds() {
        for (edited, left) in [(CAM_FILE, (0, 1)), (CAM_PATCH, (1, 0))] {
            let b = Bench::new();
            let w = b.writer();
            let mut run = start(&b, &w);
            let pacman = FakePacman::default();
            ship_cam(&b, 1, "t-old", "");
            plan_install(&b, &w, &mut run, &pacman);
            let path = b.dir.path().join(edited);
            fs::write(&path, b"mine\n").unwrap();
            ship_cam(&b, 2, "t-new", "");
            let calls = pacman.calls.borrow().len();

            let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
            assert_eq!(
                actions(&planned),
                [("cam", DropletAction::Upgrade, Some(1))]
            );
            assert!(outcome.applied.is_empty(), "{edited}");
            let (name, error) = outcome.failed.first().unwrap();
            assert_eq!(name.as_str(), "cam");
            assert!(
                matches!(error, DropletError::ReplaceBlocked { from: 1, to: 2, .. }),
                "{error:?}"
            );
            assert!(!error.is_kernel_series_not_covered());
            let text = error.to_string();
            assert!(
                text.contains(&format!("remove the file /{edited} (")),
                "{text}"
            );
            assert!(text.contains("copy it elsewhere first"), "{text}");
            assert!(
                text.ends_with(
                    "Then run `hyprnux-droplet install --only cam` again: it repairs the \
                     droplet and lays version 2 down."
                ),
                "{text}"
            );

            // Nothing of version 2 was laid down, nothing was installed or
            // removed, the file stays as the administrator left it. The
            // record names the copy being laid down (version 2).
            let state = b.state();
            let kept = state.get_droplet(&cam()).unwrap();
            assert_eq!((kept.version, kept.status), (2, DropletStatus::Partial));
            assert_eq!((kept.patches.len(), kept.files.len()), left, "{edited}");
            assert_eq!(sorted(&kept.packages_added), ["t-keep", "t-old"]);
            assert_eq!(fs::read(&path).unwrap(), b"mine\n");
            assert_eq!(pacman.calls.borrow().len(), calls);
            assert!(pacman.removed.borrow().is_empty());
            assert!(!b.journal_exists());
            let planned = plan_of(&b, &run);
            assert_eq!(actions(&planned), [("cam", DropletAction::Repair, Some(2))]);

            // The gesture the message asks for, then the repair.
            fs::remove_file(&path).unwrap();
            let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
            assert_eq!(actions(&planned), [("cam", DropletAction::Repair, Some(2))]);
            assert!(outcome.failed.is_empty(), "{edited}: {:?}", outcome.failed);
            let now = b.state().get_droplet(&cam()).unwrap().clone();
            assert_eq!((now.version, now.status), (2, DropletStatus::Applied));
            assert_eq!(sorted(&now.packages_added), ["t-keep", "t-new"]);
            assert_eq!(
                fs::read_to_string(b.dir.path().join(CAM_PATCH)).unwrap(),
                patch_text(2)
            );
            assert_eq!(
                fs::read(b.dir.path().join(CAM_FILE)).unwrap(),
                b"version: 2\n"
            );
            assert_eq!(*pacman.removed.borrow(), [vec!["t-old"]]);
        }
    }

    // With no bootable kernel of the series the new version asks
    // for, the replacement stops before anything is touched: the old version
    // stays applied and whole, and the error is the "not applicable" one,
    // which exits 20.
    #[test]
    fn test_uncovered_series_leaves_the_old_version_whole() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        ship_cam(&b, 1, "t-old", "");
        plan_install(&b, &w, &mut run, &pacman);
        let before = b.state().get_droplet(&cam()).unwrap().clone();

        ship_cam(
            &b,
            2,
            "t-new",
            "kernel:\n  dkms_built:\n    series: \"7.3\"\n    modules: [hm1092]\n",
        );
        let tree = b.tree();
        let calls = pacman.calls.borrow().len();
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(
            actions(&planned),
            [("cam", DropletAction::Upgrade, Some(1))]
        );
        assert!(outcome.applied.is_empty());
        let (name, error) = outcome.failed.first().unwrap();
        assert_eq!(name.as_str(), "cam");
        assert!(error.is_kernel_series_not_covered(), "{error:?}");
        let text = error.to_string();
        assert!(text.contains("stays applied at version 1"), "{text}");

        assert_eq!(b.tree(), tree);
        let after = b.state().get_droplet(&cam()).unwrap().clone();
        assert_eq!((after.version, after.status), (1, DropletStatus::Applied));
        let sums = |d: &AppliedDroplet| {
            d.patches
                .iter()
                .map(|p| p.sha256.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(sums(&after), sums(&before));
        assert_eq!(after.files, before.files);
        assert_eq!(after.packages_added, before.packages_added);
        assert_eq!(pacman.calls.borrow().len(), calls);
        assert!(pacman.removed.borrow().is_empty());
        assert!(!b.journal_exists());
    }

    // The series check on a droplet recorded partial (an
    // upgrade a file edited by hand blocked) leaves the record as it is, as
    // for a whole one, but its error is not the "not applicable" one: a
    // repair is still to finish, so the exit is 1 and the first boot does not
    // give the droplet up. Nothing is removed or laid down, and the message
    // says the droplet stays recorded partial.
    #[test]
    fn test_uncovered_series_on_a_partial_record_is_not_series_not_covered() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        ship_cam(&b, 1, "t-old", "");
        plan_install(&b, &w, &mut run, &pacman);
        fs::write(b.dir.path().join(CAM_FILE), b"mine\n").unwrap();
        ship_cam(&b, 2, "t-new", "");
        let (_, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert!(
            matches!(
                outcome.failed.first(),
                Some((_, DropletError::ReplaceBlocked { .. }))
            ),
            "{:?}",
            outcome.failed
        );
        let before = b.state().get_droplet(&cam()).unwrap().clone();
        assert_eq!((before.version, before.status), (2, DropletStatus::Partial));

        ship_cam(&b, 2, "t-new", NEEDS_7_3);
        let tree = b.tree();
        let calls = pacman.calls.borrow().len();
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(actions(&planned), [("cam", DropletAction::Repair, Some(2))]);
        assert!(outcome.applied.is_empty());
        let (name, error) = outcome.failed.first().unwrap();
        assert_eq!(name.as_str(), "cam");
        assert!(!error.is_kernel_series_not_covered(), "{error:?}");
        assert!(
            matches!(error, DropletError::RolledBack { partial: true, .. }),
            "{error:?}"
        );
        let text = error.to_string();
        assert!(text.contains("no kernel of series 7.3"), "{text}");
        assert!(
            text.contains("stays recorded partial (version 2)"),
            "{text}"
        );

        assert_eq!(b.tree(), tree);
        let after = b.state().get_droplet(&cam()).unwrap().clone();
        assert_eq!((after.version, after.status), (2, DropletStatus::Partial));
        assert_eq!(after.files, before.files);
        assert_eq!(after.patches.len(), before.patches.len());
        assert_eq!(after.packages_added, before.packages_added);
        assert_eq!(pacman.calls.borrow().len(), calls);
        assert!(pacman.removed.borrow().is_empty());
        assert!(!b.journal_exists());
        assert_eq!(
            actions(&plan_of(&b, &run)),
            [("cam", DropletAction::Repair, Some(2))]
        );
    }

    // The kernel of the series goes away after the take-out (the
    // removal of the old version's packages took it, say): the laying down
    // meets the check again and stops. The droplet is recorded partial, as
    // for any failed laying down, so the error is not the "not applicable"
    // one, and its text says what happened: the old version was taken out,
    // nothing of the new one was laid down. It does not say that nothing was
    // installed or removed.
    #[test]
    fn test_series_lost_after_the_take_out_says_the_old_version_is_gone() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let mut pacman = FakePacman::default();
        ship_cam(&b, 1, "t-old", "");
        plan_install(&b, &w, &mut run, &pacman);

        let kernel = b.dir.path().join(system::MODULES_DIR).join("7.3.6-arch1-2");
        fs::create_dir_all(&kernel).unwrap();
        for file in [system::KERNEL_IMAGE, "modules.dep", "modules.builtin"] {
            fs::write(kernel.join(file), "").unwrap();
        }
        ship_cam(&b, 2, "t-new", NEEDS_7_3);
        pacman.drop_on_remove = Some(kernel.clone());
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(
            actions(&planned),
            [("cam", DropletAction::Upgrade, Some(1))]
        );
        assert!(outcome.applied.is_empty());
        assert_eq!(*pacman.removed.borrow(), [vec!["t-old"]]);
        assert!(!kernel.exists());
        let (name, error) = outcome.failed.first().unwrap();
        assert_eq!(name.as_str(), "cam");
        assert!(!error.is_kernel_series_not_covered(), "{error:?}");
        assert!(
            matches!(error, DropletError::RolledBack { partial: true, .. }),
            "{error:?}"
        );
        let text = error.to_string();
        assert!(text.contains("no kernel of series 7.3"), "{text}");
        assert!(
            text.contains("Version 1 was taken out first, and nothing of version 2 was laid down"),
            "{text}"
        );
        assert!(text.contains("the droplet is recorded partial"), "{text}");
        assert!(!text.contains("Nothing was installed or removed"), "{text}");
        assert!(!text.contains("is not applied"), "{text}");

        // The record is the one the take-out left: partial, naming the new
        // version, with the package both versions list; nothing of either
        // version is on the disk and no journal is left.
        let state = b.state();
        let kept = state.get_droplet(&cam()).unwrap();
        assert_eq!((kept.version, kept.status), (2, DropletStatus::Partial));
        assert_eq!(sorted(&kept.packages_added), ["t-keep"]);
        assert!(kept.patches.is_empty() && kept.files.is_empty());
        assert!(!b.dir.path().join(CAM_PATCH).exists());
        assert!(!b.dir.path().join(CAM_FILE).exists());
        assert!(!b.journal_exists());
        assert_eq!(
            actions(&plan_of(&b, &run)),
            [("cam", DropletAction::Repair, Some(2))]
        );
    }

    // `skip_when_uncovered` is for a first laying down. A droplet
    // the state records goes through the series check all the same: with no
    // bootable kernel of the series its old version stays applied and whole,
    // nothing is removed and nothing is laid down, although the key names a
    // package of the new version. The same droplet applied for the first
    // time goes without that package, as the series check says.
    #[test]
    fn test_skip_when_uncovered_is_for_a_first_laying_down_only() {
        const SKIPS: &str = "kernel:\n  dkms_built:\n    series: \"7.3\"\n    \
                             modules: [hm1092]\n    skip_when_uncovered: [t-new]\n";
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        ship_cam(&b, 1, "t-old", "");
        plan_install(&b, &w, &mut run, &pacman);
        let before = b.state().get_droplet(&cam()).unwrap().clone();

        ship_cam(&b, 2, "t-new", SKIPS);
        let tree = b.tree();
        let calls = pacman.calls.borrow().len();
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(
            actions(&planned),
            [("cam", DropletAction::Upgrade, Some(1))]
        );
        assert!(outcome.applied.is_empty());
        assert!(outcome.notes.is_empty(), "{:?}", outcome.notes);
        let (name, error) = outcome.failed.first().unwrap();
        assert_eq!(name.as_str(), "cam");
        assert!(error.is_kernel_series_not_covered(), "{error:?}");
        let text = error.to_string();
        assert!(text.contains("stays applied at version 1"), "{text}");
        assert_eq!(b.tree(), tree);
        let after = b.state().get_droplet(&cam()).unwrap().clone();
        assert_eq!((after.version, after.status), (1, DropletStatus::Applied));
        assert_eq!(after.packages_added, before.packages_added);
        assert_eq!(pacman.calls.borrow().len(), calls);
        assert!(pacman.removed.borrow().is_empty());
        assert!(!b.journal_exists());

        // On a machine that does not record it, the same droplet is applied
        // without the package the key names, and the install says so.
        let fresh = Bench::new();
        let w = fresh.writer();
        let mut run = start(&fresh, &w);
        let pacman = FakePacman::default();
        ship_cam(&fresh, 2, "t-new", SKIPS);
        let (planned, outcome) = plan_install(&fresh, &w, &mut run, &pacman);
        assert_eq!(actions(&planned), [("cam", DropletAction::Install, None)]);
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(outcome.notes.len(), 1, "{:?}", outcome.notes);
        assert!(
            outcome.notes[0].contains("t-new is left out"),
            "{:?}",
            outcome.notes
        );
        let kept = fresh.state().get_droplet(&cam()).unwrap().clone();
        assert_eq!(sorted(&kept.packages_added), ["t-keep"]);
    }

    // A new version whose laying down fails (pacman refuses one of
    // its packages) is rolled back. The old version is already gone, so the
    // droplet stays recorded partial, naming the new version, with the package
    // both versions list, still installed and still removable by a disable.
    // The next plan proposes a repair, which goes through once pacman does.
    #[test]
    fn test_failed_pose_leaves_partial_with_carried_packages_then_repair() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let mut pacman = FakePacman::default();
        ship_cam(&b, 1, "t-old", "");
        plan_install(&b, &w, &mut run, &pacman);

        ship_cam(&b, 2, "t-bad", "");
        pacman.fail_on = Some("t-bad");
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(
            actions(&planned),
            [("cam", DropletAction::Upgrade, Some(1))]
        );
        assert!(outcome.applied.is_empty());
        let (name, error) = outcome.failed.first().unwrap();
        assert_eq!(name.as_str(), "cam");
        assert!(error.to_string().contains("rolled back"), "{error}");
        assert!(!error.is_kernel_series_not_covered());

        let state = b.state();
        let kept = state.get_droplet(&cam()).unwrap();
        assert_eq!((kept.version, kept.status), (2, DropletStatus::Partial));
        assert_eq!(sorted(&kept.packages_added), ["t-keep"]);
        assert!(kept.patches.is_empty() && kept.files.is_empty() && kept.dirs.is_empty());
        assert_eq!(*pacman.removed.borrow(), [vec!["t-old"]]);
        assert_eq!(
            *pacman.installed.borrow(),
            BTreeSet::from(["t-keep".to_string()])
        );
        assert!(!b.dir.path().join(CAM_PATCH).exists());
        assert!(!b.dir.path().join("etc/libcamera").exists());
        assert!(!b.journal_exists());
        assert!(b.staging_names().is_empty());

        pacman.fail_on = None;
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(actions(&planned), [("cam", DropletAction::Repair, Some(2))]);
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        let now = b.state().get_droplet(&cam()).unwrap().clone();
        assert_eq!((now.version, now.status), (2, DropletStatus::Applied));
        assert_eq!(sorted(&now.packages_added), ["t-bad", "t-keep"]);
        assert_eq!(
            fs::read_to_string(b.dir.path().join(CAM_PATCH)).unwrap(),
            patch_text(2)
        );
        // Nothing more was removed by the repair; a disable now removes both.
        assert_eq!(*pacman.removed.borrow(), [vec!["t-old"]]);
        disable_droplet(&w, &run.lock, &mut run.state, &cam(), &pacman).unwrap();
        let mut last = pacman.removed.borrow().last().unwrap().clone();
        last.sort();
        assert_eq!(last, ["t-bad", "t-keep"]);
        assert!(pacman.installed.borrow().is_empty());
    }

    // Pacman refuses to remove a package of the old version, once
    // the files of that version are gone. The droplet is recorded partial
    // with that package and the one both versions list, the message says
    // what pacman refused and the command to run again, nothing else is
    // removed and nothing of the new version is laid down. The repair then
    // goes through, and removes the package once pacman agrees.
    #[test]
    fn test_failed_package_removal_leaves_partial_and_removes_nothing_else() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let mut pacman = FakePacman::default();
        ship_cam(&b, 1, "t-old", "");
        plan_install(&b, &w, &mut run, &pacman);

        ship_cam(&b, 2, "t-new", "");
        pacman.fail_remove_on = Some("t-old");
        let calls = pacman.calls.borrow().len();
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(
            actions(&planned),
            [("cam", DropletAction::Upgrade, Some(1))]
        );
        assert!(outcome.applied.is_empty());
        let (name, error) = outcome.failed.first().unwrap();
        assert_eq!(name.as_str(), "cam");
        assert!(
            matches!(error, DropletError::ReplaceBlocked { from: 1, to: 2, .. }),
            "{error:?}"
        );
        assert!(!error.is_kernel_series_not_covered());
        let text = error.to_string();
        assert!(text.contains("pacman could not remove t-old"), "{text}");
        assert!(text.contains("fix that first"), "{text}");
        assert!(
            text.ends_with(
                "Then run `hyprnux-droplet install --only cam` again: it repairs the \
                 droplet and lays version 2 down."
            ),
            "{text}"
        );

        // The record is read again: partial at version 2 (the new copy), with no file,
        // and both packages. pacman was asked for t-old only; every package
        // is still installed, and nothing of version 2 was laid down.
        let state = b.state();
        let kept = state.get_droplet(&cam()).unwrap();
        assert_eq!((kept.version, kept.status), (2, DropletStatus::Partial));
        assert!(kept.patches.is_empty() && kept.files.is_empty());
        assert_eq!(sorted(&kept.packages_added), ["t-keep", "t-old"]);
        assert_eq!(*pacman.removed.borrow(), [vec!["t-old"]]);
        assert_eq!(
            *pacman.installed.borrow(),
            BTreeSet::from(["t-keep".to_string(), "t-old".to_string()])
        );
        assert_eq!(pacman.calls.borrow().len(), calls);
        assert!(!b.dir.path().join(CAM_PATCH).exists());
        assert!(!b.journal_exists());

        pacman.fail_remove_on = None;
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(actions(&planned), [("cam", DropletAction::Repair, Some(2))]);
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        let now = b.state().get_droplet(&cam()).unwrap().clone();
        assert_eq!((now.version, now.status), (2, DropletStatus::Applied));
        assert_eq!(sorted(&now.packages_added), ["t-keep", "t-new"]);
        assert_eq!(*pacman.removed.borrow(), [vec!["t-old"], vec!["t-old"]]);
        assert_eq!(
            *pacman.installed.borrow(),
            BTreeSet::from(["t-keep".to_string(), "t-new".to_string()])
        );
    }

    // A package the old version added and the new one does not
    // list is not removed while another applied droplet lists it. The one
    // only the old version listed is.
    #[test]
    fn test_a_package_another_droplet_lists_is_never_removed_by_a_replacement() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        ship_cam(&b, 1, "t-old, t-shared", "");
        b.system(
            "other",
            "requires: [cam]\npackages:\n  install: [t-shared, t-other]\n",
        );
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(step_names(&planned), ["cam", "other"]);
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        let state = b.state();
        let added = |name: &str| {
            let name = DropletName::new(name.to_string()).unwrap();
            sorted(&state.get_droplet(&name).unwrap().packages_added)
        };
        // cam came first and added t-shared; other only lists it.
        assert_eq!(added("cam"), ["t-keep", "t-old", "t-shared"]);
        assert_eq!(added("other"), ["t-other"]);

        ship_cam(&b, 2, "t-new", "");
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(
            actions(&planned),
            [("cam", DropletAction::Upgrade, Some(1))]
        );
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(*pacman.removed.borrow(), [vec!["t-old"]]);
        let installed = pacman.installed.borrow().clone();
        for name in ["t-keep", "t-new", "t-shared", "t-other"] {
            assert!(installed.contains(name), "{name} was removed");
        }
        assert!(!installed.contains("t-old"));
        let now = b.state().get_droplet(&cam()).unwrap().clone();
        assert_eq!((now.version, now.status), (2, DropletStatus::Applied));
        assert_eq!(sorted(&now.packages_added), ["t-keep", "t-new"]);
    }

    // For a replacement: a cut at each checkpoint, from the removal of the
    // old version's packages to the end of the laying down, then the next
    // run: the journal, if any, is resumed, and the plan says upgrade (the cut
    // came before the take-out wrote the state, so the old record is still
    // there and its files are gone), repair at the new version on the record
    // the take-out left (the run of the old version, nothing kept), repair at
    // the new version on the record the resume merged (the run of the cut
    // laying down) or nothing (the cut came after the record). The run after
    // it ends with the new version applied whole, the package both versions
    // list recorded as added, so that a disable removes it. The package only
    // the old version listed is removed, again after a cut before the
    // take-out wrote the state; the ones the new version lists are never
    // removed by the replacement.
    #[test]
    fn test_cut_at_each_checkpoint_then_resume_then_repair() {
        let mut seen = [0; 4];
        for cut in 1.. {
            assert!(cut < 200, "no end to the checkpoints");
            let b = Bench::new();
            let pacman = FakePacman::default();
            ship_cam(&b, 1, "t-old", "");
            {
                let w = b.writer();
                let mut run = start(&b, &w);
                plan_install(&b, &w, &mut run, &pacman);
            }
            let old_run = b.state().get_droplet(&cam()).unwrap().run.clone();
            ship_cam(&b, 2, "t-new", "");

            let mut w = b.writer();
            w.hooks.cut_at = Some(cut);
            let first = catch_unwind(AssertUnwindSafe(|| {
                let mut run = start(&b, &w);
                plan_install(&b, &w, &mut run, &pacman);
            }));
            if let Err(payload) = &first {
                let said = payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                assert!(said.contains("cut injected"), "cut {cut}: {said}");
            } else {
                assert!(cut > 8, "only {cut} checkpoints");
                break;
            }

            let w = b.writer();
            let mut run = start(&b, &w);
            journal::resume(&w, &run.lock, &mut run.state).unwrap();
            assert!(!b.journal_exists(), "cut {cut}");
            assert!(b.staging_names().is_empty(), "cut {cut}");
            let planned = plan_of(&b, &run);
            let taken_out_run = run
                .state
                .get_droplet(&cam())
                .is_some_and(|record| record.run == old_run);
            match actions(&planned).as_slice() {
                [("cam", DropletAction::Upgrade, Some(1))] => seen[0] += 1,
                // Repair at the new version: on the record the take-out left (the
                // run of the old version), then on the one a resume merged into.
                [("cam", DropletAction::Repair, Some(2))] if taken_out_run => seen[1] += 1,
                [("cam", DropletAction::Repair, Some(2))] => seen[2] += 1,
                [] => {
                    assert_eq!(planned.already_applied, ["cam"], "cut {cut}");
                    seen[3] += 1;
                }
                other => panic!("cut {cut}: {other:?}"),
            }

            let (_, outcome) = plan_install(&b, &w, &mut run, &pacman);
            assert!(outcome.failed.is_empty(), "cut {cut}: {:?}", outcome.failed);
            let now = b.state().get_droplet(&cam()).unwrap().clone();
            assert_eq!(
                (now.version, now.status),
                (2, DropletStatus::Applied),
                "cut {cut}"
            );
            assert_eq!(
                fs::read_to_string(b.dir.path().join(CAM_PATCH)).unwrap(),
                patch_text(2),
                "cut {cut}"
            );
            assert_eq!(
                fs::read(b.dir.path().join(CAM_FILE)).unwrap(),
                b"version: 2\n",
                "cut {cut}"
            );
            let removals = pacman.removed.borrow().clone();
            assert!(!removals.is_empty(), "cut {cut}");
            assert!(
                removals.iter().all(|r| *r == ["t-old"]),
                "cut {cut}: {removals:?}"
            );
            assert_eq!(
                *pacman.installed.borrow(),
                BTreeSet::from(["t-keep".to_string(), "t-new".to_string()]),
                "cut {cut}"
            );
            assert!(!b.journal_exists(), "cut {cut}");
            assert!(b.staging_names().is_empty(), "cut {cut}");

            // The package both versions list is the droplet's own whatever
            // the cut: a disable removes it.
            assert!(
                sorted(&now.packages_added).contains(&"t-keep".to_string()),
                "cut {cut}: {:?}",
                now.packages_added
            );
            disable_droplet(&w, &run.lock, &mut run.state, &cam(), &pacman).unwrap();
            let last = pacman.removed.borrow().last().unwrap().clone();
            assert!(last.contains(&"t-keep".to_string()), "cut {cut}: {last:?}");
            assert!(!pacman.installed.borrow().contains("t-keep"), "cut {cut}");
            assert!(b.state().applied_droplets.is_empty(), "cut {cut}");
        }
        assert!(seen.iter().all(|&count| count > 0), "{seen:?}");
    }

    /// The folders `cam` makes for its file, and a file of someone else in
    /// the last one: it keeps the three folders when `cam` is taken out.
    const CAM_DIRS: [&str; 3] = [
        "/etc/libcamera",
        "/etc/libcamera/ipa",
        "/etc/libcamera/ipa/simple",
    ];
    const FOREIGN: &str = "etc/libcamera/ipa/simple/other.yaml";

    /// The folders `record` holds, as text, sorted.
    fn dir_paths(record: &AppliedDroplet) -> Vec<String> {
        let mut paths: Vec<String> = record
            .dirs
            .iter()
            .map(|d| d.path.display().to_string())
            .collect();
        paths.sort();
        paths
    }

    /// The state file as bytes.
    fn state_bytes(b: &Bench) -> Vec<u8> {
        fs::read(b.dir.path().join(STATE_FILE.trim_start_matches('/'))).unwrap()
    }

    // A new version whose laying down fails is rolled back, and the droplet
    // stays recorded partial with what the old version left for it: the
    // package both versions list and the folders that hold a file of
    // someone else. The error says it was rolled back and is marked partial.
    // The repair then lays the new version down with both still recorded.
    #[test]
    fn test_failed_pose_keeps_the_carried_package_and_folders_then_repair() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let mut pacman = FakePacman::default();
        ship_cam(&b, 1, "t-old", "");
        plan_install(&b, &w, &mut run, &pacman);
        let foreign = b.dir.path().join(FOREIGN);
        fs::write(&foreign, b"mine\n").unwrap();

        ship_cam(&b, 2, "t-bad", "");
        pacman.fail_on = Some("t-bad");
        let (_, outcome) = plan_install(&b, &w, &mut run, &pacman);
        let (_, error) = outcome.failed.first().unwrap();
        assert!(
            matches!(error, DropletError::RolledBack { partial: true, .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("; rolled back: "), "{error}");

        let state = b.state();
        let kept = state.get_droplet(&cam()).unwrap();
        assert_eq!((kept.version, kept.status), (2, DropletStatus::Partial));
        assert_eq!(sorted(&kept.packages_added), ["t-keep"]);
        assert_eq!(dir_paths(kept), CAM_DIRS);
        assert!(kept.patches.is_empty() && kept.files.is_empty());
        assert_eq!(fs::read(&foreign).unwrap(), b"mine\n");
        assert!(!b.dir.path().join(CAM_PATCH).exists());
        assert!(!b.dir.path().join(CAM_FILE).exists());
        assert!(!b.journal_exists());
        assert!(b.staging_names().is_empty());

        pacman.fail_on = None;
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(actions(&planned), [("cam", DropletAction::Repair, Some(2))]);
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        let now = b.state().get_droplet(&cam()).unwrap().clone();
        assert_eq!((now.version, now.status), (2, DropletStatus::Applied));
        assert_eq!(sorted(&now.packages_added), ["t-bad", "t-keep"]);
        assert_eq!(dir_paths(&now), CAM_DIRS);
        assert_eq!(
            fs::read(b.dir.path().join(CAM_FILE)).unwrap(),
            b"version: 2\n"
        );
    }

    // A folder of the old version that holds a file of someone else stays,
    // and the new version goes on with it: the record holds it. A disable
    // removes the file the version wrote, keeps the folders while the other
    // file is there and says so, packages included, then finishes once it
    // is gone.
    #[test]
    fn test_a_shared_folder_is_carried_to_the_next_version_then_disabled_when_empty() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        ship_cam(&b, 1, "t-old", "");
        plan_install(&b, &w, &mut run, &pacman);
        let foreign = b.dir.path().join(FOREIGN);
        fs::write(&foreign, b"mine\n").unwrap();

        ship_cam(&b, 2, "t-new", "");
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(
            actions(&planned),
            [("cam", DropletAction::Upgrade, Some(1))]
        );
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        let now = b.state().get_droplet(&cam()).unwrap().clone();
        assert_eq!((now.version, now.status), (2, DropletStatus::Applied));
        assert_eq!(dir_paths(&now), CAM_DIRS);
        assert_eq!(now.files.len(), 1);

        let removals = pacman.removed.borrow().len();
        let error = disable_droplet(&w, &run.lock, &mut run.state, &cam(), &pacman).unwrap_err();
        let DropletError::DisableIncomplete { left, .. } = &error else {
            panic!("expected DisableIncomplete, got {error:?}");
        };
        assert!(left.contains("/etc/libcamera/ipa/simple"), "{left}");
        assert!(left.contains("something else lives in it"), "{left}");
        assert!(!b.dir.path().join(CAM_FILE).exists());
        assert_eq!(fs::read(&foreign).unwrap(), b"mine\n");
        let kept = b.state().get_droplet(&cam()).unwrap().clone();
        assert_eq!(kept.status, DropletStatus::Partial);
        assert_eq!(dir_paths(&kept), CAM_DIRS);
        assert!(kept.files.is_empty());
        assert_eq!(sorted(&kept.packages_added), ["t-keep", "t-new"]);
        assert_eq!(pacman.removed.borrow().len(), removals);

        fs::remove_file(&foreign).unwrap();
        disable_droplet(&w, &run.lock, &mut run.state, &cam(), &pacman).unwrap();
        assert!(b.state().applied_droplets.is_empty());
        assert!(!b.dir.path().join("etc/libcamera").exists());
        let mut last = pacman.removed.borrow().last().unwrap().clone();
        last.sort();
        assert_eq!(last, ["t-keep", "t-new"]);
        assert!(pacman.installed.borrow().is_empty());
    }

    // A patch of the old version recorded for another file than the
    // droplet's own (an install by an older version) is never edited. Nothing
    // of the new version is laid down, nothing else is installed or removed,
    // the error names the file and the block to remove, and the droplet stays
    // recorded partial with that patch only. Once the block is gone, the
    // repair goes through.
    #[test]
    fn test_a_foreign_patch_blocks_the_replacement_and_names_the_block() {
        const OTHER: &str = "etc/hyprnux/hyprland.d/50-other.lua";
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        ship_cam(&b, 1, "t-old", "");
        plan_install(&b, &w, &mut run, &pacman);
        let foreign = b.dir.path().join(OTHER);
        fs::write(&foreign, patch_text(1)).unwrap();
        let mut record = run.state.get_droplet(&cam()).unwrap().clone();
        record.patches.push(
            serde_yaml::from_str::<AppliedPatch>(&format!("target: /{OTHER}\nchecksum: abc\n"))
                .unwrap(),
        );
        run.state.add_droplet(record);
        run.state.save_with(&w).unwrap();

        ship_cam(&b, 2, "t-new", "");
        let calls = pacman.calls.borrow().len();
        let (_, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert!(outcome.applied.is_empty());
        let (name, error) = outcome.failed.first().unwrap();
        assert_eq!(name.as_str(), "cam");
        assert!(
            matches!(error, DropletError::ReplaceBlocked { from: 1, to: 2, .. }),
            "{error:?}"
        );
        let text = error.to_string();
        assert!(
            text.contains(&format!(
                "remove from /{OTHER} the block between DROPLET:cam:BEGIN and \
                 DROPLET:cam:END, the two marker lines included"
            )),
            "{text}"
        );

        let state = b.state();
        let kept = state.get_droplet(&cam()).unwrap();
        assert_eq!((kept.version, kept.status), (2, DropletStatus::Partial));
        assert_eq!(kept.patches.len(), 1);
        assert_eq!(kept.patches[0].target, PathBuf::from(format!("/{OTHER}")));
        assert!(kept.files.is_empty());
        assert_eq!(sorted(&kept.packages_added), ["t-keep", "t-old"]);
        assert_eq!(fs::read_to_string(&foreign).unwrap(), patch_text(1));
        assert!(!b.dir.path().join(CAM_PATCH).exists());
        assert!(!b.dir.path().join(CAM_FILE).exists());
        assert_eq!(pacman.calls.borrow().len(), calls);
        assert!(pacman.removed.borrow().is_empty());
        assert!(!b.journal_exists());

        fs::remove_file(&foreign).unwrap();
        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(actions(&planned), [("cam", DropletAction::Repair, Some(2))]);
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        let now = b.state().get_droplet(&cam()).unwrap().clone();
        assert_eq!((now.version, now.status), (2, DropletStatus::Applied));
        assert_eq!(now.patches.len(), 1);
        assert_eq!(*pacman.removed.borrow(), [vec!["t-old"]]);
    }

    // A record that names a path outside the allow-list is never followed:
    // the files and folders stay where they are, nothing is installed or
    // removed, the error says what to do by hand (remove what it names, then
    // the entry in the state file), and the record keeps every file and
    // folder, partial. The droplet here has no patch: the patch file of the
    // droplet is removed by its proof before the files are read.
    #[test]
    fn test_a_recorded_path_outside_the_allow_list_removes_nothing() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        b.ship(
            "cam",
            1,
            "files:\n  - source: files/x.yaml\n    target: /etc/libcamera/ipa/simple/x.yaml\n\
             packages:\n  install: [t-keep, t-old]\n",
            &[("files/x.yaml", b"version: 1\n")],
        );
        plan_install(&b, &w, &mut run, &pacman);
        let outside = b.dir.path().join("etc/outside.txt");
        fs::write(&outside, b"keep\n").unwrap();
        let mut record = run.state.get_droplet(&cam()).unwrap().clone();
        record.files.push(
            serde_yaml::from_str::<AppliedFile>(&format!(
                "target: /etc/outside.txt\nsha256: \"{}\"\n",
                "0".repeat(64)
            ))
            .unwrap(),
        );
        run.state.add_droplet(record);
        run.state.save_with(&w).unwrap();

        ship_cam(&b, 2, "t-new", "");
        let (tree, calls) = (b.tree(), pacman.calls.borrow().len());
        let (_, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert!(outcome.applied.is_empty());
        let (name, error) = outcome.failed.first().unwrap();
        assert_eq!(name.as_str(), "cam");
        assert!(
            matches!(error, DropletError::ReplaceBlocked { from: 1, to: 2, .. }),
            "{error:?}"
        );
        let text = error.to_string();
        assert!(
            text.contains("the state records a path the engine will not touch"),
            "{text}"
        );
        assert!(text.contains("/etc/outside.txt"), "{text}");
        assert!(
            text.contains(
                "remove what it names by hand, then the entry of 'cam' in \
                 /etc/hyprnux/droplets/state.yaml"
            ),
            "{text}"
        );

        assert_eq!(b.tree(), tree);
        assert_eq!(fs::read(&outside).unwrap(), b"keep\n");
        let state = b.state();
        let kept = state.get_droplet(&cam()).unwrap();
        assert_eq!((kept.version, kept.status), (2, DropletStatus::Partial));
        assert_eq!(kept.files.len(), 2);
        assert_eq!(dir_paths(kept), CAM_DIRS);
        assert_eq!(sorted(&kept.packages_added), ["t-keep", "t-old"]);
        assert_eq!(pacman.calls.borrow().len(), calls);
        assert!(pacman.removed.borrow().is_empty());
        assert!(!b.journal_exists());
    }

    // The take-out writes the state at each of its three ends: something
    // blocks it, pacman refuses a package, or everything is out. If that write
    // fails, the state in memory is what it was before the call, equal to the
    // file on disk, so that a droplet later in the same pass never writes
    // what the disk does not hold. The old record stays on disk: the next try
    // finds the files gone, which counts as removed.
    #[test]
    fn test_failed_state_write_in_the_take_out_puts_the_state_back() {
        let keep: Vec<PackageName> = ["t-keep", "t-new"]
            .iter()
            .map(|n| PackageName::new(n.to_string()).unwrap())
            .collect();
        let yaml = |state: &State| serde_yaml::to_string(state).unwrap();
        let new = copy_of_cam(&keep, "system", None);
        for case in ["blocked", "pacman refuses", "all out"] {
            let b = Bench::new();
            let w = b.writer();
            let mut run = start(&b, &w);
            let mut pacman = FakePacman::default();
            ship_cam(&b, 1, "t-old", "");
            plan_install(&b, &w, &mut run, &pacman);
            match case {
                "blocked" => fs::write(b.dir.path().join(CAM_FILE), b"mine\n").unwrap(),
                "pacman refuses" => pacman.fail_remove_on = Some("t-old"),
                _ => {}
            }
            let before = state_bytes(&b);

            let mut failing = b.writer();
            failing.hooks.fail_before_rename = true;
            let error = replace::take_out_old(&failing, &run.lock, &mut run.state, &new, &pacman)
                .unwrap_err();
            assert!(
                matches!(error, DropletError::WriteFailed { .. }),
                "{case}: {error:?}"
            );
            assert_eq!(state_bytes(&b), before, "{case}");
            assert_eq!(yaml(&run.state), yaml(&b.state()), "{case}");
            let recorded = run.state.get_droplet(&cam()).unwrap();
            assert_eq!(recorded.status, DropletStatus::Applied, "{case}");

            // The next try writes it: what is gone counts as removed.
            pacman.fail_remove_on = None;
            let retried = replace::take_out_old(&w, &run.lock, &mut run.state, &new, &pacman);
            assert_eq!(yaml(&run.state), yaml(&b.state()), "{case}");
            let recorded = run.state.get_droplet(&cam()).unwrap();
            if case == "blocked" {
                assert!(retried.is_err(), "{case}");
                assert!(!recorded.is_taken_out(), "{case}");
            } else {
                assert_eq!(
                    sorted(&retried.unwrap().carried.packages),
                    ["t-keep"],
                    "{case}"
                );
                assert!(recorded.is_taken_out(), "{case}");
                assert_eq!(recorded.version, 2, "{case}");
                assert_eq!(sorted(&recorded.packages_added), ["t-keep"], "{case}");
            }
        }
    }

    /// The writes of `cam` at version 2 as the copy of origin `repo` and pin
    /// `pin` lists them: the packages `keep`, no payload, no check.
    fn copy_of_cam(keep: &[PackageName], repo: &str, pin: Option<&str>) -> DropletWrites {
        DropletWrites {
            name: cam(),
            version: 2,
            repo: repo.to_string(),
            source_sha256: pin.map(str::to_string),
            patches: Vec::new(),
            files: Vec::new(),
            packages: keep.to_vec(),
            dkms_built: None,
            carried: Carried::default(),
            requires: Vec::new(),
        }
    }

    // The record the take-out leaves, at each of its three ends (something
    // blocks it, pacman refuses a package, everything is out), names the
    // copy about to be laid down: its version, its `repo` and its manifest
    // pin, not those of the old copy. The run stays the old version's, and
    // the error still says the version it comes from.
    #[test]
    fn test_the_take_out_leaves_the_record_naming_the_copy_laid_down() {
        let (old_pin, new_pin) = ("1".repeat(64), "2".repeat(64));
        let keep: Vec<PackageName> = ["t-keep", "t-new"]
            .iter()
            .map(|n| PackageName::new(n.to_string()).unwrap())
            .collect();
        let new = copy_of_cam(&keep, "catalog", Some(&new_pin));
        for case in ["blocked", "pacman refuses", "all out"] {
            let b = Bench::new();
            let w = b.writer();
            let mut run = start(&b, &w);
            let mut pacman = FakePacman::default();
            ship_cam(&b, 1, "t-old", "");
            plan_install(&b, &w, &mut run, &pacman);
            // The old copy came from the catalogue, at its own pin.
            let mut old = run.state.get_droplet(&cam()).unwrap().clone();
            old.repo = "catalog".to_string();
            old.source_sha256 = Some(old_pin.clone());
            run.state.add_droplet(old.clone());
            run.state.save_with(&w).unwrap();
            match case {
                "blocked" => fs::write(b.dir.path().join(CAM_FILE), b"mine\n").unwrap(),
                "pacman refuses" => pacman.fail_remove_on = Some("t-old"),
                _ => {}
            }

            let result = replace::take_out_old(&w, &run.lock, &mut run.state, &new, &pacman);
            if case == "all out" {
                result.unwrap();
            } else {
                let error = result.unwrap_err();
                assert!(
                    matches!(error, DropletError::ReplaceBlocked { from: 1, to: 2, .. }),
                    "{case}: {error:?}"
                );
            }
            let on_disk = b.state().get_droplet(&cam()).unwrap().clone();
            let in_memory = run.state.get_droplet(&cam()).unwrap().clone();
            for recorded in [on_disk, in_memory] {
                assert_eq!(
                    (recorded.version, recorded.status),
                    (2, DropletStatus::Partial),
                    "{case}"
                );
                assert_eq!(recorded.repo, "catalog", "{case}");
                assert_eq!(
                    recorded.source_sha256.as_deref(),
                    Some(new_pin.as_str()),
                    "{case}"
                );
                assert_eq!(recorded.run, old.run, "{case}");
            }
        }
    }

    /// Publishes `cam` at `version` in the folder of the catalogue bench
    /// `cb`: the package `t-keep` every version lists and `own`, the one
    /// only this version lists.
    fn publish_cam(cb: &catalog_bench::Bench, version: u32, own: &str) {
        let text = format!(
            "{}packages:\n  install: [t-keep, {own}]\n",
            published::yaml("cam", version, &[])
        );
        published::put(
            cb.publisher.as_path(),
            "droplets/cam/droplet.yaml",
            text.as_bytes(),
        );
    }

    /// The catalogue of `cb` read `at` seconds after the first time of the
    /// tests and loaded for the droplets `run` records, as the command does,
    /// with `cam` alone kept.
    fn catalog_cam(cb: &catalog_bench::Bench, run: &Run, at: i64) -> Discovery {
        let runner = catalog_bench::FakeGpgv::official();
        let anchors = catalog_bench::anchors(0);
        let now = UnixTime(published::T0 + at);
        let read = read_catalog(&cb.store, &runner, &anchors, now, None);
        let loaded = load(&LoadRequest {
            store: &cb.store,
            read: &read,
            edition: Edition::Community,
            applied: &run.state.applied_droplets,
            shipped: &[],
            hold_back: false,
        });
        Discovery {
            droplets: loaded
                .droplets
                .into_iter()
                .filter(|found| found.droplet.name == cam())
                .collect(),
            catalog: loaded.layer,
            ..Discovery::default()
        }
    }

    // A droplet applied from the catalogue whose index stops listing its
    // version, and lists version 2 alone, is replaced by version 2. When the
    // laying down fails without keeping anything, and when a cut follows the
    // take-out, the record names the copy of version 2, so the next plan
    // proposes a repair of it (the catalogue is not "unavailable": the copy
    // applied is no longer asked for) and the install lays version 2 down
    // whole, the package both versions list recorded as added. The cut is
    // the state `take_out_old` leaves on the disk, read again by the next run.
    #[test]
    fn test_a_catalog_upgrade_is_repaired_from_the_new_copy_when_the_old_is_unlisted() {
        let pin_of = |found: &Discovery| found.droplets[0].source_sha256().unwrap().to_string();
        for case in ["the laying down fails", "a cut after the take-out"] {
            let cb = catalog_bench::Bench::new("install-catalog-");
            let b = Bench::new();
            let w = b.writer();
            let mut run = start(&b, &w);
            let mut pacman = FakePacman::default();

            // Version 1 is applied from the catalogue.
            publish_cam(&cb, 1, "t-old");
            catalog_bench::admitted(&cb, 1, 10, &[]);
            let first = catalog_cam(&cb, &run, 120);
            assert_eq!(first.droplets.len(), 1, "{case}");
            let (planned, outcome) = plan_install_found(&first, &w, &mut run, &pacman);
            assert_eq!(
                actions(&planned),
                [("cam", DropletAction::Install, None)],
                "{case}"
            );
            assert!(outcome.failed.is_empty(), "{case}: {:?}", outcome.failed);
            let old = b.state().get_droplet(&cam()).unwrap().clone();
            assert_eq!((old.version, old.status), (1, DropletStatus::Applied));
            assert_eq!(old.repo, "catalog", "{case}");
            assert_eq!(old.source_sha256, Some(pin_of(&first)), "{case}");

            // The index lists version 2 only now.
            publish_cam(&cb, 2, "t-new");
            catalog_bench::admitted(&cb, 2, 100, &[]);
            let second = catalog_cam(&cb, &run, 220);
            assert_eq!(second.droplets.len(), 1, "{case}");
            let new_pin = pin_of(&second);
            assert_ne!(Some(new_pin.as_str()), old.source_sha256.as_deref());
            if case == "the laying down fails" {
                pacman.fail_on = Some("t-new");
                let (planned, outcome) = plan_install_found(&second, &w, &mut run, &pacman);
                assert_eq!(
                    actions(&planned),
                    [("cam", DropletAction::Upgrade, Some(1))],
                    "{case}"
                );
                let (_, error) = outcome.failed.first().unwrap();
                assert!(
                    matches!(error, DropletError::RolledBack { partial: true, .. }),
                    "{case}: {error:?}"
                );
                pacman.fail_on = None;
            } else {
                let found: Vec<&DiscoveredDroplet> = second.droplets.iter().collect();
                let writes = prepare(&found).unwrap();
                replace::take_out_old(&w, &run.lock, &mut run.state, &writes[0], &pacman).unwrap();
                run.state = b.state();
            }

            // What is left names the copy of version 2, not the one applied.
            let kept = b.state().get_droplet(&cam()).unwrap().clone();
            assert_eq!(
                (kept.version, kept.status),
                (2, DropletStatus::Partial),
                "{case}"
            );
            assert_eq!(kept.repo, "catalog", "{case}");
            assert_eq!(kept.source_sha256.as_deref(), Some(new_pin.as_str()));
            assert_eq!(sorted(&kept.packages_added), ["t-keep"], "{case}");
            assert!(!b.journal_exists(), "{case}");

            // The next plan repairs it from the catalogue, and the install
            // lays version 2 down whole.
            let third = catalog_cam(&cb, &run, 220);
            assert_eq!(third.droplets.len(), 1, "{case}: {:?}", third.catalog.notes);
            assert_eq!(pin_of(&third), new_pin, "{case}");
            let (planned, outcome) = plan_install_found(&third, &w, &mut run, &pacman);
            assert!(planned.catalog_unavailable.is_empty(), "{case}");
            assert_eq!(
                actions(&planned),
                [("cam", DropletAction::Repair, Some(2))],
                "{case}"
            );
            assert!(outcome.failed.is_empty(), "{case}: {:?}", outcome.failed);
            let now = b.state().get_droplet(&cam()).unwrap().clone();
            assert_eq!(
                (now.version, now.status),
                (2, DropletStatus::Applied),
                "{case}"
            );
            assert_eq!(now.repo, "catalog", "{case}");
            assert_eq!(now.source_sha256.as_deref(), Some(new_pin.as_str()));
            assert_eq!(sorted(&now.packages_added), ["t-keep", "t-new"], "{case}");
            assert_eq!(*pacman.removed.borrow(), [vec!["t-old"]], "{case}");
            assert_eq!(
                *pacman.installed.borrow(),
                BTreeSet::from(["t-keep".to_string(), "t-new".to_string()]),
                "{case}"
            );
            assert!(!b.journal_exists(), "{case}");

            // The package both versions list is the droplet's own.
            disable_droplet(&w, &run.lock, &mut run.state, &cam(), &pacman).unwrap();
            assert!(pacman.installed.borrow().is_empty(), "{case}");
        }
    }

    // A journal on disk refuses the replacement before anything is removed:
    // the tree, the state file and pacman are as they were, and the refusal
    // is the one a run that is about to write gives.
    #[test]
    fn test_a_journal_left_refuses_the_replacement_before_any_removal() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        ship_cam(&b, 1, "t-old", "");
        plan_install(&b, &w, &mut run, &pacman);
        ship_cam(&b, 2, "t-new", "");
        let journal = b.dir.path().join(JOURNAL_FILE.trim_start_matches('/'));
        fs::write(&journal, b"x: 1\n").unwrap();
        fs::set_permissions(&journal, Permissions::from_mode(0o600)).unwrap();
        let (tree, state, calls) = (b.tree(), state_bytes(&b), pacman.calls.borrow().len());

        let (planned, outcome) = plan_install(&b, &w, &mut run, &pacman);
        assert_eq!(
            actions(&planned),
            [("cam", DropletAction::Upgrade, Some(1))]
        );
        assert!(outcome.applied.is_empty());
        let (name, error) = outcome.failed.first().unwrap();
        assert_eq!(name.as_str(), "cam");
        assert!(matches!(error, DropletError::RunRefused(_)), "{error:?}");
        assert_eq!(
            error.to_string(),
            journal::check_no_journal(&w).unwrap_err().to_string()
        );
        assert!(error.to_string().contains("not resumed"), "{error}");

        assert_eq!(b.tree(), tree);
        assert_eq!(state_bytes(&b), state);
        assert_eq!(pacman.calls.borrow().len(), calls);
        assert!(pacman.removed.borrow().is_empty());
        assert!(b.journal_exists());
        let recorded = b.state().get_droplet(&cam()).unwrap().clone();
        assert_eq!(
            (recorded.version, recorded.status),
            (1, DropletStatus::Applied)
        );
    }

    /// `cam` applied whole at version 1 (packages `t-keep` and `own`, the
    /// module checked for series 7.3), then a kernel update that leaves its
    /// module unbuilt. Returns the `modules.dep` of the new kernel and the
    /// facts read after the update, with the packages the fake holds.
    fn unbuilt_module(
        b: &Bench,
        w: &Writer,
        run: &mut Run,
        pacman: &FakePacman,
        own: &str,
    ) -> (PathBuf, SystemFacts) {
        put_kernel(b, "7.3.6-arch1-2", BUILT_DEP);
        ship_cam(b, 1, own, NEEDS_7_3);
        plan_install(b, w, run, pacman);
        assert!(pacman.reinstalled.borrow().is_empty());
        assert_eq!(state_names(b), ["cam"]);
        let update = put_kernel(b, "7.3.7-arch1-1", "");
        (update, facts_after(b, pacman))
    }

    /// The facts of the bench root, with the packages the fake holds.
    fn facts_after(b: &Bench, pacman: &FakePacman) -> SystemFacts {
        let mut system = SystemFacts::read(b.dir.path());
        system.packages = Ok(pacman.installed.borrow().clone());
        system
    }

    /// The plan on `system`, installed as `install` does.
    fn install_on(
        b: &Bench,
        w: &Writer,
        run: &mut Run,
        pacman: &FakePacman,
        system: &SystemFacts,
    ) -> (Plan, InstallOutcome) {
        let discovery = b.discover(false);
        let planned = plan(
            &discovery,
            &hardware(),
            system,
            &run.state,
            Edition::Community,
        )
        .unwrap();
        let outcome = install(
            w,
            &run.lock,
            &mut run.state,
            &planned,
            &discovery,
            system,
            pacman,
        )
        .unwrap();
        (planned, outcome)
    }

    /// The state file, the patch and the file of `cam`, as bytes.
    fn cam_bytes(b: &Bench) -> [Vec<u8>; 3] {
        [STATE_FILE, CAM_PATCH, CAM_FILE]
            .map(|path| fs::read(b.dir.path().join(path.trim_start_matches('/'))).unwrap())
    }

    /// The plan on `system` and the state of `run`.
    fn plan_on(b: &Bench, run: &Run, system: &SystemFacts) -> Plan {
        plan(
            &b.discover(false),
            &hardware(),
            system,
            &run.state,
            Edition::Community,
        )
        .unwrap()
    }

    // A kernel update leaves the module of an applied droplet unbuilt: the
    // plan proposes a repair from the recorded version, the install installs
    // the DKMS package again and only it (the fake builds the module then),
    // nothing else is touched (state, patch and file byte for byte), the
    // droplet stays applied at its version, and the next plan has nothing
    // to do.
    #[test]
    fn test_plan_repairs_an_unbuilt_module_and_install_reinstalls_the_package() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        let (update, system) = unbuilt_module(&b, &w, &mut run, &pacman, "t-cam-dkms");
        *pacman.builds_on_reinstall.borrow_mut() = Some(update);
        let planned = plan_on(&b, &run, &system);
        assert_eq!(actions(&planned), [("cam", DropletAction::Repair, Some(1))]);
        assert!(planned.already_applied.is_empty());
        let before = cam_bytes(&b);
        let record = run.state.get_droplet(&cam()).unwrap().clone();
        let (installs, removals) = (pacman.calls.borrow().len(), pacman.removed.borrow().len());

        let (_, outcome) = install_on(&b, &w, &mut run, &pacman, &system);

        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(applied_names(&outcome), ["cam"]);
        assert_eq!(outcome.notes.len(), 1, "{:?}", outcome.notes);
        assert_eq!(*pacman.reinstalled.borrow(), [vec!["t-cam-dkms"]]);
        assert_eq!(pacman.calls.borrow().len(), installs);
        assert_eq!(pacman.removed.borrow().len(), removals);
        assert_eq!(cam_bytes(&b), before);
        let now = run.state.get_droplet(&cam()).unwrap();
        assert_eq!((now.version, now.status), (1, DropletStatus::Applied));
        assert_eq!(now.run, record.run);
        assert!(!b.journal_exists());
        assert!(b.staging_names().is_empty());

        let system = facts_after(&b, &pacman);
        let planned = plan_on(&b, &run, &system);
        assert!(planned.steps.is_empty(), "{:?}", planned.steps);
        assert_eq!(planned.already_applied, ["cam"]);
    }

    // The reinstall fails and the module stays unbuilt: the failure is
    // that of the droplet, whole record and files as they were, and the next
    // plan proposes the repair again.
    #[test]
    fn test_reinstall_repair_failed_pacman_leaves_everything() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman {
            fail_reinstall: true,
            ..FakePacman::default()
        };
        let (_, system) = unbuilt_module(&b, &w, &mut run, &pacman, "t-cam-dkms");
        let before = cam_bytes(&b);
        let (installs, removals) = (pacman.calls.borrow().len(), pacman.removed.borrow().len());

        let (_, outcome) = install_on(&b, &w, &mut run, &pacman, &system);

        assert!(outcome.applied.is_empty());
        assert_eq!(outcome.failed.len(), 1);
        assert_eq!(outcome.failed[0].0, cam());
        let error = &outcome.failed[0].1;
        let text = error.to_string();
        assert!(
            text.contains("installing t-cam-dkms again failed"),
            "{text}"
        );
        assert!(text.contains("stays applied at version 1"), "{text}");
        assert!(!error.is_kernel_series_not_covered(), "{text}");
        assert_eq!(*pacman.reinstalled.borrow(), [vec!["t-cam-dkms"]]);
        assert_eq!(pacman.calls.borrow().len(), installs);
        assert_eq!(pacman.removed.borrow().len(), removals);
        assert_eq!(cam_bytes(&b), before);
        let now = run.state.get_droplet(&cam()).unwrap();
        assert_eq!((now.version, now.status), (1, DropletStatus::Applied));
        assert!(!b.journal_exists());
        assert!(b.staging_names().is_empty());

        let planned = plan_on(&b, &run, &system);
        assert_eq!(actions(&planned), [("cam", DropletAction::Repair, Some(1))]);
    }

    // The reinstall goes through but the hook builds nothing: the same
    // failure, said as a module not built, and nothing touched.
    #[test]
    fn test_reinstall_repair_module_still_not_built() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        let (_, system) = unbuilt_module(&b, &w, &mut run, &pacman, "t-cam-dkms");
        let before = cam_bytes(&b);

        let (_, outcome) = install_on(&b, &w, &mut run, &pacman, &system);

        assert!(outcome.applied.is_empty());
        assert_eq!(outcome.failed.len(), 1);
        let text = outcome.failed[0].1.to_string();
        assert!(text.contains("hm1092 not built"), "{text}");
        assert!(
            text.contains("nothing was taken out, laid down or removed"),
            "{text}"
        );
        assert_eq!(pacman.reinstalled.borrow().len(), 1);
        assert_eq!(cam_bytes(&b), before);
        let now = run.state.get_droplet(&cam()).unwrap();
        assert_eq!((now.version, now.status), (1, DropletStatus::Applied));
        assert!(!b.journal_exists());
    }

    // The module got built between the plan and the install (a hook that
    // ran in the meantime): nothing is installed again, the droplet is
    // reported applied, no note, nothing written.
    #[test]
    fn test_reinstall_repair_when_the_module_is_built_meanwhile() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        let (update, system) = unbuilt_module(&b, &w, &mut run, &pacman, "t-cam-dkms");
        let discovery = b.discover(false);
        let planned = plan_on(&b, &run, &system);
        assert_eq!(actions(&planned), [("cam", DropletAction::Repair, Some(1))]);
        let before = cam_bytes(&b);
        fs::write(update, BUILT_DEP).unwrap();

        let outcome = install(
            &w,
            &run.lock,
            &mut run.state,
            &planned,
            &discovery,
            &system,
            &pacman,
        )
        .unwrap();

        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(applied_names(&outcome), ["cam"]);
        assert!(outcome.notes.is_empty(), "{:?}", outcome.notes);
        assert!(pacman.reinstalled.borrow().is_empty());
        assert_eq!(cam_bytes(&b), before);
    }

    // No `-dkms` package in the droplet: the module not built has no repair
    // step, and the droplet stays listed as applied.
    #[test]
    fn test_no_repair_step_without_an_installed_dkms_package() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        let (_, system) = unbuilt_module(&b, &w, &mut run, &pacman, "t-own");

        let planned = plan_on(&b, &run, &system);

        assert!(planned.steps.is_empty(), "{:?}", planned.steps);
        assert_eq!(planned.already_applied, ["cam"]);
    }

    // With system updates pending, the repair of an unbuilt module is set
    // aside like any `pacman -S`: no step, nothing reinstalled, the record
    // and the files as they were, and `--only` refuses it with the reason.
    #[test]
    fn test_pending_updates_set_aside_the_repair_of_an_unbuilt_module() {
        let b = Bench::new();
        let w = b.writer();
        let mut run = start(&b, &w);
        let pacman = FakePacman::default();
        let (_, system) = unbuilt_module(&b, &w, &mut run, &pacman, "t-cam-dkms");
        let discovery = b.discover(false);
        let planned = plan_with_updates(
            &discovery,
            &hardware(),
            &system,
            &run.state,
            Edition::Community,
            SystemUpdates::Pending,
        )
        .unwrap();
        assert!(planned.steps.is_empty(), "{:?}", planned.steps);
        assert_eq!(planned.result.blocked.len(), 1);
        assert_eq!(planned.result.blocked[0].name.as_str(), "cam");
        let before = cam_bytes(&b);

        let error = crate::engine::plan::only_with_requirements(
            planned.clone(),
            &cam(),
            &run.state,
            Edition::Community,
        )
        .unwrap_err();
        assert!(matches!(error, DropletError::InstallRefused(_)), "{error}");

        let outcome = install(
            &w,
            &run.lock,
            &mut run.state,
            &planned,
            &discovery,
            &system,
            &pacman,
        )
        .unwrap();
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert!(outcome.applied.is_empty());
        assert!(pacman.reinstalled.borrow().is_empty());
        assert_eq!(cam_bytes(&b), before);
        assert_eq!(state_names(&b), ["cam"]);
    }

    // With system updates pending, the droplet that would add a package is
    // set aside alone, the one with no package is applied, and pacman is
    // never asked to install or reinstall anything.
    #[test]
    fn test_pending_updates_apply_the_rest_and_set_aside_the_droplet_with_packages() {
        let b = Bench::new();
        b.system("a-adds", "packages:\n  install: [t-new]\n");
        b.system("b-plain", "");
        let discovery = b.discover(false);
        let system = facts(Ok(&[]));
        let w = b.writer();
        let mut run = start(&b, &w);
        let planned = plan_with_updates(
            &discovery,
            &hardware(),
            &system,
            &run.state,
            Edition::Community,
            SystemUpdates::Pending,
        )
        .unwrap();
        assert_eq!(step_names(&planned), ["b-plain"]);
        assert_eq!(planned.result.blocked.len(), 1);
        assert_eq!(planned.result.blocked[0].name.as_str(), "a-adds");

        let pacman = FakePacman::default();
        let outcome = install(
            &w,
            &run.lock,
            &mut run.state,
            &planned,
            &discovery,
            &system,
            &pacman,
        )
        .unwrap();
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(applied_names(&outcome), ["b-plain"]);
        assert!(pacman.calls.borrow().is_empty());
        assert!(pacman.reinstalled.borrow().is_empty());
        let recorded: Vec<String> = b
            .state()
            .applied_droplets
            .iter()
            .map(|d| d.name.to_string())
            .collect();
        assert_eq!(recorded, ["b-plain"]);
    }
}

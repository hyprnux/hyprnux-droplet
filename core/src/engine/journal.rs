//! The journal of a run, its rollback and its resume.
//!
//! A run that writes holds the [`RunLock`]. Before each step it writes
//! the journal `/etc/hyprnux/droplets/journal.yaml` (`0600`, through
//! [`Writer::replace`]): a folder before its `mkdir`, a file before its
//! rename (with its staged name and its proof), the packages before the
//! package step runs. Once the state is written and synced,
//! the journal is deleted and its folder synced.
//!
//! A run that fails is rolled back at once from its journal. A run that
//! was cut (power, kill) is resumed by the next run, once it holds the
//! lock. Either way each file and folder is removed only with its proof:
//! one that is not what was written is kept, and the droplet is recorded
//! `partial` with it. A resume never removes a
//! package: the droplet is `partial` with its packages listed. The
//! staging folder is cleaned of the names the journal holds only; any
//! other name there is kept and reported.
//!
//! A replacement leaves the droplet in the state, `partial`, with no patch
//! and no file ([`AppliedDroplet::is_taken_out`]), from the take-out of the
//! old version to the end of the run that lays the new one down. That run
//! starts from this record, and what its rollback or its resume keeps is
//! merged into it, so the packages and folders carried over are never lost.
//!
//! This file starts no program: the package step is the caller's
//! [`PackageStep`], which also says whether system updates are pending, so
//! that a reinstall is never made on a system that must be updated first. A
//! repair by reinstall alone (`reinstall_repair`) writes nothing and has no
//! journal.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::core::compat::{dkms_compat, rebuild_packages, CompatCode};
use crate::core::droplet::{DkmsBuilt, FileSpec, PatchConfig};
use crate::core::system::{check_dkms_built, series_not_covered, SystemFacts, SystemUpdates};
use crate::core::types::{
    CreatableDir, DropletName, FileMode, PackageName, PatchTarget, SystemPath,
};
use crate::engine::atomic_write::{
    is_random_name, is_staged_name, random_name, DirRemoval, EngineFile, FileProof, FileRemoval,
    Intent, Writer, STAGING_DIR,
};
use crate::engine::disable::PackageRemoval;
use crate::engine::files;
use crate::engine::lock::RunLock;
use crate::engine::operation::is_interruption;
use crate::engine::patcher;
use crate::engine::state::{
    AppliedDir, AppliedDroplet, AppliedFile, AppliedPatch, DropletStatus, State,
};
use crate::error::{package_list, DropletError};

/// Where the run in progress writes its steps.
pub const JOURNAL_FILE: &str = "/etc/hyprnux/droplets/journal.yaml";
/// The newest journal schema this version reads and writes. Version 2 adds
/// the optional `source_sha256`; version 1 is still read.
pub const JOURNAL_SCHEMA: u32 = 2;
/// The schema of a journal that holds no pin. It is written as version 1 so
/// that an older engine, which refuses any other version, can still resume a
/// run this one cut.
const JOURNAL_SCHEMA_BASE: u32 = 1;

/// What a run does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    Install,
}

/// What a journaled file is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Written {
    /// The droplet's own patch file.
    Patch,
    /// A `files:` entry.
    File,
}

/// One step, written before it is done. Paths are kept as text and
/// checked again before anything is removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "lowercase")]
pub enum Step {
    /// A missing folder of the closed list, about to be created.
    Dir { path: String },
    /// A file staged as `staged` in the staging folder, owned, moded and
    /// synced, about to be renamed to `target`.
    File {
        kind: Written,
        target: String,
        staged: String,
        mode: FileMode,
        uid: u32,
        gid: u32,
        sha256: String,
    },
    /// Packages about to be installed.
    Packages { names: Vec<PackageName> },
}

/// The journal file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Journal {
    pub version: u32,
    /// 32 lower-case hex digits, also written in the droplet's record.
    pub run: String,
    pub operation: Operation,
    pub started_at: DateTime<Utc>,
    pub droplet: DropletName,
    pub droplet_version: u32,
    pub repo: String,
    /// The catalogue manifest digest the droplet is laid down from, so that a
    /// resume records the same pin as a finished run would have. Present
    /// only in a version 2 journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
    #[serde(default)]
    pub steps: Vec<Step>,
}

impl Journal {
    /// Reads a journal: schema 1 or 2, a run id, the pin if any, each sha256
    /// and staged name in the shape the engine writes. Anything else refuses
    /// the whole file.
    pub fn parse(bytes: &[u8]) -> Result<Self, DropletError> {
        let invalid = |reason: String| DropletError::JournalInvalid {
            path: JOURNAL_FILE.to_string(),
            reason,
        };
        let journal: Journal = serde_yaml::from_slice(bytes).map_err(|e| invalid(e.to_string()))?;
        if !(JOURNAL_SCHEMA_BASE..=JOURNAL_SCHEMA).contains(&journal.version) {
            return Err(invalid(format!(
                "schema {}, this version reads {JOURNAL_SCHEMA_BASE} to {JOURNAL_SCHEMA}",
                journal.version
            )));
        }
        if let Some(pin) = &journal.source_sha256 {
            if !is_sha256(pin) {
                return Err(invalid(format!("pin '{pin}' is not 64 hex digits")));
            }
        }
        if !is_random_name("", &journal.run) {
            return Err(invalid(format!(
                "run id '{}' is not 32 hex digits",
                journal.run
            )));
        }
        for step in &journal.steps {
            if let Step::File { sha256, staged, .. } = step {
                if !is_sha256(sha256) {
                    return Err(invalid(format!("sha256 '{sha256}' is not 64 hex digits")));
                }
                if !is_staged_name(staged) {
                    return Err(invalid(format!(
                        "staged name '{staged}' is not one the engine makes"
                    )));
                }
            }
        }
        Ok(journal)
    }
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A patch to write: the droplet's own target, the content read by the
/// payload reader, its configuration.
#[derive(Debug, Clone)]
pub struct PatchWrite {
    pub target: PatchTarget,
    pub content: Vec<u8>,
    pub config: PatchConfig,
}

/// A `files:` entry to write, with the content read by the payload reader.
#[derive(Debug, Clone)]
pub struct FileWrite {
    pub spec: FileSpec,
    pub content: Vec<u8>,
}

/// What an earlier version of the droplet left in place that the new one
/// goes on with: the replacement takes the old version out, then
/// lays the new one down, and these are not touched in between. The state
/// holds them all the while, in the record the take-out leaves
/// ([`AppliedDroplet::is_taken_out`]), so that a disable removes them even
/// if the laying down never ends.
#[derive(Debug, Clone, Default)]
pub struct Carried {
    /// Packages the old version added and the new one lists too: still
    /// installed, so the install does not add them again. The record that
    /// commits keeps them as added, so that a disable removes them.
    pub packages: Vec<PackageName>,
    /// Folders the old version made that hold other things: they stay, and
    /// the record keeps them for a later disable.
    pub dirs: Vec<AppliedDir>,
}

/// Everything one droplet's install writes, in this order: patches, files,
/// packages; then the check that DKMS built its modules.
#[derive(Debug, Clone)]
pub struct DropletWrites {
    pub name: DropletName,
    pub version: u32,
    pub repo: String,
    /// sha256 of the catalogue manifest the payloads were read through, 64
    /// lower-case hex digits; `None` for a droplet that does not come from
    /// the catalogue. It travels through the journal into the record.
    pub source_sha256: Option<String>,
    pub patches: Vec<PatchWrite>,
    pub files: Vec<FileWrite>,
    pub packages: Vec<PackageName>,
    /// `kernel.dkms_built`, checked once the packages are in.
    pub dkms_built: Option<DkmsBuilt>,
    /// What an earlier version left and this one goes on with; empty for a
    /// first install.
    pub carried: Carried,
    /// The droplets this one requires: an install that goes on after a
    /// failure skips it when one of them is not applied.
    pub requires: Vec<DropletName>,
}

/// The package step of a run, given by the caller (the system
/// package manager runs behind it; tests give a fake). Its removal takes back
/// what a droplet added when its DKMS modules are not built.
pub trait PackageStep: PackageRemoval {
    /// Installs `names` and returns those it added: absent before, present
    /// after. On error, nothing it added is left installed.
    fn install(&self, names: &[PackageName]) -> Result<Vec<PackageName>, DropletError>;

    /// Installs `names` again, all installed already, so that their hooks
    /// run once more: a DKMS package builds its modules for every kernel
    /// with headers. It never adds a package (a name not installed is
    /// refused) and so leaves nothing to roll back when it fails.
    fn reinstall(&self, names: &[PackageName]) -> Result<(), DropletError>;

    /// What pacman says about pending system updates, asked right before a
    /// reinstall that would run `pacman -S` without `--needed`. A step that
    /// cannot ask (a test fake) says `Unknown`, which changes nothing.
    fn updates(&self) -> SystemUpdates {
        SystemUpdates::Unknown
    }
}

/// What a rollback or a resume did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunReport {
    pub droplet: DropletName,
    /// The run had ended (its state written): only the journal was left,
    /// and it is removed.
    pub finished: bool,
    /// Files and folders removed with their proof.
    pub removed: usize,
    /// Each file or folder kept, with why: the droplet is `partial`.
    pub kept: Vec<String>,
    /// Packages kept: the droplet is `partial` with them.
    pub packages_kept: Vec<PackageName>,
    /// Names left in the staging folder, never removed.
    pub staging_left: Vec<String>,
}

impl RunReport {
    pub fn partial(&self) -> bool {
        !self.kept.is_empty() || !self.packages_kept.is_empty()
    }

    /// One line for the user.
    pub fn summary(&self) -> String {
        let name = &self.droplet;
        if self.finished {
            return format!("the run of droplet '{name}' had ended: its journal is removed");
        }
        let mut text = format!("{} files and folders removed", self.removed);
        if self.partial() {
            let packages: Vec<&str> = self.packages_kept.iter().map(|p| p.as_str()).collect();
            text.push_str(&format!(
                ", droplet '{name}' is partial (kept: {}; packages kept: {})",
                if self.kept.is_empty() {
                    "none".to_string()
                } else {
                    self.kept.join("; ")
                },
                if packages.is_empty() {
                    "none".to_string()
                } else {
                    packages.join(", ")
                }
            ));
        } else {
            text.push_str(&format!(", droplet '{name}' is not applied"));
        }
        if !self.staging_left.is_empty() {
            text.push_str(&format!(
                "; left in {STAGING_DIR}: {}",
                self.staging_left.join(", ")
            ));
        }
        text
    }
}

/// Installs one droplet under the lock, journaled step by step. On
/// success the droplet is recorded `applied`, the state written, then the
/// journal removed. On failure the run is rolled back from its journal and
/// the error says what was kept; nothing is recorded unless something is
/// kept (`partial`). Refused before anything is written: a lock taken
/// under another root, a droplet the state already records (but for the
/// record a replacement left, [`AppliedDroplet::is_taken_out`]), a journal
/// left by a run not resumed yet.
/// The droplet is the whole command: its history entry is its own (see
/// [`apply_droplet_in`]).
pub fn apply_droplet(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    writes: &DropletWrites,
    packages: &dyn PackageStep,
) -> Result<AppliedDroplet, DropletError> {
    apply_droplet_in(writer, lock, state, writes, packages, None)
}

/// [`apply_droplet`] as one droplet of the install `command` (32 hex
/// digits): its history entry is the command's, so that undo reverts the
/// whole command. `None`: the run id names the command.
pub fn apply_droplet_in(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    writes: &DropletWrites,
    packages: &dyn PackageStep,
    command: Option<&str>,
) -> Result<AppliedDroplet, DropletError> {
    if let Some(spec) = &writes.dkms_built {
        check_series_covered(writer, spec, &writes.name, None)?;
    }
    let mut run = Run::begin(writer, lock, state, writes, command)?;
    let mut done = Done::default();
    if let Err(cause) = run.write_all(writes, packages, &mut done) {
        return Err(run.roll_back(state, done.added, cause));
    }
    run.commit(state, writes, done)
}

/// Resumes the run a cut left, if any: called by every run that writes,
/// once it holds the lock, before it reads anything else. Without a
/// journal: `None`. A journal whose run ended (the state records the
/// droplet with its run id) is only removed. Otherwise every file and
/// folder of the journal is removed with its proof, the packages are kept,
/// and the droplet is recorded `partial` if anything is kept. The state is
/// written before the journal is removed. A droplet the state records from
/// another run stops the resume, unless that record is the one a
/// replacement left ([`AppliedDroplet::is_taken_out`]): the run was a laying
/// down that was cut, and what it kept is merged into that record.
pub fn resume(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
) -> Result<Option<RunReport>, DropletError> {
    check_lock(writer, lock)?;
    let Some(bytes) = writer.read(EngineFile::Journal)? else {
        return Ok(None);
    };
    let journal = Journal::parse(&bytes)?;
    if let Some(recorded) = state.get_droplet(&journal.droplet) {
        if recorded.run == journal.run {
            writer.discard(EngineFile::Journal)?;
            writer.checkpoint();
            return Ok(Some(RunReport {
                droplet: journal.droplet,
                finished: true,
                removed: 0,
                kept: Vec::new(),
                packages_kept: Vec::new(),
                staging_left: Vec::new(),
            }));
        }
        if !recorded.is_taken_out() {
            return Err(DropletError::RunRefused(format!(
                "the journal names droplet '{}', which the state records from another run",
                journal.droplet
            )));
        }
    }
    let undone = undo(writer, &journal, PackagesRan::Unknown);
    finish(writer, state, &journal, undone, "resume", "").map(Some)
}

/// Refuses a lock taken under another root than the writer's.
pub(crate) fn check_lock(writer: &Writer, lock: &RunLock) -> Result<(), DropletError> {
    if lock.root() != writer.root() {
        return Err(DropletError::RunRefused(
            "the lock was taken under another root".to_string(),
        ));
    }
    Ok(())
}

/// Refuses to start while a journal is on disk: the run that left it is
/// resumed first. The one definition of that refusal, for a run that is
/// about to write and for the take-out that comes before it.
pub(crate) fn check_no_journal(writer: &Writer) -> Result<(), DropletError> {
    if writer.read(EngineFile::Journal)?.is_some() {
        return Err(DropletError::RunRefused(
            "a journal is left by a run that is not resumed".to_string(),
        ));
    }
    Ok(())
}

/// What the steps of a run gave.
#[derive(Default)]
struct Done {
    patches: Vec<AppliedPatch>,
    files: Vec<AppliedFile>,
    dirs: Vec<AppliedDir>,
    /// `Some` once the package step returned: the names it added.
    added: Option<Vec<PackageName>>,
}

/// A run in progress: its journal, written before each step.
struct Run<'a> {
    writer: &'a Writer,
    journal: Journal,
    kind: Written,
    /// The install command this run is part of (its history entry).
    command: String,
}

impl<'a> Run<'a> {
    fn begin(
        writer: &'a Writer,
        lock: &RunLock,
        state: &State,
        writes: &DropletWrites,
        command: Option<&str>,
    ) -> Result<Self, DropletError> {
        if let Some(command) = command {
            if !is_random_name("", command) {
                return Err(DropletError::RunRefused(format!(
                    "command id '{command}' is not 32 hex digits"
                )));
            }
        }
        check_lock(writer, lock)?;
        // The record a replacement left is the only one a run starts from.
        if state
            .get_droplet(&writes.name)
            .is_some_and(|recorded| !recorded.is_taken_out())
        {
            return Err(DropletError::RunRefused(format!(
                "droplet '{}' is already recorded in the state",
                writes.name
            )));
        }
        check_no_journal(writer)?;
        let run = random_name("").map_err(|source| DropletError::WriteFailed {
            path: JOURNAL_FILE.to_string(),
            step: "naming the run",
            source,
        })?;
        let command = command.map_or_else(|| run.clone(), str::to_string);
        let run = Self {
            writer,
            journal: Journal {
                version: if writes.source_sha256.is_some() {
                    JOURNAL_SCHEMA
                } else {
                    JOURNAL_SCHEMA_BASE
                },
                run,
                operation: Operation::Install,
                started_at: Utc::now(),
                droplet: writes.name.clone(),
                droplet_version: writes.version,
                repo: writes.repo.clone(),
                source_sha256: writes.source_sha256.clone(),
                steps: Vec::new(),
            },
            kind: Written::Patch,
            command,
        };
        run.write()?;
        Ok(run)
    }

    fn write(&self) -> Result<(), DropletError> {
        let yaml = serde_yaml::to_string(&self.journal)?;
        self.writer.replace(EngineFile::Journal, yaml.as_bytes())?;
        self.writer.checkpoint();
        Ok(())
    }

    fn record(&mut self, step: Step) -> Result<(), DropletError> {
        self.journal.steps.push(step);
        self.write()
    }

    fn write_all(
        &mut self,
        writes: &DropletWrites,
        packages: &dyn PackageStep,
        done: &mut Done,
    ) -> Result<(), DropletError> {
        let writer = self.writer;
        for patch in &writes.patches {
            self.kind = Written::Patch;
            let result = patcher::apply_patch_with(
                writer,
                &patch.target,
                &writes.name,
                &patch.content,
                &patch.config,
                self,
            )?;
            done.patches
                .push(AppliedPatch::created(&result.target, &result.proof));
        }
        for file in &writes.files {
            self.kind = Written::File;
            let placed = files::apply_file_with(writer, &file.spec, &file.content, self)?;
            done.files.push(placed.file);
            done.dirs.extend(placed.dirs);
        }
        if !writes.packages.is_empty() {
            self.record(Step::Packages {
                names: writes.packages.clone(),
            })?;
            let added = match packages.install(&writes.packages) {
                Ok(added) => added,
                Err(error) => {
                    // A failed step that could not remove what it added:
                    // those are kept, recorded as added (partial).
                    if let DropletError::PackagesLeft { kept, .. } = &error {
                        done.added = Some(
                            kept.iter()
                                .filter(|name| writes.packages.contains(name))
                                .cloned()
                                .collect(),
                        );
                    }
                    return Err(error);
                }
            };
            writer.checkpoint();
            // Only a name the droplet asked for is ever recorded as added.
            done.added = Some(
                added
                    .into_iter()
                    .filter(|name| writes.packages.contains(name))
                    .collect(),
            );
        }
        if let Some(spec) = &writes.dkms_built {
            let reinstall = rebuild_modules(writer, spec, writes, packages, done)?;
            check_modules_built(writer, spec, packages, done, reinstall)?;
        }
        Ok(())
    }

    fn commit(
        self,
        state: &mut State,
        writes: &DropletWrites,
        done: Done,
    ) -> Result<AppliedDroplet, DropletError> {
        let mut added = done.added.clone().unwrap_or_default();
        // A package the old version added and this one lists is
        // still installed, so pacman added nothing; it stays recorded as
        // added, and only a disable removes it.
        for name in &writes.carried.packages {
            if writes.packages.contains(name) && !added.contains(name) {
                added.push(name.clone());
            }
        }
        let listed = writes
            .packages
            .iter()
            .filter(|name| !added.contains(name))
            .cloned()
            .collect();
        let mut dirs = writes.carried.dirs.clone();
        for dir in done.dirs {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        let applied = AppliedDroplet {
            name: writes.name.clone(),
            version: writes.version,
            applied_at: self.journal.started_at,
            patches: done.patches,
            packages_added: added,
            packages_listed: listed,
            repo: writes.repo.clone(),
            source_sha256: writes.source_sha256.clone(),
            files: done.files,
            dirs,
            status: DropletStatus::Applied,
            run: self.journal.run.clone(),
        };
        let before = state.clone();
        state.add_droplet(applied.clone());
        state.record_run("install", &writes.name, &self.command);
        if let Err(cause) = state.save_with(self.writer) {
            *state = before;
            return Err(self.roll_back(state, done.added, cause));
        }
        self.writer.checkpoint();
        self.writer.discard(EngineFile::Journal)?;
        self.writer.checkpoint();
        Ok(applied)
    }

    /// Undoes the journal of this run at once, after `cause`. `added` is
    /// what the package step added, if it returned: those packages are
    /// kept, recorded as added. If it failed, it left nothing. The record a
    /// replacement left stays in the state, with what the rollback kept
    /// merged into it.
    fn roll_back(
        self,
        state: &mut State,
        added: Option<Vec<PackageName>>,
        cause: DropletError,
    ) -> DropletError {
        let ran = match added {
            Some(added) => PackagesRan::Added(added),
            None => PackagesRan::NothingLeft,
        };
        let taken_out = state
            .get_droplet(&self.journal.droplet)
            .is_some_and(AppliedDroplet::is_taken_out);
        let undone = undo(self.writer, &self.journal, ran);
        // A rollback that kept something, or could not finish, leaves a
        // droplet a new run has to settle; so does the record of a
        // replacement, which stays in the state whatever the rollback kept.
        let (outcome, partial) = match finish(
            self.writer,
            state,
            &self.journal,
            undone,
            "rollback",
            &self.command,
        ) {
            Ok(report) => (
                format!("rolled back: {}", report.summary()),
                report.partial() || taken_out,
            ),
            Err(e) => (
                format!("the rollback could not finish ({e}): the next run resumes it"),
                true,
            ),
        };
        DropletError::RolledBack {
            cause: Box::new(cause),
            outcome,
            partial,
        }
    }
}

impl Intent for Run<'_> {
    fn before_mkdir(&mut self, dir: &CreatableDir) -> Result<(), DropletError> {
        self.record(Step::Dir {
            path: dir.to_string(),
        })
    }

    fn mkdir_found_existing(&mut self, dir: &CreatableDir) -> Result<(), DropletError> {
        match self.journal.steps.last() {
            Some(Step::Dir { path }) if path == dir.as_str() => {
                self.journal.steps.pop();
                self.write()
            }
            _ => Ok(()),
        }
    }

    fn before_rename(
        &mut self,
        target: &str,
        staged: &str,
        proof: &FileProof,
    ) -> Result<(), DropletError> {
        self.record(Step::File {
            kind: self.kind,
            target: target.to_string(),
            staged: staged.to_string(),
            mode: proof.mode,
            uid: proof.uid,
            gid: proof.gid,
            sha256: proof.sha256.clone(),
        })
    }

    fn done(&mut self) {
        self.writer.checkpoint();
    }
}

/// `writes` as the install applies it when no bootable kernel is of the
/// series of its `kernel.dkms_built` and that names packages to do without
/// (`skip_when_uncovered`): the same droplet without them and
/// without the module check, and the line that says so. `None`: apply it as
/// it is (the series is covered, or the droplet cannot do without).
pub fn without_uncovered_packages(
    writer: &Writer,
    writes: &DropletWrites,
) -> Option<(DropletWrites, String)> {
    let spec = writes.dkms_built.as_ref()?;
    if spec.skip_when_uncovered.is_empty() {
        return None;
    }
    let detail = series_not_covered(spec, &SystemFacts::read(writer.root()))?;
    let mut adapted = writes.clone();
    adapted
        .packages
        .retain(|p| !spec.skip_when_uncovered.contains(p));
    adapted.dkms_built = None;
    let note = format!(
        "droplet {}: {detail}, so {} is left out and the droplet is applied without it",
        writes.name,
        package_list(&spec.skip_when_uncovered)
    );
    Some((adapted, note))
}

/// The series half of `kernel.dkms_built`, before any write: with
/// no bootable kernel of the series, DKMS has nothing to build for, so the
/// droplet fails here, before pacman, and nothing is installed or removed.
/// `recorded` is the state's record of the droplet when this is a
/// replacement: it then stays as it is, and the message says so.
pub(crate) fn check_series_covered(
    writer: &Writer,
    spec: &DkmsBuilt,
    name: &DropletName,
    recorded: Option<(u32, DropletStatus)>,
) -> Result<(), DropletError> {
    let facts = SystemFacts::read(writer.root());
    let Some(detail) = series_not_covered(spec, &facts) else {
        return Ok(());
    };
    let modules: Vec<String> = spec.modules.iter().map(|m| m.to_string()).collect();
    let stays = match recorded {
        None => format!("droplet '{name}' is not applied"),
        Some((version, DropletStatus::Applied)) => {
            format!("droplet '{name}' stays applied at version {version}")
        }
        Some((version, DropletStatus::Partial)) => {
            format!("droplet '{name}' stays recorded partial (version {version})")
        }
    };
    Err(DropletError::KernelSeriesNotCovered {
        modules: modules.join(", "),
        series: spec.series.as_str().to_string(),
        detail,
        removal: format!("Nothing was installed or removed; {stays}"),
    })
}

/// The repair of a droplet the state records whole at the shipped version whose module is not
/// built: its `*-dkms` packages are installed again (`PackageStep::reinstall`, pacman -S
/// without --needed, so the DKMS hook builds for every kernel with headers), then the
/// kernels are read again. Nothing else: no journal, no patch, no file, no state write,
/// no package added or removed. Returns the packages installed again (empty: the module is
/// built by now, nothing was needed). Errors leave the record as it is (applied whole):
/// - no kernel of the series left: [`check_series_covered`] ("stays applied at version N");
/// - a signal noted while pacman ran: that error as it is, for the caller to read as the
///   run's interruption ([`is_interruption`]), the module not read again;
/// - the module is neither built nor plainly "not built" (kernels or index unreadable, say):
///   no pacman, `ModuleNotBuilt` with that detail, so a success is never reported on a guess;
/// - system updates pending ([`PackageStep::updates`]): no pacman, `ModuleNotBuilt` whose
///   detail ends "(a system update is needed first, so X was not installed again)";
/// - pacman failed: the module is read again; still not built: `ModuleNotBuilt` whose
///   detail ends "(installing X again failed: <pacman error>)"; built after all: the pacman
///   error as it is;
/// - the module still not built: `ModuleNotBuilt` (`KernelSeriesNotCovered` if the series was
///   lost meanwhile), whose removal text says "nothing was taken out, laid down or removed;
///   droplet 'x' stays applied at version N".
pub(crate) fn reinstall_repair(
    writer: &Writer,
    lock: &RunLock,
    spec: &DkmsBuilt,
    writes: &DropletWrites,
    packages: &dyn PackageStep,
) -> Result<Vec<PackageName>, DropletError> {
    check_lock(writer, lock)?;
    let recorded = Some((writes.version, DropletStatus::Applied));
    check_series_covered(writer, spec, &writes.name, recorded)?;
    let facts = SystemFacts::read(writer.root());
    // Built meanwhile: nothing to do. Any other state than "not built" (an unreadable index,
    // say) is no ground for pacman and no ground for a success either.
    let not_built = match check_dkms_built(spec, &facts) {
        Ok(_) => return Ok(Vec::new()),
        Err(detail) if dkms_compat(spec, &facts) != Some(CompatCode::ModuleNotBuilt) => {
            return Err(not_built_error(spec, &facts, detail, not_touched(writes)));
        }
        Err(detail) => detail,
    };
    let again = rebuild_packages(&writes.packages);
    if again.is_empty() {
        return Err(DropletError::InstallRefused(format!(
            "droplet '{}' has no DKMS package to install again",
            writes.name
        )));
    }
    // With updates waiting, `pacman -S` would upgrade part of the system
    // only: nothing is installed again, and the droplet stays as it is.
    if packages.updates() == SystemUpdates::Pending {
        let detail = format!(
            "{not_built} (a system update is needed first, so {} was not installed again)",
            package_list(&again)
        );
        return Err(not_built_error(spec, &facts, detail, not_touched(writes)));
    }
    let failed = match packages.reinstall(&again) {
        Ok(()) => None,
        Err(error) if is_interruption(&error) => return Err(error),
        Err(error) => Some(error),
    };
    let facts = SystemFacts::read(writer.root());
    let Err(mut detail) = check_dkms_built(spec, &facts) else {
        return failed.map_or(Ok(again), Err);
    };
    if let Some(error) = failed {
        detail = format!(
            "{detail} (installing {} again failed: {error})",
            package_list(&again)
        );
    }
    Err(not_built_error(spec, &facts, detail, not_touched(writes)))
}

/// The removal text of a repair that touched nothing.
fn not_touched(writes: &DropletWrites) -> String {
    format!(
        "nothing was taken out, laid down or removed; droplet '{}' stays applied at version {}",
        writes.name, writes.version
    )
}

/// Builds again the modules a package that was already installed did not
/// build: pacman's `--needed` skipped such a package, so its DKMS hook did
/// not run for a kernel that came after it (a repair, an upgrade, a droplet
/// whose packages were there before). When the kernels show a module of the
/// spec not built, the DKMS packages of the droplet (`*-dkms` names) are
/// installed again, those this run added left out: their hook has just run;
/// none: nothing is reinstalled. `Ok(None)` when
/// nothing needed doing or the reinstall went through; `Ok(Some(why))` when
/// it failed, for [`check_modules_built`] to say, since the check that
/// follows decides what a module still missing means. A signal noted while
/// pacman ran is no such failure: the run stops with it, as an install does.
/// With system updates pending nothing is installed again: that is a
/// `Some(why)` too, which says an update is needed first.
fn rebuild_modules(
    writer: &Writer,
    spec: &DkmsBuilt,
    writes: &DropletWrites,
    packages: &dyn PackageStep,
    done: &Done,
) -> Result<Option<String>, DropletError> {
    let facts = SystemFacts::read(writer.root());
    if dkms_compat(spec, &facts) != Some(CompatCode::ModuleNotBuilt) {
        return Ok(None);
    }
    let added = done.added.as_deref().unwrap_or_default();
    let again: Vec<PackageName> = rebuild_packages(&writes.packages)
        .into_iter()
        .filter(|name| !added.contains(name))
        .collect();
    if again.is_empty() {
        return Ok(None);
    }
    // With updates waiting, `pacman -S` would upgrade part of the system
    // only: it is not run, and the check that follows says why.
    if packages.updates() == SystemUpdates::Pending {
        return Ok(Some(format!(
            "a system update is needed first, so {} was not installed again",
            package_list(&again)
        )));
    }
    match packages.reinstall(&again) {
        Ok(()) => Ok(None),
        Err(error) if is_interruption(&error) => Err(error),
        Err(error) => Ok(Some(format!(
            "installing {} again failed: {error}",
            package_list(&again)
        ))),
    }
}

/// The `kernel.dkms_built` check of a droplet, once its packages are in:
/// the kernels are read again, after pacman and its DKMS hook.
/// When a module is not built, the packages this droplet added are removed
/// first; once they are gone the droplet leaves nothing and is not
/// recorded. If that removal fails, they are kept and recorded as added
/// (partial). `reinstall` is why the reinstall of [`rebuild_modules`]
/// failed, if it did: the error says so. Reads files only; the removal is
/// the caller's step.
fn check_modules_built(
    writer: &Writer,
    spec: &DkmsBuilt,
    packages: &dyn PackageStep,
    done: &mut Done,
    reinstall: Option<String>,
) -> Result<(), DropletError> {
    let facts = SystemFacts::read(writer.root());
    let Err(mut detail) = check_dkms_built(spec, &facts) else {
        return Ok(());
    };
    if let Some(why) = reinstall {
        detail = format!("{detail} ({why})");
    }
    let added = done.added.clone().unwrap_or_default();
    let removal = if added.is_empty() {
        "it added no package".to_string()
    } else {
        match packages.remove(&added) {
            Ok(_) => {
                done.added = None;
                format!(
                    "the packages it added are removed ({})",
                    package_list(&added)
                )
            }
            Err(e) => format!("removing the packages it added failed ({e}): they are kept"),
        }
    };
    Err(not_built_error(spec, &facts, detail, removal))
}

/// The error for a module not built on `facts`: no kernel of the series left
/// is `KernelSeriesNotCovered` (one went away since the first check: the same
/// outcome as before pacman, so the same exit code), else `ModuleNotBuilt`.
fn not_built_error(
    spec: &DkmsBuilt,
    facts: &SystemFacts,
    detail: String,
    removal: String,
) -> DropletError {
    let modules: Vec<String> = spec.modules.iter().map(|m| m.to_string()).collect();
    let (modules, series) = (modules.join(", "), spec.series.as_str().to_string());
    if series_not_covered(spec, facts).is_some() {
        return DropletError::KernelSeriesNotCovered {
            modules,
            series,
            detail,
            removal,
        };
    }
    DropletError::ModuleNotBuilt {
        modules,
        series,
        detail,
        removal,
    }
}

/// What is known of the package step of the journal being undone.
enum PackagesRan {
    /// A resume: it may have run, in part or whole. Kept, listed.
    Unknown,
    /// It failed or never ran: it left nothing.
    NothingLeft,
    /// It returned these added packages: kept, recorded as added.
    Added(Vec<PackageName>),
}

/// What undoing a journal kept.
#[derive(Default)]
struct Undone {
    removed: usize,
    patches: Vec<AppliedPatch>,
    files: Vec<AppliedFile>,
    dirs: Vec<AppliedDir>,
    kept: Vec<String>,
    packages_added: Vec<PackageName>,
    packages_listed: Vec<PackageName>,
    staging: Vec<String>,
}

/// Undoes the steps of `journal`, last first. Nothing is removed without
/// its proof, and no package is ever removed.
fn undo(writer: &Writer, journal: &Journal, ran: PackagesRan) -> Undone {
    let mut undone = Undone::default();
    for step in journal.steps.iter().rev() {
        match step {
            Step::Dir { path } => undo_dir(writer, path, &mut undone),
            Step::File {
                kind,
                target,
                staged,
                mode,
                uid,
                gid,
                sha256,
            } => {
                let proof = FileProof {
                    sha256: sha256.clone(),
                    mode: *mode,
                    uid: *uid,
                    gid: *gid,
                };
                undo_file(writer, journal, *kind, target, &proof, &mut undone);
                undo_staged(writer, staged, &proof, &mut undone);
            }
            Step::Packages { names } => match &ran {
                PackagesRan::Unknown => undone.packages_listed.extend(names.iter().cloned()),
                PackagesRan::NothingLeft => {}
                PackagesRan::Added(added) => undone.packages_added.extend(added.iter().cloned()),
            },
        }
    }
    undone
}

fn undo_dir(writer: &Writer, path: &str, undone: &mut Undone) {
    let reason = match CreatableDir::new(path.to_string()) {
        Err(e) => format!("{e}: never touched"),
        Ok(dir) => match writer.remove_dir(dir.as_str()) {
            Ok(DirRemoval::Removed) => {
                undone.removed += 1;
                return;
            }
            Ok(DirRemoval::Missing) => return,
            Ok(DirRemoval::NotEmpty) => "something else lives in it".to_string(),
            Ok(DirRemoval::Changed(reason)) => reason,
            Err(e) => format!("its removal failed ({e})"),
        },
    };
    undone.kept.push(format!("{path} ({reason})"));
    undone.dirs.push(AppliedDir {
        path: PathBuf::from(path),
    });
}

fn undo_file(
    writer: &Writer,
    journal: &Journal,
    kind: Written,
    target: &str,
    proof: &FileProof,
    undone: &mut Undone,
) {
    let checked = match kind {
        Written::Patch => PatchTarget::new(target.to_string()).and_then(|t| {
            if t == PatchTarget::for_droplet(&journal.droplet) {
                Ok(t.to_string())
            } else {
                Err(DropletError::InvalidPatchTarget(format!(
                    "{target} is not the own patch file of droplet {}",
                    journal.droplet
                )))
            }
        }),
        Written::File => SystemPath::new(target.to_string()).map(|p| p.to_string()),
    };
    let reason = match checked {
        Err(e) => format!("{e}: never touched"),
        Ok(target) => match writer.remove_file(&target, proof) {
            Ok(FileRemoval::Removed) => {
                undone.removed += 1;
                return;
            }
            Ok(FileRemoval::Missing) => return,
            Ok(FileRemoval::Changed(reason)) => reason,
            Ok(FileRemoval::Replaced) => "it was swapped during the removal and put back".into(),
            Ok(FileRemoval::LeftInStaging(name)) => format!(
                "it was swapped during the removal; the moved file is left in the staging \
                 folder as {name}"
            ),
            Err(e) => format!("its removal failed ({e})"),
        },
    };
    undone.kept.push(format!("{target} ({reason})"));
    let target = PathBuf::from(target);
    match kind {
        Written::Patch => undone.patches.push(AppliedPatch {
            target,
            checksum: proof.sha256.clone(),
            created: true,
            mode: proof.mode,
            uid: proof.uid,
            gid: proof.gid,
            sha256: proof.sha256.clone(),
        }),
        Written::File => undone.files.push(AppliedFile {
            target,
            mode: proof.mode,
            uid: proof.uid,
            gid: proof.gid,
            sha256: proof.sha256.clone(),
        }),
    }
}

/// The staged copy a cut may leave before the rename: removed only if it
/// is the file journaled.
fn undo_staged(writer: &Writer, staged: &str, proof: &FileProof, undone: &mut Undone) {
    let path = format!("{STAGING_DIR}/{staged}");
    // A missing staging folder is made (0700, as every run makes it), so
    // that a staged name is simply missing; a refused one is reported by
    // the removal below.
    let _ = writer.check_staging();
    let note = match writer.remove_file(&path, proof) {
        Ok(FileRemoval::Removed) => {
            undone.removed += 1;
            return;
        }
        Ok(FileRemoval::Missing) => return,
        Ok(FileRemoval::Changed(reason)) => reason,
        Ok(other) => format!("{other:?}"),
        Err(e) => format!("its removal failed ({e})"),
    };
    undone.staging.push(format!("{staged} ({note})"));
}

/// Records what `undone` kept (`partial`), writes the state if it changed,
/// then removes the journal. `operation` and `command` name the
/// history entry (an empty command: one undo never reverts).
///
/// If the state holds the record a replacement left
/// ([`AppliedDroplet::is_taken_out`]), what the run kept is merged into it:
/// its packages added come first, then those of the run; the packages the
/// run only listed are those not added already; the folders are the union.
/// Everything else comes from the journal. When the run kept nothing, the
/// record stays as it is and the state is not written.
fn finish(
    writer: &Writer,
    state: &mut State,
    journal: &Journal,
    undone: Undone,
    operation: &str,
    command: &str,
) -> Result<RunReport, DropletError> {
    let mut packages_kept = undone.packages_added.clone();
    packages_kept.extend(undone.packages_listed.iter().cloned());
    let kept_any = !undone.kept.is_empty() || !packages_kept.is_empty();
    if kept_any {
        let taken_out = state
            .get_droplet(&journal.droplet)
            .filter(|recorded| recorded.is_taken_out())
            .cloned();
        let (mut packages_added, mut dirs) = taken_out
            .map(|recorded| (recorded.packages_added, recorded.dirs))
            .unwrap_or_default();
        for package in undone.packages_added {
            if !packages_added.contains(&package) {
                packages_added.push(package);
            }
        }
        for dir in undone.dirs {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        let packages_listed = undone
            .packages_listed
            .into_iter()
            .filter(|package| !packages_added.contains(package))
            .collect();
        state.add_droplet(AppliedDroplet {
            name: journal.droplet.clone(),
            version: journal.droplet_version,
            applied_at: journal.started_at,
            patches: undone.patches,
            packages_added,
            packages_listed,
            repo: journal.repo.clone(),
            source_sha256: journal.source_sha256.clone(),
            files: undone.files,
            dirs,
            status: DropletStatus::Partial,
            run: journal.run.clone(),
        });
        state.record_run(operation, &journal.droplet, command);
        state.save_with(writer)?;
        writer.checkpoint();
    }
    writer.discard(EngineFile::Journal)?;
    writer.checkpoint();

    let handled: Vec<&str> = journal
        .steps
        .iter()
        .filter_map(|step| match step {
            Step::File { staged, .. } => Some(staged.as_str()),
            _ => None,
        })
        .collect();
    let mut staging_left = undone.staging;
    staging_left.extend(
        writer
            .staging_names()
            .unwrap_or_default()
            .into_iter()
            .filter(|name| !handled.contains(&name.as_str())),
    );
    Ok(RunReport {
        droplet: journal.droplet.clone(),
        finished: false,
        removed: undone.removed,
        kept: undone.kept,
        packages_kept,
        staging_left,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::droplet::PatchMode;
    use crate::core::system::{KERNEL_IMAGE, MODULES_DIR};
    use crate::core::types::{KernelVersion, ModuleName, RelPath};
    use crate::engine::atomic_write::OwnerPolicy;
    use crate::test_dirs::scratch;
    use sha2::{Digest, Sha256};
    use std::cell::{Cell, RefCell};
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::path::Path;
    use tempfile::TempDir;
    use walkdir::WalkDir;

    const FILE: &str = "/etc/libcamera/ipa/simple/x.yaml";
    const BODY: &[u8] = b"version: 1\n";

    /// A test root with `/etc/hyprnux/droplets` and `hyprland.d`, all
    /// `0755`, owned by the user running the tests, who is the owner of
    /// the policy.
    struct Bench {
        dir: TempDir,
        uid: u32,
    }

    impl Bench {
        fn new() -> Self {
            let dir = scratch("journal-");
            for part in [
                "etc",
                "etc/hyprnux",
                "etc/hyprnux/droplets",
                "etc/hyprnux/hyprland.d",
            ] {
                fs::create_dir(dir.path().join(part)).unwrap();
                fs::set_permissions(dir.path().join(part), Permissions::from_mode(0o755)).unwrap();
            }
            let uid = fs::metadata(dir.path()).unwrap().uid();
            Self { dir, uid }
        }

        fn writer(&self) -> Writer {
            Writer::with_root(self.dir.path(), OwnerPolicy::with_uid(self.uid))
        }

        fn path(&self, system_path: &str) -> PathBuf {
            self.dir.path().join(system_path.trim_start_matches('/'))
        }

        fn load(&self) -> State {
            State::load_under(self.dir.path(), &[self.uid]).unwrap()
        }

        fn journal_exists(&self) -> bool {
            fs::symlink_metadata(self.path(JOURNAL_FILE)).is_ok()
        }

        fn staging_names(&self) -> Vec<String> {
            match fs::read_dir(self.path(STAGING_DIR)) {
                Ok(entries) => entries
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect(),
                Err(_) => Vec::new(),
            }
        }

        /// Every entry under the root, links never followed; `all: false`
        /// leaves out the engine's own folder (state, journal, staging).
        fn tree(&self, all: bool) -> Vec<String> {
            WalkDir::new(self.dir.path())
                .follow_links(false)
                .sort_by_file_name()
                .into_iter()
                .map(|e| e.unwrap())
                .filter(|e| {
                    let rel = e.path().strip_prefix(self.dir.path()).unwrap();
                    all || !rel.starts_with("etc/hyprnux/droplets")
                })
                .map(|e| {
                    let meta = fs::symlink_metadata(e.path()).unwrap();
                    let rel = e.path().strip_prefix(self.dir.path()).unwrap().display();
                    let what = if meta.file_type().is_symlink() {
                        "link".to_string()
                    } else if meta.is_file() {
                        hex::encode(Sha256::digest(fs::read(e.path()).unwrap()))
                    } else {
                        "dir".to_string()
                    };
                    format!("{rel} {what} {:o} {}", meta.mode() & 0o7777, meta.nlink())
                })
                .collect()
        }
    }

    fn name(text: &str) -> DropletName {
        DropletName::new(text.to_string()).unwrap()
    }

    fn package(text: &str) -> PackageName {
        PackageName::new(text.to_string()).unwrap()
    }

    fn writes() -> DropletWrites {
        DropletWrites {
            name: name("t"),
            version: 1,
            repo: "official".to_string(),
            source_sha256: None,
            patches: vec![PatchWrite {
                target: PatchTarget::for_droplet(&name("t")),
                content: b"x = 1\n".to_vec(),
                config: PatchConfig {
                    mode: PatchMode::Append,
                    file: RelPath::new("patches/x.lua".to_string()).unwrap(),
                    pattern: None,
                    start: None,
                    end: None,
                    comment_style: None,
                },
            }],
            files: vec![FileWrite {
                spec: FileSpec {
                    source: RelPath::new("files/x.yaml".to_string()).unwrap(),
                    target: SystemPath::new(FILE.to_string()).unwrap(),
                    mode: FileMode::default(),
                },
                content: BODY.to_vec(),
            }],
            packages: vec![package("t-tools"), package("t-data")],
            dkms_built: None,
            carried: Carried::default(),
            requires: Vec::new(),
        }
    }

    /// A package step the test drives; it counts its calls.
    struct Fake<F: Fn(&[PackageName]) -> Result<Vec<PackageName>, DropletError>> {
        step: F,
        calls: Cell<usize>,
        /// The packages of each reinstall asked for.
        reinstalled: RefCell<Vec<Vec<PackageName>>>,
        /// What a reinstall does once it is noted: a DKMS hook that builds
        /// the module, or a failure. It succeeds and does nothing by default.
        on_reinstall: Box<dyn Fn() -> Result<(), DropletError>>,
        /// What the step says about pending updates when it is asked.
        updates: Cell<SystemUpdates>,
        /// How many times it was asked.
        asked: Cell<usize>,
    }

    impl<F: Fn(&[PackageName]) -> Result<Vec<PackageName>, DropletError>> PackageStep for Fake<F> {
        fn install(&self, names: &[PackageName]) -> Result<Vec<PackageName>, DropletError> {
            self.calls.set(self.calls.get() + 1);
            (self.step)(names)
        }

        fn reinstall(&self, names: &[PackageName]) -> Result<(), DropletError> {
            self.reinstalled.borrow_mut().push(names.to_vec());
            (self.on_reinstall)()
        }

        fn updates(&self) -> SystemUpdates {
            self.asked.set(self.asked.get() + 1);
            self.updates.get()
        }
    }

    impl<F: Fn(&[PackageName]) -> Result<Vec<PackageName>, DropletError>> PackageRemoval for Fake<F> {
        fn remove(&self, _names: &[PackageName]) -> Result<Vec<PackageName>, DropletError> {
            Ok(Vec::new())
        }
    }

    fn fake<F: Fn(&[PackageName]) -> Result<Vec<PackageName>, DropletError>>(step: F) -> Fake<F> {
        Fake {
            step,
            calls: Cell::new(0),
            reinstalled: RefCell::new(Vec::new()),
            on_reinstall: Box::new(|| Ok(())),
            updates: Cell::new(SystemUpdates::Unknown),
            asked: Cell::new(0),
        }
    }

    /// A bootable kernel of the bench root, `dep` as its `modules.dep`;
    /// returns that file.
    fn put_kernel(b: &Bench, release: &str, dep: &str) -> PathBuf {
        let dir = b.path(MODULES_DIR).join(release);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(KERNEL_IMAGE), "").unwrap();
        fs::write(dir.join("modules.dep"), dep).unwrap();
        fs::write(dir.join("modules.builtin"), "").unwrap();
        dir.join("modules.dep")
    }

    /// What DKMS leaves in `modules.dep` once `hm1092` is built.
    const BUILT_DEP: &str = "updates/dkms/hm1092.ko.zst:\n";

    /// A droplet that is one DKMS package and the module it must build.
    fn dkms_writes() -> DropletWrites {
        DropletWrites {
            patches: Vec::new(),
            files: Vec::new(),
            packages: vec![package("t-camera-dkms")],
            dkms_built: Some(DkmsBuilt {
                series: KernelVersion::new("7.3".to_string()).unwrap(),
                modules: vec![ModuleName::new("hm1092".to_string()).unwrap()],
                skip_when_uncovered: Vec::new(),
            }),
            ..writes()
        }
    }

    fn failed_step() -> DropletError {
        DropletError::PacmanFailed {
            action: "-S",
            status: "exit 1 (fake)".to_string(),
            outcome: "added packages are removed, nothing is applied".to_string(),
        }
    }

    // The DKMS package was installed before, so `--needed` added nothing
    // and its hook did not run for the kernel: it is installed again, and
    // once the module is built the droplet is applied with nothing recorded
    // as added.
    #[test]
    fn test_installed_dkms_package_is_reinstalled_then_the_check_passes() {
        let b = Bench::new();
        let dep = put_kernel(&b, "7.3.6-arch1-2", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let mut step = fake(|_| Ok(Vec::new()));
        step.on_reinstall = Box::new(move || {
            fs::write(&dep, BUILT_DEP).unwrap();
            Ok(())
        });

        let applied = apply_droplet(&w, &lock, &mut state, &dkms_writes(), &step).unwrap();

        assert_eq!(applied.status, DropletStatus::Applied);
        assert!(applied.packages_added.is_empty());
        assert_eq!(*step.reinstalled.borrow(), [vec![package("t-camera-dkms")]]);
        assert!(!b.journal_exists());
    }

    // The module is still missing after the reinstall: the droplet is not
    // recorded, the error is the usual one, and nothing else is tried.
    #[test]
    fn test_module_still_missing_after_the_reinstall_is_refused() {
        let b = Bench::new();
        put_kernel(&b, "7.3.6-arch1-2", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let step = fake(|_| Ok(Vec::new()));

        let text = apply_droplet(&w, &lock, &mut state, &dkms_writes(), &step)
            .unwrap_err()
            .to_string();

        assert!(
            text.contains("kernel 7.3.6-arch1-2: hm1092 not built"),
            "{text}"
        );
        assert!(text.contains("it added no package"), "{text}");
        assert!(!text.contains("again failed"), "{text}");
        assert_eq!(step.reinstalled.borrow().len(), 1);
        assert!(b.load().get_droplet(&name("t")).is_none());
        assert!(!b.journal_exists());
    }

    // A reinstall that fails is said in the error of the check that follows.
    #[test]
    fn test_failed_reinstall_is_said_in_the_check_error() {
        let b = Bench::new();
        put_kernel(&b, "7.3.6-arch1-2", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let mut step = fake(|_| Ok(Vec::new()));
        step.on_reinstall = Box::new(|| Err(failed_step()));

        let text = apply_droplet(&w, &lock, &mut state, &dkms_writes(), &step)
            .unwrap_err()
            .to_string();

        assert!(
            text.contains("hm1092 not built (installing t-camera-dkms again failed"),
            "{text}"
        );
        assert!(text.contains("exit 1 (fake)"), "{text}");
        assert!(b.load().get_droplet(&name("t")).is_none());
    }

    // A package this run just added is not installed again: its hook has
    // just run, and the module is still missing, so the droplet is refused.
    #[test]
    fn test_a_package_this_run_added_is_not_reinstalled() {
        let b = Bench::new();
        put_kernel(&b, "7.3.6-arch1-2", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let step = fake(|_| Ok(vec![package("t-camera-dkms")]));

        let text = apply_droplet(&w, &lock, &mut state, &dkms_writes(), &step)
            .unwrap_err()
            .to_string();

        assert!(text.contains("hm1092 not built"), "{text}");
        assert!(step.reinstalled.borrow().is_empty());
        assert!(b.load().get_droplet(&name("t")).is_none());
    }

    // Updates are waiting: `pacman -S` would upgrade part of the system, so
    // nothing is installed again, and the check that follows says that a
    // system update is needed first. Nothing is recorded.
    #[test]
    fn test_pending_updates_stop_the_reinstall_and_the_check_says_why() {
        let b = Bench::new();
        put_kernel(&b, "7.3.6-arch1-2", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let step = fake(|_| Ok(Vec::new()));
        step.updates.set(SystemUpdates::Pending);

        let error = apply_droplet(&w, &lock, &mut state, &dkms_writes(), &step).unwrap_err();

        let DropletError::RolledBack { cause, .. } = &error else {
            panic!("expected RolledBack, got {error}");
        };
        assert!(
            matches!(**cause, DropletError::ModuleNotBuilt { .. }),
            "{cause}"
        );
        let text = error.to_string();
        assert!(text.contains("a system update is needed first"), "{text}");
        assert!(
            text.contains("t-camera-dkms was not installed again"),
            "{text}"
        );
        assert!(step.reinstalled.borrow().is_empty());
        assert_eq!(step.asked.get(), 1);
        assert!(b.load().get_droplet(&name("t")).is_none());
        assert!(!b.journal_exists());
    }

    // Nothing waiting: the reinstall is made as before.
    #[test]
    fn test_up_to_date_updates_reinstall_as_before() {
        let b = Bench::new();
        let dep = put_kernel(&b, "7.3.6-arch1-2", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let mut step = fake(|_| Ok(Vec::new()));
        step.updates.set(SystemUpdates::UpToDate);
        step.on_reinstall = Box::new(move || {
            fs::write(&dep, BUILT_DEP).unwrap();
            Ok(())
        });

        let applied = apply_droplet(&w, &lock, &mut state, &dkms_writes(), &step).unwrap();

        assert_eq!(applied.status, DropletStatus::Applied);
        assert_eq!(*step.reinstalled.borrow(), [vec![package("t-camera-dkms")]]);
        assert_eq!(step.asked.get(), 1);
    }

    // A package this run added is not installed again, so nothing is asked.
    #[test]
    fn test_a_package_this_run_added_asks_nothing() {
        let b = Bench::new();
        put_kernel(&b, "7.3.6-arch1-2", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let step = fake(|_| Ok(vec![package("t-camera-dkms")]));
        step.updates.set(SystemUpdates::Pending);

        apply_droplet(&w, &lock, &mut state, &dkms_writes(), &step).unwrap_err();

        assert!(step.reinstalled.borrow().is_empty());
        assert_eq!(step.asked.get(), 0);
    }

    // A module already built, or a series no kernel has, asks for no
    // reinstall.
    #[test]
    fn test_nothing_to_rebuild_no_reinstall() {
        let b = Bench::new();
        put_kernel(&b, "7.3.6-arch1-2", BUILT_DEP);
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let step = fake(|_| Ok(Vec::new()));
        apply_droplet(&w, &lock, &mut state, &dkms_writes(), &step).unwrap();
        assert!(step.reinstalled.borrow().is_empty());

        let other = Bench::new();
        put_kernel(&other, "7.4.1-arch1-1", "");
        let w = other.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let step = fake(|_| Ok(Vec::new()));
        let error = apply_droplet(&w, &lock, &mut state, &dkms_writes(), &step).unwrap_err();
        assert!(error.is_kernel_series_not_covered(), "{error}");
        assert!(step.reinstalled.borrow().is_empty());
    }

    // A package that is not named `*-dkms` is never installed again, and
    // with no other one nothing is: the droplet fails as usual.
    #[test]
    fn test_non_dkms_packages_are_never_reinstalled() {
        let b = Bench::new();
        put_kernel(&b, "7.3.6-arch1-2", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let step = fake(|_| Ok(Vec::new()));
        let plain = DropletWrites {
            packages: vec![package("t-stack")],
            ..dkms_writes()
        };

        let text = apply_droplet(&w, &lock, &mut state, &plain, &step)
            .unwrap_err()
            .to_string();

        assert!(text.contains("hm1092 not built"), "{text}");
        assert!(step.reinstalled.borrow().is_empty());
        assert!(b.load().get_droplet(&name("t")).is_none());
    }

    /// The lines of `tree` that are the engine's own and the droplet's
    /// folders: state, journal, staging, lock, patches.
    fn engine_tree(b: &Bench) -> Vec<String> {
        b.tree(true)
            .into_iter()
            .filter(|line| line.starts_with("etc/"))
            .collect()
    }

    // The repair by reinstall: the DKMS packages alone are installed again,
    // the kernels are read again, and nothing else is written.
    #[test]
    fn test_reinstall_repair_installs_only_the_dkms_packages() {
        let b = Bench::new();
        let dep = put_kernel(&b, "7.3.6-arch1-2", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let writes = DropletWrites {
            packages: vec![package("t-stack"), package("t-camera-dkms")],
            ..dkms_writes()
        };
        let spec = writes.dkms_built.clone().unwrap();
        let mut step = fake(|_| Ok(Vec::new()));
        step.on_reinstall = Box::new(move || {
            fs::write(&dep, BUILT_DEP).unwrap();
            Ok(())
        });
        let before = engine_tree(&b);

        let again = reinstall_repair(&w, &lock, &spec, &writes, &step).unwrap();

        assert_eq!(again, [package("t-camera-dkms")]);
        assert_eq!(*step.reinstalled.borrow(), [vec![package("t-camera-dkms")]]);
        assert_eq!(step.calls.get(), 0);
        assert_eq!(engine_tree(&b), before);
        assert!(!b.journal_exists());
        assert!(b.staging_names().is_empty());
    }

    // With system updates pending the repair installs nothing again and
    // touches nothing: the error says an update is needed first.
    #[test]
    fn test_reinstall_repair_waits_for_pending_updates() {
        let b = Bench::new();
        put_kernel(&b, "7.3.6-arch1-2", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let writes = DropletWrites {
            packages: vec![package("t-stack"), package("t-camera-dkms")],
            ..dkms_writes()
        };
        let spec = writes.dkms_built.clone().unwrap();
        let step = fake(|_| Ok(Vec::new()));
        step.updates.set(SystemUpdates::Pending);
        let before = engine_tree(&b);

        let error = reinstall_repair(&w, &lock, &spec, &writes, &step).unwrap_err();

        assert!(
            matches!(error, DropletError::ModuleNotBuilt { .. }),
            "{error}"
        );
        let text = error.to_string();
        assert!(text.contains("a system update is needed first"), "{text}");
        assert!(text.contains("nothing was taken out"), "{text}");
        assert!(step.reinstalled.borrow().is_empty());
        assert_eq!(engine_tree(&b), before);
    }

    // A module built in the meantime asks for nothing.
    #[test]
    fn test_reinstall_repair_with_the_module_built_does_nothing() {
        let b = Bench::new();
        put_kernel(&b, "7.3.6-arch1-2", BUILT_DEP);
        let w = b.writer();
        let lock = w.lock().unwrap();
        let writes = dkms_writes();
        let spec = writes.dkms_built.clone().unwrap();
        let step = fake(|_| Ok(Vec::new()));

        let again = reinstall_repair(&w, &lock, &spec, &writes, &step).unwrap();

        assert!(again.is_empty());
        assert!(step.reinstalled.borrow().is_empty());
    }

    // A failed reinstall with the module still missing: the error says
    // both, and that the droplet stays applied.
    #[test]
    fn test_reinstall_repair_failed_and_module_missing() {
        let b = Bench::new();
        put_kernel(&b, "7.3.6-arch1-2", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let writes = dkms_writes();
        let spec = writes.dkms_built.clone().unwrap();
        let mut step = fake(|_| Ok(Vec::new()));
        step.on_reinstall = Box::new(|| Err(failed_step()));
        let before = engine_tree(&b);

        let text = reinstall_repair(&w, &lock, &spec, &writes, &step)
            .unwrap_err()
            .to_string();

        assert!(
            text.contains("hm1092 not built (installing t-camera-dkms again failed"),
            "{text}"
        );
        assert!(text.contains("exit 1 (fake)"), "{text}");
        assert!(text.contains("stays applied at version 1"), "{text}");
        assert_eq!(engine_tree(&b), before);
    }

    // A failed reinstall whose hook built the module all the same: the
    // pacman error is the answer, as it is.
    #[test]
    fn test_reinstall_repair_failed_but_module_built() {
        let b = Bench::new();
        let dep = put_kernel(&b, "7.3.6-arch1-2", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let writes = dkms_writes();
        let spec = writes.dkms_built.clone().unwrap();
        let mut step = fake(|_| Ok(Vec::new()));
        step.on_reinstall = Box::new(move || {
            fs::write(&dep, BUILT_DEP).unwrap();
            Err(failed_step())
        });

        let error = reinstall_repair(&w, &lock, &spec, &writes, &step).unwrap_err();

        assert!(
            matches!(error, DropletError::PacmanFailed { .. }),
            "{error}"
        );
    }

    // The module is still missing after a reinstall that went through.
    #[test]
    fn test_reinstall_repair_module_still_missing() {
        let b = Bench::new();
        put_kernel(&b, "7.3.6-arch1-2", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let writes = dkms_writes();
        let spec = writes.dkms_built.clone().unwrap();
        let step = fake(|_| Ok(Vec::new()));

        let text = reinstall_repair(&w, &lock, &spec, &writes, &step)
            .unwrap_err()
            .to_string();

        assert!(
            text.contains("kernel 7.3.6-arch1-2: hm1092 not built"),
            "{text}"
        );
        assert!(!text.contains("again failed"), "{text}");
        assert!(text.contains("nothing was taken out"), "{text}");
        assert!(text.contains("stays applied at version 1"), "{text}");
        assert_eq!(step.reinstalled.borrow().len(), 1);
    }

    // No kernel of the series: refused before pacman, with the exit code
    // of a series no kernel has, and the droplet stays applied.
    #[test]
    fn test_reinstall_repair_series_not_covered() {
        let b = Bench::new();
        put_kernel(&b, "7.4.1-arch1-1", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let writes = dkms_writes();
        let spec = writes.dkms_built.clone().unwrap();
        let step = fake(|_| Ok(Vec::new()));

        let error = reinstall_repair(&w, &lock, &spec, &writes, &step).unwrap_err();

        assert!(error.is_kernel_series_not_covered(), "{error}");
        assert!(error.to_string().contains("stays applied at version 1"));
        assert!(step.reinstalled.borrow().is_empty());
    }

    // A module index that cannot be read is no ground for pacman and never
    // a success.
    #[test]
    fn test_reinstall_repair_unreadable_index_is_never_a_success() {
        let b = Bench::new();
        let dep = put_kernel(&b, "7.3.6-arch1-2", "");
        fs::write(&dep, [0xff_u8, 0xfe, b'\n']).unwrap();
        let w = b.writer();
        let lock = w.lock().unwrap();
        let writes = dkms_writes();
        let spec = writes.dkms_built.clone().unwrap();
        let step = fake(|_| Ok(Vec::new()));

        let error = reinstall_repair(&w, &lock, &spec, &writes, &step).unwrap_err();

        assert!(
            matches!(error, DropletError::ModuleNotBuilt { .. }),
            "{error}"
        );
        assert!(error.to_string().contains("stays applied at version 1"));
        assert!(step.reinstalled.borrow().is_empty());
    }

    // A signal noted while pacman ran is the run's interruption, as it is.
    #[test]
    fn test_reinstall_repair_signal_is_an_interruption() {
        let b = Bench::new();
        put_kernel(&b, "7.3.6-arch1-2", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let writes = dkms_writes();
        let spec = writes.dkms_built.clone().unwrap();
        let mut step = fake(|_| Ok(Vec::new()));
        step.on_reinstall = Box::new(|| {
            Err(DropletError::PacmanFailed {
                action: "-S",
                status: "exit 1; signal 2 noted while it ran".to_string(),
                outcome: "nothing was added, so nothing is rolled back".to_string(),
            })
        });

        let error = reinstall_repair(&w, &lock, &spec, &writes, &step).unwrap_err();

        assert!(is_interruption(&error), "{error}");
    }

    // A lock taken under another root is refused, before anything is read.
    #[test]
    fn test_reinstall_repair_lock_of_another_root_is_refused() {
        let b = Bench::new();
        put_kernel(&b, "7.3.6-arch1-2", "");
        let lock = b.writer().lock().unwrap();
        let other = Bench::new();
        let writes = dkms_writes();
        let spec = writes.dkms_built.clone().unwrap();
        let step = fake(|_| Ok(Vec::new()));

        let error = reinstall_repair(&other.writer(), &lock, &spec, &writes, &step).unwrap_err();

        assert!(matches!(error, DropletError::RunRefused(_)), "{error}");
        assert!(step.reinstalled.borrow().is_empty());
    }

    // A signal noted while pacman reinstalls stops the run as an
    // interruption, as it does an install; the check does not go on.
    #[test]
    fn test_a_signal_during_the_reinstall_is_an_interruption() {
        let b = Bench::new();
        put_kernel(&b, "7.3.6-arch1-2", "");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let mut step = fake(|_| Ok(Vec::new()));
        step.on_reinstall = Box::new(|| {
            Err(DropletError::PacmanFailed {
                action: "-S",
                status: "exit 1; signal 2 noted while it ran".to_string(),
                outcome: "nothing was added, so nothing is rolled back".to_string(),
            })
        });

        let error = apply_droplet(&w, &lock, &mut state, &dkms_writes(), &step).unwrap_err();

        assert!(is_interruption(&error), "{error}");
        assert!(b.load().get_droplet(&name("t")).is_none());
        assert!(!b.journal_exists());
    }

    // A failed step that could not remove what it added: the files are
    // rolled back, and the droplet is recorded partial with those packages
    // as added, so a disable can remove them; a name not asked for is
    // never recorded.
    #[test]
    fn test_packages_left_by_a_failed_step_recorded_partial() {
        let b = Bench::new();
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let step = fake(|_| {
            Err(DropletError::PackagesLeft {
                status: "exit 1".to_string(),
                removal: "-R exit 1".to_string(),
                kept: vec![package("t-tools"), package("not-asked")],
            })
        });

        let text = apply_droplet(&w, &lock, &mut state, &writes(), &step)
            .unwrap_err()
            .to_string();

        assert!(text.contains("droplet 't' is partial"), "{text}");
        assert!(text.contains("packages kept: t-tools"), "{text}");
        assert!(!b.path(FILE).exists());
        let disk = b.load();
        let recorded = disk.get_droplet(&name("t")).unwrap();
        assert_eq!(recorded.status, DropletStatus::Partial);
        assert_eq!(recorded.packages_added, vec![package("t-tools")]);
        assert!(recorded.files.is_empty() && recorded.patches.is_empty());
        assert!(!b.journal_exists());
    }

    // A run that ends: the droplet is applied with its run id, only the
    // added packages are recorded as added, the journal is gone.
    #[test]
    fn test_run_applied_then_journal_removed() {
        let b = Bench::new();
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let step = fake(|_| Ok(vec![package("t-tools"), package("not-asked")]));

        let applied = apply_droplet(&w, &lock, &mut state, &writes(), &step).unwrap();

        assert_eq!(step.calls.get(), 1);
        assert_eq!(applied.status, DropletStatus::Applied);
        assert!(is_random_name("", &applied.run), "{}", applied.run);
        assert_eq!(applied.packages_added, vec![package("t-tools")]);
        assert_eq!(applied.packages_listed, vec![package("t-data")]);
        assert_eq!(applied.patches.len(), 1);
        assert_eq!(applied.files.len(), 1);
        assert_eq!(applied.dirs.len(), 3, "{:?}", applied.dirs);
        assert_eq!(fs::read(b.path(FILE)).unwrap(), BODY);
        assert!(!b.journal_exists());
        assert!(b.staging_names().is_empty());
        let disk = b.load();
        let recorded = disk.get_droplet(&name("t")).unwrap();
        assert_eq!(recorded.run, applied.run);
        assert_eq!(recorded.status, DropletStatus::Applied);
    }

    // While the package step runs, the journal is 0600 and holds
    // every step so far, in order, packages last.
    #[test]
    fn test_journal_0600_holds_each_step_before_it_is_done() {
        let b = Bench::new();
        let w = b.writer();
        let lock = w.lock().unwrap();
        let path = b.path(JOURNAL_FILE);
        let step = fake(|_| {
            let meta = fs::symlink_metadata(&path).unwrap();
            assert_eq!(meta.mode() & 0o7777, 0o600);
            let journal = Journal::parse(&fs::read(&path).unwrap()).unwrap();
            let kinds: Vec<&str> = journal
                .steps
                .iter()
                .map(|s| match s {
                    Step::Dir { .. } => "dir",
                    Step::File { kind, .. } if *kind == Written::Patch => "patch",
                    Step::File { .. } => "file",
                    Step::Packages { .. } => "packages",
                })
                .collect();
            assert_eq!(kinds, ["patch", "dir", "dir", "dir", "file", "packages"]);
            Ok(Vec::new())
        });
        apply_droplet(&w, &lock, &mut State::new(), &writes(), &step).unwrap();
        assert_eq!(step.calls.get(), 1);
    }

    // The package step fails after the files are in place: files and
    // folders are removed, the droplet is not recorded, the journal is gone.
    #[test]
    fn test_package_failure_rolls_back_files_and_folders() {
        let b = Bench::new();
        let before = b.tree(false);
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let step = fake(|_| Err(failed_step()));

        let error = apply_droplet(&w, &lock, &mut state, &writes(), &step).unwrap_err();

        let text = error.to_string();
        assert!(matches!(error, DropletError::RolledBack { .. }), "{text}");
        assert!(text.contains(" -S failed (exit 1 (fake))"), "{text}");
        assert!(text.contains("5 files and folders removed"), "{text}");
        assert!(text.contains("droplet 't' is not applied"), "{text}");
        assert_eq!(b.tree(false), before);
        assert!(state.get_droplet(&name("t")).is_none());
        assert!(fs::symlink_metadata(b.path(crate::engine::state::STATE_FILE)).is_err());
        assert!(!b.journal_exists());
        assert!(b.staging_names().is_empty());
    }

    // In a rollback: a file changed since it was written is kept, and
    // so are its folders; the droplet is recorded partial with them only.
    #[test]
    fn test_rollback_keeps_a_changed_file_partial() {
        let b = Bench::new();
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let file = b.path(FILE);
        let step = fake(|_| {
            fs::write(&file, b"changed: 1\n").unwrap();
            Err(failed_step())
        });

        let text = apply_droplet(&w, &lock, &mut state, &writes(), &step)
            .unwrap_err()
            .to_string();

        assert!(text.contains("droplet 't' is partial"), "{text}");
        assert!(text.contains("its sha256 differs"), "{text}");
        assert!(text.contains("packages kept: none"), "{text}");
        assert!(!b.path("/etc/hyprnux/hyprland.d/40-droplet-t.lua").exists());
        let disk = b.load();
        let recorded = disk.get_droplet(&name("t")).unwrap();
        assert_eq!(recorded.status, DropletStatus::Partial);
        assert!(recorded.patches.is_empty());
        assert_eq!(recorded.files.len(), 1);
        assert_eq!(recorded.files[0].target, PathBuf::from(FILE));
        assert_eq!(recorded.dirs.len(), 3);
        assert!(recorded.packages_added.is_empty() && recorded.packages_listed.is_empty());
        assert!(!b.journal_exists());
    }

    // A cut after each checkpoint, then the next run resumes: files
    // and folders proved are removed, the journal is gone, and the state
    // is either without the droplet, the droplet applied (the cut came
    // after the state was written), or partial with its packages listed,
    // never removed. The tree outside the engine's folder is the one
    // before, or the applied one.
    #[test]
    fn test_cut_at_each_checkpoint_then_resume() {
        let mut seen = (0, 0, 0);
        for cut in 1.. {
            let b = Bench::new();
            let before = b.tree(false);
            let mut w = b.writer();
            w.hooks.cut_at = Some(cut);
            let step = fake(|names| Ok(names.to_vec()));
            let first = catch_unwind(AssertUnwindSafe(|| {
                let lock = w.lock().unwrap();
                apply_droplet(&w, &lock, &mut State::new(), &writes(), &step)
            }));
            if let Ok(result) = first {
                result.unwrap();
                assert!(cut > 10, "only {cut} checkpoints");
                break;
            }

            let w = b.writer();
            let lock = w.lock().unwrap();
            let mut state = b.load();
            let report = resume(&w, &lock, &mut state).unwrap();
            assert!(!b.journal_exists(), "cut {cut}");
            assert!(b.staging_names().is_empty(), "cut {cut}");
            assert!(step.calls.get() <= 1, "cut {cut}");
            match b.load().get_droplet(&name("t")) {
                None => {
                    assert_eq!(b.tree(false), before, "cut {cut}");
                    seen.0 += 1;
                }
                Some(d) if d.status == DropletStatus::Applied => {
                    assert!(report.is_none_or(|r| r.finished), "cut {cut}");
                    assert_eq!(fs::read(b.path(FILE)).unwrap(), BODY, "cut {cut}");
                    seen.1 += 1;
                }
                Some(d) => {
                    assert_eq!(
                        d.packages_listed,
                        vec![package("t-tools"), package("t-data")],
                        "cut {cut}"
                    );
                    assert!(d.packages_added.is_empty(), "cut {cut}");
                    assert!(
                        d.patches.is_empty() && d.files.is_empty() && d.dirs.is_empty(),
                        "cut {cut}"
                    );
                    assert!(report.unwrap().summary().contains("is partial"));
                    assert_eq!(b.tree(false), before, "cut {cut}");
                    seen.2 += 1;
                }
            }
        }
        assert!(seen.0 > 0 && seen.1 > 0 && seen.2 > 0, "{seen:?}");
    }

    // Journal: a journal that is a link, writable by group or
    // others, with two links or too large, or under a root of another
    // owner (policy), is refused: nothing is done, the tree stays.
    #[test]
    fn test_journal_link_writable_or_large_refused_nothing_written() {
        type Setup = fn(&Bench);
        let cases: [(&str, Setup); 4] = [
            ("link", |b| {
                fs::write(b.path("/etc/outside.yaml"), b"x: 1\n").unwrap();
                symlink(b.path("/etc/outside.yaml"), b.path(JOURNAL_FILE)).unwrap();
            }),
            ("0664", |b| {
                fs::write(b.path(JOURNAL_FILE), b"x: 1\n").unwrap();
                fs::set_permissions(b.path(JOURNAL_FILE), Permissions::from_mode(0o664)).unwrap();
            }),
            ("two links", |b| {
                fs::write(b.path(JOURNAL_FILE), b"x: 1\n").unwrap();
                fs::set_permissions(b.path(JOURNAL_FILE), Permissions::from_mode(0o600)).unwrap();
                fs::hard_link(b.path(JOURNAL_FILE), b.path("/etc/copy.yaml")).unwrap();
            }),
            ("1 MiB + 1", |b| {
                fs::write(b.path(JOURNAL_FILE), vec![b'#'; 1024 * 1024 + 1]).unwrap();
                fs::set_permissions(b.path(JOURNAL_FILE), Permissions::from_mode(0o600)).unwrap();
            }),
        ];
        for (what, setup) in cases {
            let b = Bench::new();
            setup(&b);
            let w = b.writer();
            // The lock makes the staging folder it holds.
            let lock = w.lock().unwrap();
            let before = b.tree(true);
            match resume(&w, &lock, &mut State::new()) {
                Err(DropletError::EngineFileRefused { label, .. }) => {
                    assert_eq!(label, "journal file", "{what}")
                }
                other => panic!("{what}: expected EngineFileRefused, got {other:?}"),
            }
            let step = fake(|_| Ok(Vec::new()));
            assert!(apply_droplet(&w, &lock, &mut State::new(), &writes(), &step).is_err());
            assert_eq!(step.calls.get(), 0, "{what}");
            assert_eq!(b.tree(true), before, "{what}: tree changed");
        }

        let b = Bench::new();
        let before = b.tree(true);
        let other = Writer::with_root(b.dir.path(), OwnerPolicy::with_uid(b.uid + 1));
        assert!(other.lock().is_err());
        assert!(other.read(EngineFile::Journal).is_err());
        assert_eq!(b.tree(true), before);
    }

    /// A journal written by the test, `0600`, with `steps`.
    fn put_journal(b: &Bench, run: &str, steps: Vec<Step>) -> Journal {
        put_pinned_journal(b, run, steps, None)
    }

    /// `put_journal` with the pin of a catalogue droplet: a journal that holds
    /// one is version 2, as the engine writes it, any other is version 1.
    fn put_pinned_journal(b: &Bench, run: &str, steps: Vec<Step>, pin: Option<&str>) -> Journal {
        let journal = Journal {
            version: if pin.is_some() {
                JOURNAL_SCHEMA
            } else {
                JOURNAL_SCHEMA_BASE
            },
            run: run.to_string(),
            operation: Operation::Install,
            started_at: Utc::now(),
            droplet: name("t"),
            droplet_version: 1,
            repo: "official".to_string(),
            source_sha256: pin.map(str::to_string),
            steps,
        };
        fs::write(
            b.path(JOURNAL_FILE),
            serde_yaml::to_string(&journal).unwrap(),
        )
        .unwrap();
        fs::set_permissions(b.path(JOURNAL_FILE), Permissions::from_mode(0o600)).unwrap();
        journal
    }

    fn put_staging(b: &Bench) {
        fs::create_dir(b.path(STAGING_DIR)).unwrap();
        fs::set_permissions(b.path(STAGING_DIR), Permissions::from_mode(0o700)).unwrap();
    }

    const RUN: &str = "0123456789abcdef0123456789abcdef";
    const STAGED: &str = ".hx-00112233445566778899aabbccddeeff";

    fn file_step(b: &Bench, target: &str, content: &[u8]) -> Step {
        let gid = fs::metadata(b.dir.path()).unwrap().gid();
        Step::File {
            kind: Written::File,
            target: target.to_string(),
            staged: STAGED.to_string(),
            mode: FileMode::default(),
            uid: b.uid,
            gid,
            sha256: hex::encode(Sha256::digest(content)),
        }
    }

    // A cut between the staging and the rename: the staged copy the
    // journal names is removed with its proof; any other name in the
    // staging folder is kept and reported.
    #[test]
    fn test_resume_removes_the_staged_copy_keeps_other_names() {
        let b = Bench::new();
        put_staging(&b);
        let staged = b.path(&format!("{STAGING_DIR}/{STAGED}"));
        fs::write(&staged, BODY).unwrap();
        fs::set_permissions(&staged, Permissions::from_mode(0o644)).unwrap();
        let foreign = b.path(&format!("{STAGING_DIR}/.hx-foreign"));
        fs::write(&foreign, b"x\n").unwrap();
        let step = file_step(&b, FILE, BODY);
        put_journal(&b, RUN, vec![step]);

        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let report = resume(&w, &lock, &mut state).unwrap().unwrap();

        assert_eq!(report.removed, 1);
        assert!(!report.partial());
        assert_eq!(report.staging_left, vec![".hx-foreign".to_string()]);
        assert!(!staged.exists());
        assert!(foreign.exists());
        assert!(!b.journal_exists());
        assert!(state.applied_droplets.is_empty());
    }

    // A staged copy that is not the journaled file is never removed.
    #[test]
    fn test_resume_keeps_a_staged_copy_that_differs() {
        let b = Bench::new();
        put_staging(&b);
        let staged = b.path(&format!("{STAGING_DIR}/{STAGED}"));
        fs::write(&staged, b"other\n").unwrap();
        fs::set_permissions(&staged, Permissions::from_mode(0o644)).unwrap();
        let step = file_step(&b, FILE, BODY);
        put_journal(&b, RUN, vec![step]);

        let w = b.writer();
        let lock = w.lock().unwrap();
        let report = resume(&w, &lock, &mut State::new()).unwrap().unwrap();

        assert!(staged.exists());
        assert_eq!(report.removed, 0);
        assert_eq!(report.staging_left.len(), 1, "{:?}", report.staging_left);
        assert!(report.staging_left[0].contains("sha256 differs"));
    }

    // A journal step outside the allow-lists is never touched: kept, and
    // the droplet is partial with it.
    #[test]
    fn test_resume_never_touches_a_path_outside_the_lists() {
        let b = Bench::new();
        let outside = "/etc/hyprnux/droplets/other.yaml";
        fs::write(b.path(outside), BODY).unwrap();
        let mut patch = file_step(&b, "/etc/hyprnux/hyprland.d/40-droplet-u.lua", BODY);
        if let Step::File { kind, .. } = &mut patch {
            *kind = Written::Patch;
        }
        put_journal(
            &b,
            RUN,
            vec![
                Step::Dir {
                    path: "/etc/hyprnux".to_string(),
                },
                file_step(&b, outside, BODY),
                patch,
            ],
        );
        let before = b.tree(false);

        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let report = resume(&w, &lock, &mut state).unwrap().unwrap();

        assert_eq!(report.kept.len(), 3, "{:?}", report.kept);
        assert!(report.kept.iter().all(|k| k.contains("never touched")));
        assert!(b.path(outside).exists());
        assert_eq!(b.tree(false), before);
        let recorded = state.get_droplet(&name("t")).unwrap();
        assert_eq!(recorded.status, DropletStatus::Partial);
        assert_eq!(
            (
                recorded.patches.len(),
                recorded.files.len(),
                recorded.dirs.len()
            ),
            (1, 1, 1)
        );
    }

    // The journal of an ended run is only removed; one that names a
    // droplet recorded by another run is refused and kept.
    #[test]
    fn test_resume_ended_run_or_foreign_record() {
        let b = Bench::new();
        let w = b.writer();
        let lock = w.lock().unwrap();
        let step = fake(|names| Ok(names.to_vec()));
        let mut state = State::new();
        let applied = apply_droplet(&w, &lock, &mut state, &writes(), &step).unwrap();
        let after = b.tree(false);

        put_journal(&b, &applied.run, vec![file_step(&b, FILE, BODY)]);
        let report = resume(&w, &lock, &mut state).unwrap().unwrap();
        assert!(report.finished);
        assert!(!b.journal_exists());
        assert_eq!(b.tree(false), after);

        put_journal(&b, RUN, vec![file_step(&b, FILE, BODY)]);
        match resume(&w, &lock, &mut state) {
            Err(DropletError::RunRefused(reason)) => assert!(reason.contains("another run")),
            other => panic!("expected RunRefused, got {other:?}"),
        }
        assert!(b.journal_exists());
        assert_eq!(b.tree(false), after);
    }

    // A journal that holds no pin is written as version 1, so that an older
    // engine can still resume it; one that holds a pin is version 2. Either
    // way the record the run commits carries the pin of its writes.
    #[test]
    fn test_journal_version_follows_the_pin() {
        let pin = "a".repeat(64);
        for (source, version) in [(None, 1), (Some(pin), 2)] {
            let b = Bench::new();
            let w = b.writer();
            let lock = w.lock().unwrap();
            let path = b.path(JOURNAL_FILE);
            let step = fake(|_| {
                let text = fs::read_to_string(&path).unwrap();
                let journal = Journal::parse(text.as_bytes()).unwrap();
                assert_eq!(journal.version, version);
                assert_eq!(journal.source_sha256, source);
                assert_eq!(text.contains("source_sha256"), source.is_some());
                Ok(Vec::new())
            });
            let given = DropletWrites {
                source_sha256: source.clone(),
                ..writes()
            };

            let applied = apply_droplet(&w, &lock, &mut State::new(), &given, &step).unwrap();

            assert_eq!(step.calls.get(), 1);
            assert_eq!(applied.source_sha256, source);
            let disk = b.load();
            let recorded = disk.get_droplet(&name("t")).unwrap();
            assert_eq!(recorded.source_sha256, source);
        }
    }

    // A version 1 journal, left by an older engine, resumes into a record
    // with no pin; a version 2 journal hands its pin to the partial record.
    #[test]
    fn test_resume_records_the_pin_of_the_journal() {
        let pin = "b".repeat(64);
        for (given, version) in [(None, 1), (Some(pin.as_str()), 2)] {
            let b = Bench::new();
            let steps = vec![Step::Packages {
                names: vec![package("t-tools")],
            }];
            let journal = put_pinned_journal(&b, RUN, steps, given);
            let text = fs::read_to_string(b.path(JOURNAL_FILE)).unwrap();
            let first_line = text.lines().next().unwrap();
            assert_eq!(first_line, format!("version: {version}"));
            assert_eq!(journal.version, version);

            let w = b.writer();
            let lock = w.lock().unwrap();
            let mut state = State::new();
            let report = resume(&w, &lock, &mut state).unwrap().unwrap();

            assert!(report.partial());
            assert!(!b.journal_exists());
            let disk = b.load();
            let found = name("t");
            for recorded in [state.get_droplet(&found), disk.get_droplet(&found)] {
                let recorded = recorded.unwrap();
                assert_eq!(recorded.status, DropletStatus::Partial);
                assert_eq!(recorded.source_sha256.as_deref(), given);
            }
        }
    }

    // A run is refused before it writes anything: droplet already
    // recorded, journal left by a run not resumed, lock of another root.
    #[test]
    fn test_run_refused_before_any_write() {
        let b = Bench::new();
        let w = b.writer();
        let lock = w.lock().unwrap();
        let step = fake(|_| Ok(Vec::new()));

        let mut state = State::new();
        apply_droplet(&w, &lock, &mut state, &writes(), &step).unwrap();
        let after = b.tree(true);
        let refused = apply_droplet(&w, &lock, &mut state, &writes(), &step).unwrap_err();
        assert!(
            refused.to_string().contains("already recorded"),
            "{refused}"
        );
        assert_eq!(b.tree(true), after);

        let b = Bench::new();
        let w = b.writer();
        let lock = w.lock().unwrap();
        put_journal(&b, RUN, Vec::new());
        let before = b.tree(true);
        let refused = apply_droplet(&w, &lock, &mut State::new(), &writes(), &step).unwrap_err();
        assert!(refused.to_string().contains("not resumed"), "{refused}");
        assert_eq!(b.tree(true), before);

        let other = Bench::new();
        let refused =
            apply_droplet(&other.writer(), &lock, &mut State::new(), &writes(), &step).unwrap_err();
        assert!(refused.to_string().contains("another root"), "{refused}");
        assert_eq!(step.calls.get(), 1);
    }

    /// The run that recorded the old version of a replaced droplet.
    const OLD_RUN: &str = "fedcba9876543210fedcba9876543210";

    /// The record a replacement leaves of droplet `t` once its old version
    /// is taken out: partial, no patch, no file, the given packages added and
    /// folders carried, the old run.
    fn taken_out_record(added: &[&str], dirs: &[&str]) -> AppliedDroplet {
        AppliedDroplet {
            name: name("t"),
            version: 1,
            applied_at: Utc::now(),
            patches: Vec::new(),
            packages_added: added.iter().map(|p| package(p)).collect(),
            packages_listed: Vec::new(),
            repo: "official".to_string(),
            source_sha256: None,
            files: Vec::new(),
            dirs: dirs
                .iter()
                .map(|d| AppliedDir {
                    path: PathBuf::from(*d),
                })
                .collect(),
            status: DropletStatus::Partial,
            run: OLD_RUN.to_string(),
        }
    }

    /// A folder of the bench root, `0755`.
    fn put_dir(b: &Bench, system_path: &str) {
        fs::create_dir(b.path(system_path)).unwrap();
        fs::set_permissions(b.path(system_path), Permissions::from_mode(0o755)).unwrap();
    }

    // A run starts from no record, or from the one a replacement left
    // (partial, no patch, no file). Any other record of the droplet, from
    // another run, refuses a run that is about to write and a resume alike,
    // before anything is written: a whole record, or a partial one that still
    // holds a patch or a file.
    #[test]
    fn test_run_and_resume_refuse_a_record_that_is_not_taken_out() {
        let patch = serde_yaml::from_str::<AppliedPatch>(
            "target: /etc/hyprnux/hyprland.d/40-droplet-t.lua\nchecksum: abc\n",
        )
        .unwrap();
        let file = serde_yaml::from_str::<AppliedFile>(&format!("target: {FILE}\n")).unwrap();
        let mut whole = taken_out_record(&[], &[]);
        whole.status = DropletStatus::Applied;
        let mut with_patch = taken_out_record(&[], &[]);
        with_patch.patches.push(patch);
        let mut with_file = taken_out_record(&[], &[]);
        with_file.files.push(file);
        let records = [
            ("applied", whole),
            ("partial with a patch", with_patch),
            ("partial with a file", with_file),
        ];
        for (what, record) in records {
            let b = Bench::new();
            let w = b.writer();
            let lock = w.lock().unwrap();
            let mut state = State::new();
            state.add_droplet(record);
            let step = fake(|_| Ok(Vec::new()));
            let before = b.tree(true);

            let refused = apply_droplet(&w, &lock, &mut state, &writes(), &step).unwrap_err();
            assert!(
                refused.to_string().contains("already recorded"),
                "{what}: {refused}"
            );
            assert_eq!(step.calls.get(), 0, "{what}");
            assert_eq!(b.tree(true), before, "{what}");

            put_journal(&b, RUN, vec![file_step(&b, FILE, BODY)]);
            let before = b.tree(true);
            match resume(&w, &lock, &mut state) {
                Err(DropletError::RunRefused(reason)) => {
                    assert!(reason.contains("another run"), "{what}: {reason}")
                }
                other => panic!("{what}: expected RunRefused, got {other:?}"),
            }
            assert!(b.journal_exists(), "{what}");
            assert_eq!(b.tree(true), before, "{what}");
            assert_eq!(state.get_droplet(&name("t")).unwrap().run, OLD_RUN);
        }
    }

    // The record a replacement left is the one a run starts from: the run lays
    // the droplet down, and its record replaces that one, with the carried
    // packages and folders kept as added.
    #[test]
    fn test_a_run_starts_from_the_record_a_take_out_left() {
        let b = Bench::new();
        put_dir(&b, "/etc/libcamera");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        state.add_droplet(taken_out_record(&["t-tools"], &["/etc/libcamera"]));
        let given = DropletWrites {
            carried: Carried {
                packages: vec![package("t-tools")],
                dirs: vec![AppliedDir {
                    path: PathBuf::from("/etc/libcamera"),
                }],
            },
            ..writes()
        };
        // t-tools is installed already: pacman adds t-data only.
        let step = fake(|_| Ok(vec![package("t-data")]));

        let applied = apply_droplet(&w, &lock, &mut state, &given, &step).unwrap();

        assert_eq!(applied.status, DropletStatus::Applied);
        assert_ne!(applied.run, OLD_RUN);
        assert_eq!(
            applied.packages_added,
            vec![package("t-data"), package("t-tools")]
        );
        assert!(applied.packages_listed.is_empty());
        let paths: Vec<String> = applied
            .dirs
            .iter()
            .map(|d| d.path.display().to_string())
            .collect();
        assert_eq!(
            paths,
            [
                "/etc/libcamera",
                "/etc/libcamera/ipa",
                "/etc/libcamera/ipa/simple"
            ]
        );
        let disk = b.load();
        let recorded = disk.get_droplet(&name("t")).unwrap();
        assert_eq!(recorded.run, applied.run);
        assert_eq!(recorded.status, DropletStatus::Applied);
        assert_eq!(disk.applied_droplets.len(), 1);
        assert!(!b.journal_exists());
    }

    // The rollback of a run that started from the record a replacement left:
    // when it keeps nothing, that record stays as it is and the state is not
    // written; when it keeps packages, they are merged into it. The error is
    // marked partial either way, and says the run was rolled back.
    #[test]
    fn test_rollback_keeps_the_taken_out_record_and_marks_the_error_partial() {
        let b = Bench::new();
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        state.add_droplet(taken_out_record(&["t-tools"], &[]));
        state.save_with(&w).unwrap();
        let written = fs::read(b.path(crate::engine::state::STATE_FILE)).unwrap();
        let given = DropletWrites {
            carried: Carried {
                packages: vec![package("t-tools")],
                dirs: Vec::new(),
            },
            ..writes()
        };

        let step = fake(|_| Err(failed_step()));
        let error = apply_droplet(&w, &lock, &mut state, &given, &step).unwrap_err();

        assert!(
            matches!(error, DropletError::RolledBack { partial: true, .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("; rolled back: "), "{error}");
        assert_eq!(
            fs::read(b.path(crate::engine::state::STATE_FILE)).unwrap(),
            written
        );
        let recorded = state.get_droplet(&name("t")).unwrap();
        assert!(recorded.is_taken_out());
        assert_eq!(recorded.run, OLD_RUN);
        assert_eq!(recorded.packages_added, vec![package("t-tools")]);
        assert!(!b.path(FILE).exists());
        assert!(!b.journal_exists());

        // Pacman added a package then failed and could not take it back.
        let step = fake(|_| {
            Err(DropletError::PackagesLeft {
                status: "exit 1".to_string(),
                removal: "-R exit 1".to_string(),
                kept: vec![package("t-data")],
            })
        });
        let error = apply_droplet(&w, &lock, &mut state, &given, &step).unwrap_err();

        assert!(
            matches!(error, DropletError::RolledBack { partial: true, .. }),
            "{error:?}"
        );
        let disk = b.load();
        for recorded in [state.get_droplet(&name("t")), disk.get_droplet(&name("t"))] {
            let recorded = recorded.unwrap();
            assert_eq!(recorded.status, DropletStatus::Partial);
            assert_ne!(recorded.run, OLD_RUN);
            assert_eq!(
                recorded.packages_added,
                vec![package("t-tools"), package("t-data")]
            );
            assert!(recorded.packages_listed.is_empty());
            assert!(recorded.patches.is_empty() && recorded.files.is_empty());
        }
        assert!(!b.journal_exists());
    }

    // A rollback that cannot finish says so after the cause, without the
    // "rolled back" of one that ended, leaves its journal to the next run,
    // and is marked partial. Here the packages are in, then the state file
    // becomes a link: the run cannot write its record, and neither can the
    // rollback that records the packages it keeps.
    #[test]
    fn test_a_rollback_that_cannot_finish_says_so_after_the_cause() {
        let b = Bench::new();
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let other = b.path("/etc/outside.yaml");
        fs::write(&other, b"x: 1\n").unwrap();
        let state_file = b.path(crate::engine::state::STATE_FILE);
        let step = fake(|names| {
            symlink(&other, &state_file).unwrap();
            Ok(names.to_vec())
        });

        let error = apply_droplet(&w, &lock, &mut state, &writes(), &step).unwrap_err();

        let DropletError::RolledBack {
            outcome, partial, ..
        } = &error
        else {
            panic!("expected RolledBack, got {error:?}");
        };
        assert!(*partial);
        assert!(
            outcome.starts_with("the rollback could not finish ("),
            "{outcome}"
        );
        assert!(outcome.ends_with("): the next run resumes it"), "{outcome}");
        let text = error.to_string();
        assert!(
            text.contains("is a link: refused; the rollback could not finish ("),
            "{text}"
        );
        assert!(!text.contains("rolled back"), "{text}");
        assert!(b.journal_exists());
    }

    // A resume of a run that laid a replacement down and was cut: what the
    // run kept is merged into the record the take-out left. Its packages
    // added come first, then those the run added; the packages the run only
    // listed are the ones not added already; the folders are the union; the
    // version, the run and the origin come from the journal. The state is
    // written, then the journal is removed.
    #[test]
    fn test_resume_merges_what_the_run_kept_into_the_taken_out_record() {
        let b = Bench::new();
        put_dir(&b, "/etc/libcamera");
        put_dir(&b, "/etc/libcamera/ipa");
        fs::write(b.path("/etc/libcamera/ipa/other.yaml"), b"x: 1\n").unwrap();
        let mut old = taken_out_record(&["t-keep"], &["/etc/libcamera"]);
        old.version = 7;
        let steps = vec![
            Step::Dir {
                path: "/etc/libcamera/ipa".to_string(),
            },
            Step::Packages {
                names: vec![package("t-keep"), package("t-new")],
            },
        ];
        put_journal(&b, RUN, steps);
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        state.add_droplet(old);

        let report = resume(&w, &lock, &mut state).unwrap().unwrap();

        assert!(report.partial());
        assert_eq!(report.kept.len(), 1, "{:?}", report.kept);
        assert!(!b.journal_exists());
        let disk = b.load();
        for recorded in [state.get_droplet(&name("t")), disk.get_droplet(&name("t"))] {
            let recorded = recorded.unwrap();
            assert_eq!(recorded.status, DropletStatus::Partial);
            assert_eq!((recorded.version, recorded.run.as_str()), (1, RUN));
            assert_eq!(recorded.packages_added, vec![package("t-keep")]);
            assert_eq!(recorded.packages_listed, vec![package("t-new")]);
            let paths: Vec<String> = recorded
                .dirs
                .iter()
                .map(|d| d.path.display().to_string())
                .collect();
            assert_eq!(paths, ["/etc/libcamera", "/etc/libcamera/ipa"]);
            assert!(recorded.patches.is_empty() && recorded.files.is_empty());
        }
        assert_eq!(disk.applied_droplets.len(), 1);
    }

    // The same resume when the run kept nothing: the record the take-out left
    // stays as it is, and the state is not written again.
    #[test]
    fn test_resume_that_kept_nothing_leaves_the_taken_out_record_as_it_is() {
        let b = Bench::new();
        put_dir(&b, "/etc/libcamera");
        let w = b.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        state.add_droplet(taken_out_record(&["t-keep"], &[]));
        state.save_with(&w).unwrap();
        let written = fs::read(b.path(crate::engine::state::STATE_FILE)).unwrap();
        let dir = Step::Dir {
            path: "/etc/libcamera".to_string(),
        };
        put_journal(&b, RUN, vec![dir]);

        let report = resume(&w, &lock, &mut state).unwrap().unwrap();

        assert_eq!(report.removed, 1);
        assert!(!report.partial());
        assert!(!report.finished);
        assert!(!b.path("/etc/libcamera").exists());
        assert!(!b.journal_exists());
        assert_eq!(
            fs::read(b.path(crate::engine::state::STATE_FILE)).unwrap(),
            written
        );
        let recorded = state.get_droplet(&name("t")).unwrap();
        assert!(recorded.is_taken_out());
        assert_eq!(recorded.run, OLD_RUN);
        assert_eq!(recorded.packages_added, vec![package("t-keep")]);
    }

    // A journal that is not what the engine writes refuses the resume.
    #[test]
    fn test_invalid_journal_refused() {
        let good = |b: &Bench| put_journal(b, RUN, vec![file_step(b, FILE, BODY)]);
        type Change = fn(&str) -> String;
        let cases: [(&str, Change); 5] = [
            ("schema", |y| y.replace("version: 1", "version: 3")),
            ("pin", |y| y.replace("steps:", "source_sha256: x\nsteps:")),
            ("run id", |y| y.replace(RUN, "0123")),
            ("sha256", |y| {
                let sha = hex::encode(Sha256::digest(BODY));
                y.replace(&sha, "abc")
            }),
            ("staged name", |y| y.replace(STAGED, "../../x")),
        ];
        for (what, change) in cases {
            let b = Bench::new();
            good(&b);
            let text = fs::read_to_string(b.path(JOURNAL_FILE)).unwrap();
            let changed = change(&text);
            assert_ne!(changed, text, "{what}");
            fs::write(b.path(JOURNAL_FILE), changed).unwrap();
            let w = b.writer();
            // The lock makes the staging folder it holds.
            let lock = w.lock().unwrap();
            let before = b.tree(true);
            match resume(&w, &lock, &mut State::new()) {
                Err(DropletError::JournalInvalid { .. }) => {}
                other => panic!("{what}: expected JournalInvalid, got {other:?}"),
            }
            assert_eq!(b.tree(true), before, "{what}");
        }
    }

    // The resume starts no program; this file names none.
    #[test]
    fn test_journal_starts_no_program() {
        let source = include_str!("journal.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        for marker in ["Command", "process::"] {
            assert!(!code.contains(marker), "{marker}");
        }
        assert_eq!(
            Path::new(JOURNAL_FILE).parent(),
            Path::new(crate::engine::lock::LOCK_DIR).parent()
        );
    }
}

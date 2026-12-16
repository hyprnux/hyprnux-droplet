//! The operation file and the shutdown inhibitor of `hyprnux-droplet op`.
//!
//! `op` runs one change (an install, a removal, an undo, a search for the
//! catalogue) for the Settings app, which cannot wait inside a polkit call
//! for a package build that may take minutes. While it runs, `op` keeps
//! `/run/org.hyprnux.droplet/operation.json` up to date, and Settings only reads
//! that file: it never asks the engine anything again. The keys and their
//! closed values are described in `docs/SETTINGS-CONTRACT.md`; this file is the one
//! place that writes them.
//!
//! The folder is root's (`0755`, made by `tmpfiles.d` at boot, and by `op`
//! when it is missing). Before every write the folder is checked again: a
//! real folder, owned by root, writable by nobody else. A folder that is not
//! clean means no write, and the error says why; the operation itself goes
//! on, since a file that cannot be written must not stop a change that can
//! be made. The file is written to a new name in that folder, synced,
//! renamed over `operation.json` and the folder synced, so a reader sees
//! the old file or the new one, never half of one. It never grows past
//! 4 KiB; a reader takes at most 64 KiB and follows no link.
//!
//! Every write is made under an exclusive lock (`flock`) of a lock file
//! `.lock` of the folder, held for the milliseconds a write takes, and every
//! check that decides a write is made under the same lock. The lock file is
//! opened from the folder's descriptor, created `0600`, and refused unless it
//! is a regular file of the right owner, with one link and no permission bit
//! for group or others: only root can open it, so no other account can hold
//! the lock (the folder itself, readable by all, is never locked). The wait is
//! bounded: past 2 seconds the write is skipped with an error, so a stuck
//! holder can never freeze `op` or the pacman hook. Readers never open
//! `.lock`. The folder is opened once and checked again on that descriptor;
//! every file operation of a write then goes through the descriptor.
//!
//! That lock is what lets an operation that does not hold the run lock write
//! its refusal without ever replacing the file of the one that does:
//! `OperationWriter::write_unless_live` leaves a file that says `running` for
//! a process that is still alive, and `op finish` closes a `running` file
//! only when its process is gone.
//!
//! The compatibility report `compat.json` lives in the same folder and goes
//! through the same checked path and the same lock: the pacman hook writes
//! it, which wakes the readers that watch the folder. So does the copy of the
//! catalogue status, `catalog.json`, which the admission writes after each
//! pass.
//!
//! The inventory `inventory.json` is the last file of the folder. It is the
//! value of `hyprnux-droplet inventory --json`, written by root so that the
//! Settings pages, which run as the person in a sandbox that reads neither
//! `/sys`, `/etc` nor `/var`, can show it. It goes through the same checked
//! path and the same lock, and is the one file that may pass 4 KiB: it is
//! refused whole past 1 MiB (it is a single value, so cutting it would break
//! it).
//!
//! The inhibitor keeps the machine from shutting down during the run. `op`
//! holds it itself, as a child process connected by a pipe: when `op` ends
//! or dies the pipe closes, the child ends and the lock goes away, so no
//! cleanup can be forgotten.

use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, Permissions, TryLockError};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::catalog::store::CatalogStatus;
use crate::core::compat::CompatReport;
use crate::engine::atomic_write::{at, random_name};
use crate::error::DropletError;

/// The schema this version writes: Settings reads no other.
pub const SCHEMA: u32 = 1;
/// The folder of the operation file, made by `tmpfiles.d`.
pub const OPERATION_DIR: &str = "/run/org.hyprnux.droplet";
/// The operation file, in [`OPERATION_DIR`].
pub const OPERATION_FILE: &str = "operation.json";
/// The compatibility report, in [`OPERATION_DIR`]: written by the same
/// writer, so a change of it wakes the readers that watch the folder.
pub const COMPAT_FILE: &str = "compat.json";
/// The copy of the catalogue status, in [`OPERATION_DIR`]: written by the
/// same writer, so a change of it wakes the readers that watch the folder.
pub const CATALOG_FILE: &str = "catalog.json";
/// The inventory, in [`OPERATION_DIR`]: written by the same writer, so a
/// change of it wakes the readers that watch the folder.
pub const INVENTORY_FILE: &str = "inventory.json";
/// The largest operation file, report or status written. The inventory has
/// its own bound, [`INVENTORY_MAX_BYTES`].
pub const WRITE_MAX_BYTES: usize = 4 * 1024;
/// The largest inventory written: far over what a machine's devices and the
/// droplets make, and a bound a sandboxed reader can hold in memory.
pub const INVENTORY_MAX_BYTES: usize = 1024 * 1024;
/// The most a reader takes of the file.
pub const READ_MAX_BYTES: u64 = 64 * 1024;
const FILE_MODE: u32 = 0o644;
const DIR_MODE: u32 = 0o755;
/// The lock file, in [`OPERATION_DIR`]: only its owner can open it.
pub const LOCK_FILE: &str = ".lock";
const LOCK_MODE: u32 = 0o600;
/// The longest a write waits for the lock before it is skipped.
const LOCK_WAIT: Duration = Duration::from_secs(2);
/// The pause between two tries at the lock.
const LOCK_RETRY: Duration = Duration::from_millis(20);
/// A temporary file is this, then the random part of [`random_name`].
const TEMP_PREFIX: &str = ".operation-";

/// What an operation does. `sync` is the search for the catalogue: it has no
/// name and no droplets, and it changes none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verb {
    Install,
    Remove,
    Undo,
    Sync,
}

/// Where the operation is: `running`, then `done` or `failed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Done,
    Failed,
}

/// What a running operation is busy with. The file says nothing finer than
/// this and the droplet count: an inventing percentage would be a lie, since
/// a package build has no known length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Queued,
    Planning,
    Applying,
    Removing,
    Fetching,
    Finishing,
}

/// How an operation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Everything asked was done.
    Ok,
    /// A droplet of the run is left `partial`: a new try may finish it.
    Partial,
    /// Another run holds the run lock.
    Busy,
    /// The droplet cannot work on this machine, whatever is tried again.
    NotApplicable,
    /// Refused before anything was written.
    Refused,
    /// Anything else.
    Failed,
    /// Stopped by a signal noted while pacman ran.
    Interrupted,
}

impl Verdict {
    /// The word the file spells it with.
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Ok => "ok",
            Verdict::Partial => "partial",
            Verdict::Busy => "busy",
            Verdict::NotApplicable => "not_applicable",
            Verdict::Refused => "refused",
            Verdict::Failed => "failed",
            Verdict::Interrupted => "interrupted",
        }
    }

    /// The state the file is closed in: `done` for a change made or one that
    /// has nothing to do here, `failed` for every other end.
    pub fn closes_as(self) -> RunState {
        match self {
            Verdict::Ok | Verdict::NotApplicable => RunState::Done,
            Verdict::Partial
            | Verdict::Busy
            | Verdict::Refused
            | Verdict::Failed
            | Verdict::Interrupted => RunState::Failed,
        }
    }
}

/// How many droplets of the run are handled, out of how many.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tally {
    pub done: usize,
    pub total: usize,
}

/// The operation file, schema 1. The keys are written in this order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationFile {
    pub schema: u32,
    /// 32 lower-case hex digits, new for each operation.
    pub id: String,
    pub verb: Verb,
    /// The droplet asked for; `null` for `undo` and `sync`.
    pub name: Option<String>,
    pub state: RunState,
    /// `null` once the operation has ended.
    pub step: Option<Step>,
    /// `null` until the run is planned.
    pub progress: Option<Tally>,
    /// The droplets the run handles, in order; empty until it is planned.
    pub droplets: Vec<String>,
    /// The process id of `op`, the main process of its unit.
    pub pid: u32,
    /// RFC 3339, UTC, whole seconds.
    pub started_at: String,
    pub finished_at: Option<String>,
    /// `null` while the operation runs.
    pub result: Option<Verdict>,
}

/// The time as the files spell it: RFC 3339, UTC, whole seconds, `Z`.
pub(crate) fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

impl OperationFile {
    /// The file of an operation that has just started: running, queued,
    /// nothing planned, with a new id and this process's id.
    pub fn start(verb: Verb, name: Option<String>) -> Result<Self, DropletError> {
        Ok(Self {
            schema: SCHEMA,
            id: random_name("")?,
            verb,
            name,
            state: RunState::Running,
            step: Some(Step::Queued),
            progress: None,
            droplets: Vec::new(),
            pid: std::process::id(),
            started_at: now(),
            finished_at: None,
            result: None,
        })
    }

    /// The run is planned: it handles `droplets`, none done yet, and its
    /// working step begins (installing, removing or fetching, by verb).
    pub fn planned(&mut self, droplets: Vec<String>) {
        self.progress = Some(Tally {
            done: 0,
            total: droplets.len(),
        });
        self.droplets = droplets;
        self.step = Some(match self.verb {
            Verb::Install => Step::Applying,
            Verb::Remove | Verb::Undo => Step::Removing,
            Verb::Sync => Step::Fetching,
        });
    }

    /// The operation ends with `verdict`: closed as `done` or `failed`, no
    /// step, the time noted.
    pub fn finish(&mut self, verdict: Verdict) {
        self.state = verdict.closes_as();
        self.step = None;
        self.finished_at = Some(now());
        self.result = Some(verdict);
    }
}

/// Writes and reads the operation file in one folder, which must be clean.
#[derive(Debug, Clone)]
pub struct OperationWriter {
    dir: PathBuf,
    owner_uid: u32,
    lock_wait: Duration,
}

fn refused(path: &str, reason: impl Into<String>) -> DropletError {
    DropletError::WriteRefused {
        path: path.to_string(),
        reason: reason.into(),
    }
}

fn failed(path: &str, step: &'static str, source: io::Error) -> DropletError {
    DropletError::WriteFailed {
        path: path.to_string(),
        step,
        source,
    }
}

impl OperationWriter {
    /// The real folder, which root must own.
    pub fn system() -> Self {
        Self::new(PathBuf::from(OPERATION_DIR), 0)
    }

    /// A writer for `dir`, which `owner_uid` must own. The tests give a
    /// folder of their own and their own user.
    pub fn new(dir: PathBuf, owner_uid: u32) -> Self {
        Self {
            dir,
            owner_uid,
            lock_wait: LOCK_WAIT,
        }
    }

    /// The same writer with another bound for the wait for the lock.
    #[cfg(test)]
    pub(crate) fn with_lock_wait(mut self, wait: Duration) -> Self {
        self.lock_wait = wait;
        self
    }

    /// The operation file.
    pub fn path(&self) -> PathBuf {
        self.dir.join(OPERATION_FILE)
    }

    /// The folder as found, or made `0755` when it is missing and `create`
    /// is set, then checked: a real folder (a link is not one), owned by the
    /// right user, with no write bit for the group or others. `false` when it
    /// is missing and not to be made.
    fn check_dir(&self, create: bool) -> Result<bool, DropletError> {
        let shown = self.dir.display().to_string();
        let meta = match fs::symlink_metadata(&self.dir) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
                self.make_dir(&shown)?;
                fs::symlink_metadata(&self.dir)
                    .map_err(|source| failed(&shown, "checking the folder", source))?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(source) => return Err(failed(&shown, "checking the folder", source)),
        };
        self.check_meta(&shown, &meta)?;
        Ok(true)
    }

    /// What makes a folder clean, read from its properties (of the path, or
    /// of the open descriptor): a real folder, owned by the right user, with
    /// no write bit for the group or others.
    fn check_meta(&self, shown: &str, meta: &Metadata) -> Result<(), DropletError> {
        if !meta.file_type().is_dir() {
            return Err(refused(
                shown,
                "it is not a real folder (a link, or another kind of file)",
            ));
        }
        if meta.uid() != self.owner_uid {
            return Err(refused(
                shown,
                format!(
                    "it belongs to user {}, not to user {}",
                    meta.uid(),
                    self.owner_uid
                ),
            ));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(refused(
                shown,
                format!(
                    "its group or others can write in it (mode {:04o})",
                    meta.mode() & 0o7777
                ),
            ));
        }
        Ok(())
    }

    /// Makes the folder `0755`, whatever the umask: a mode the readers
    /// cannot enter would hide the file from Settings.
    fn make_dir(&self, shown: &str) -> Result<(), DropletError> {
        match DirBuilder::new().mode(DIR_MODE).create(&self.dir) {
            Ok(()) => {}
            // Made by someone else a moment ago: it is checked next.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
            Err(source) => return Err(failed(shown, "making the folder", source)),
        }
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.dir)
            .and_then(|dir| dir.set_permissions(Permissions::from_mode(DIR_MODE)))
            .map_err(|source| failed(shown, "setting the folder's mode", source))
    }

    /// The folder, checked and opened once (`O_DIRECTORY | O_NOFOLLOW |
    /// O_CLOEXEC`, after the checks of [`Self::check_dir`], which are made
    /// again on the descriptor), with the lock file of that folder locked
    /// exclusively. The lock file is the object only the owner can open: the
    /// folder is never locked. The lock lasts as long as the returned guard,
    /// and the guard carries the folder's descriptor, through which every file
    /// operation of the write goes. `None` when the folder is missing and
    /// `create` is not set. Every path that writes takes its lock here, so
    /// that none can skip it.
    fn lock_folder(&self, create: bool) -> Result<Option<FolderLock>, DropletError> {
        if !self.check_dir(create)? {
            return Ok(None);
        }
        let shown = self.dir.display().to_string();
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.dir)
            .map_err(|source| failed(&shown, "opening the folder", source))?;
        let meta = dir
            .metadata()
            .map_err(|source| failed(&shown, "checking the folder", source))?;
        self.check_meta(&shown, &meta)?;
        let lock = self.open_lock_file(&dir)?;
        self.wait_for_lock(&lock)?;
        Ok(Some(FolderLock { dir, lock }))
    }

    /// The lock file of the folder `dir`, opened from its descriptor with
    /// read and write, created `0600` whatever the umask, no link followed.
    /// Refused unless it is a regular file of the right owner, with one link
    /// and no permission bit for group or others.
    fn open_lock_file(&self, dir: &File) -> Result<File, DropletError> {
        let shown = self.dir.join(LOCK_FILE).display().to_string();
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(LOCK_MODE)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(at(dir, LOCK_FILE))
            .map_err(|source| match source.raw_os_error() {
                Some(libc::ELOOP) => refused(&shown, "it is a link, not a file of its own"),
                _ => failed(&shown, "opening the lock file", source),
            })?;
        let meta = lock
            .metadata()
            .map_err(|source| failed(&shown, "checking the lock file", source))?;
        if !meta.file_type().is_file() {
            return Err(refused(&shown, "it is not a regular file"));
        }
        if meta.uid() != self.owner_uid {
            return Err(refused(
                &shown,
                format!(
                    "it belongs to user {}, not to user {}",
                    meta.uid(),
                    self.owner_uid
                ),
            ));
        }
        if meta.mode() & 0o7077 != 0 {
            return Err(refused(
                &shown,
                format!(
                    "its mode is {:04o}: group and others must have no access",
                    meta.mode() & 0o7777
                ),
            ));
        }
        if meta.nlink() != 1 {
            let reason = format!("it has {} links, not 1", meta.nlink());
            return Err(refused(&shown, reason));
        }
        if meta.mode() & 0o777 != LOCK_MODE {
            if let Err(source) = lock.set_permissions(Permissions::from_mode(LOCK_MODE)) {
                return Err(failed(&shown, "setting the lock file's mode", source));
            }
        }
        Ok(lock)
    }

    /// Takes `flock(LOCK_EX | LOCK_NB)` on `lock`, again after a short pause
    /// when the lock is held or a signal cuts the try, for at most the bound
    /// of this writer: past it the write is skipped, so a holder that never
    /// lets go cannot freeze the caller.
    fn wait_for_lock(&self, lock: &File) -> Result<(), DropletError> {
        let shown = self.dir.join(LOCK_FILE).display().to_string();
        let started = Instant::now();
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok(()),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(TryLockError::Error(source)) => {
                    return Err(failed(&shown, "locking the lock file", source));
                }
            }
            let elapsed = started.elapsed();
            if elapsed >= self.lock_wait {
                return Err(refused(
                    &shown,
                    "the lock is held by another process: the write is skipped",
                ));
            }
            std::thread::sleep(LOCK_RETRY.min(self.lock_wait - elapsed));
        }
    }

    /// [`Self::lock_folder`] for a write, which makes the folder when it is
    /// missing, so a missing folder is never the answer.
    fn lock_for_write(&self) -> Result<FolderLock, DropletError> {
        match self.lock_folder(true)? {
            Some(guard) => Ok(guard),
            None => {
                let shown = self.dir.display().to_string();
                Err(refused(&shown, "the folder is missing"))
            }
        }
    }

    /// The bytes of `file`, as written: its JSON and a new line, refused
    /// whole when they are over 4 KiB.
    fn encode(&self, file: &OperationFile) -> Result<Vec<u8>, DropletError> {
        let shown = self.path().display().to_string();
        let mut bytes = serde_json::to_vec(file)?;
        bytes.push(b'\n');
        if bytes.len() > WRITE_MAX_BYTES {
            return Err(refused(
                &shown,
                format!("the file would be {} bytes, over 4 KiB", bytes.len()),
            ));
        }
        Ok(bytes)
    }

    /// Puts `bytes` in place as the file `file_name` of the folder (see the
    /// module): a new name in the folder, opened with `create_new` and no link
    /// followed, mode `0644` whatever the umask, synced, moved over the old
    /// one, the folder synced. Every step goes through the folder's descriptor
    /// held by the guard. This is the one place that replaces a file of the
    /// folder, and it asks for the folder's guard, so that nothing replaces
    /// one without the lock.
    fn store(&self, guard: &FolderLock, file_name: &str, bytes: &[u8]) -> Result<(), DropletError> {
        let shown = self.dir.join(file_name).display().to_string();
        let temp_name = random_name(TEMP_PREFIX)
            .map_err(|source| failed(&shown, "naming the temporary file", source))?;
        let temp = at(&guard.dir, &temp_name);
        let renamed = write_new(&temp, bytes)
            .map_err(|source| failed(&shown, "writing the temporary file", source))
            .and_then(|()| {
                fs::rename(&temp, at(&guard.dir, file_name))
                    .map_err(|source| failed(&shown, "renaming the file", source))
            });
        if let Err(error) = renamed {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        if let Err(source) = guard.dir.sync_all() {
            return Err(failed(&shown, "syncing the folder", source));
        }
        Ok(())
    }

    /// Writes `file` as the operation file (see the module), under the lock
    /// of the folder: a new name in the folder, opened with `create_new` and
    /// no link followed, mode `0644` whatever the umask, synced, renamed over
    /// the old one, the folder synced. The folder is checked first; one that
    /// is not clean is an error and nothing is written. For the operation
    /// that holds the run lock, which owns the file: another one writes with
    /// [`Self::write_unless_live`].
    pub fn write(&self, file: &OperationFile) -> Result<(), DropletError> {
        let bytes = self.encode(file)?;
        let guard = self.lock_for_write()?;
        self.store(&guard, OPERATION_FILE, &bytes)
    }

    /// Writes `file` unless the file in place says `running` for a process
    /// that is still alive: that is another operation's file, and an `op`
    /// that is refused (a bad name, a busy lock) must not replace it, or
    /// Settings would stop seeing the operation in progress. The check and
    /// the write are made under one lock of the folder. A file that is
    /// missing, closed, unreadable or not the file of the contract counts as
    /// no running operation. `true` when `file` was written.
    pub fn write_unless_live(&self, file: &OperationFile) -> Result<bool, DropletError> {
        let bytes = self.encode(file)?;
        let guard = self.lock_for_write()?;
        let current = self
            .read_file(&at(&guard.dir, OPERATION_FILE))
            .ok()
            .flatten();
        if current.is_some_and(|current| runs_live(&current)) {
            return Ok(false);
        }
        self.store(&guard, OPERATION_FILE, &bytes)?;
        Ok(true)
    }

    /// Writes `report` as `compat.json` through the same checked path and
    /// the same lock as [`Self::write`]. A report that would pass 4 KiB is
    /// cut to the droplets that fit, the first ones kept: a file that says
    /// less is better than none, and the hook must never fail for its size.
    pub fn write_compat(&self, report: &CompatReport) -> Result<(), DropletError> {
        let mut report = report.clone();
        let bytes = loop {
            let mut bytes = serde_json::to_vec(&report)?;
            bytes.push(b'\n');
            if bytes.len() <= WRITE_MAX_BYTES || report.droplets.is_empty() {
                break bytes;
            }
            report.droplets.pop();
        };
        if bytes.len() > WRITE_MAX_BYTES {
            let shown = self.dir.join(COMPAT_FILE).display().to_string();
            return Err(refused(
                &shown,
                format!("the file would be {} bytes, over 4 KiB", bytes.len()),
            ));
        }
        let guard = self.lock_for_write()?;
        self.store(&guard, COMPAT_FILE, &bytes)
    }

    /// Writes `status`, the outcome of the last admission of the catalogue, as
    /// `catalog.json` through the same checked path and the same lock as
    /// [`Self::write`]. The status is a few closed words and numbers, far
    /// under 4 KiB; one that is not is refused whole.
    pub fn write_catalog_status(&self, status: &CatalogStatus) -> Result<(), DropletError> {
        let mut bytes = serde_json::to_vec(status)?;
        bytes.push(b'\n');
        if bytes.len() > WRITE_MAX_BYTES {
            let shown = self.dir.join(CATALOG_FILE).display().to_string();
            return Err(refused(
                &shown,
                format!("the file would be {} bytes, over 4 KiB", bytes.len()),
            ));
        }
        let guard = self.lock_for_write()?;
        self.store(&guard, CATALOG_FILE, &bytes)
    }

    /// Writes `inventory` as `inventory.json` through the same checked path
    /// and the same lock as [`Self::write`]: its JSON on one line and a new
    /// line, refused whole when that is over 1 MiB. Nothing is cut, since a
    /// part of an inventory is not an inventory.
    pub fn write_inventory(&self, inventory: &impl Serialize) -> Result<(), DropletError> {
        let mut bytes = serde_json::to_vec(inventory)?;
        bytes.push(b'\n');
        if bytes.len() > INVENTORY_MAX_BYTES {
            let shown = self.dir.join(INVENTORY_FILE).display().to_string();
            return Err(refused(
                &shown,
                format!("the file would be {} bytes, over 1 MiB", bytes.len()),
            ));
        }
        let guard = self.lock_for_write()?;
        self.store(&guard, INVENTORY_FILE, &bytes)
    }

    /// The operation file, if there is one: from a clean folder, a regular
    /// file of the right owner that no link led to, at most 64 KiB. `None`
    /// when there is no folder or no file.
    pub fn read(&self) -> Result<Option<OperationFile>, DropletError> {
        if !self.check_dir(false)? {
            return Ok(None);
        }
        self.read_file(&self.path())
    }

    /// The file of [`Self::read`], from a folder that was just checked, read
    /// at `from`: its path, or its name under the descriptor of the folder
    /// when the lock is held.
    fn read_file(&self, from: &Path) -> Result<Option<OperationFile>, DropletError> {
        let shown = self.path().display().to_string();
        // Never blocks on a pipe someone put there.
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(from);
        let file = match opened {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(failed(&shown, "opening the file", source)),
        };
        let refuse = |reason: &str| DropletError::EngineFileRefused {
            label: "operation file",
            path: shown.clone(),
            reason: reason.to_string(),
        };
        let meta = file
            .metadata()
            .map_err(|source| failed(&shown, "reading the file's properties", source))?;
        if !meta.is_file() {
            return Err(refuse("is not a regular file"));
        }
        if meta.uid() != self.owner_uid {
            return Err(refuse("belongs to another user"));
        }
        let mut bytes = Vec::new();
        file.take(READ_MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|source| failed(&shown, "reading the file", source))?;
        if bytes.len() as u64 > READ_MAX_BYTES {
            return Err(refuse("is over 64 KiB"));
        }
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    /// For `op finish`, which runs once `op` has ended: when the file still
    /// says `running` and its process is gone, the operation was cut (killed,
    /// or stopped past its time), so the file is closed as failed with the
    /// result `interrupted`. A `running` file whose process is alive belongs
    /// to a run that goes on, and any other file is left alone. The check and
    /// the write are made under one lock of the folder. `true` when the file
    /// was closed.
    pub fn close_if_running(&self) -> Result<bool, DropletError> {
        let Some(guard) = self.lock_folder(false)? else {
            return Ok(false);
        };
        match self.read_file(&at(&guard.dir, OPERATION_FILE))? {
            Some(mut file) if file.state == RunState::Running && !pid_alive(file.pid) => {
                file.finish(Verdict::Interrupted);
                self.store(&guard, OPERATION_FILE, &self.encode(&file)?)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

/// The exclusive lock of the operation folder, held while this value lives
/// and released when it drops: the lock is on the lock file, which only the
/// owner can open. It also carries the descriptor of the folder, through which
/// every file operation of a write goes. Made by
/// [`OperationWriter::lock_folder`] only.
#[derive(Debug)]
struct FolderLock {
    dir: File,
    lock: File,
}

impl Drop for FolderLock {
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

/// Whether the process `pid` exists: a signal 0 is sent, which delivers
/// nothing. A process of another user answers `EPERM` and is alive all the
/// same; `ESRCH` means it is gone. A pid of 0 or over `i32::MAX` is no
/// process (0 would mean this process group), so it counts as gone.
fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid == 0 {
        return false;
    }
    // SAFETY: `kill` with the signal 0 only checks that `pid` can be
    // signalled; it takes no pointer and changes nothing.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Whether `file` is the file of an operation that is still going on: it
/// says `running` and its process is alive.
fn runs_live(file: &OperationFile) -> bool {
    file.state == RunState::Running && pid_alive(file.pid)
}

/// Writes `bytes` to a new file `path`: `create_new`, no link followed, not
/// inherited by a child, mode `0644` set on the descriptor so the umask does
/// not matter, synced.
fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    file.set_permissions(Permissions::from_mode(FILE_MODE))?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// What a stopped pacman step says in its failure: the signal that was
/// noted while it ran (see the signals module).
const NOTED_MARK: &str = " noted while it ran";

/// Whether `error` is a run that stopped because a signal was noted while
/// pacman ran: the packages step says so in its status, and the rollback,
/// the kept packages and the incomplete undo carry that text along.
pub fn is_interruption(error: &DropletError) -> bool {
    match error {
        DropletError::PacmanFailed { status, .. } | DropletError::PackagesLeft { status, .. } => {
            status.contains(NOTED_MARK)
        }
        DropletError::RolledBack { cause, .. } | DropletError::PackagesKept { cause, .. } => {
            is_interruption(cause)
        }
        DropletError::UndoIncomplete { left, .. } => left.contains(NOTED_MARK),
        _ => false,
    }
}

/// The program that holds the shutdown inhibitor, by its fixed path.
pub const SYSTEMD_INHIBIT: &str = "/usr/bin/systemd-inhibit";
/// The program the inhibitor runs: it waits on its input until `op` ends.
pub const CAT: &str = "/usr/bin/cat";
/// Where the language of the machine is set.
pub const LOCALE_CONF: &str = "/etc/locale.conf";
/// The reason the inhibitor gives when the machine's language is French.
pub const REASON_FR: &str = "Modification des droplets en cours";
/// The reason the inhibitor gives otherwise.
pub const REASON_EN: &str = "Changing hardware droplets";
/// The most of the locale file that is read.
const LOCALE_MAX_BYTES: u64 = 4096;

/// The reason the inhibitor shows: French when the last `LANG=` line of
/// `locale_conf` starts with `fr` (quotes stripped), English in every other
/// case, an unreadable file included. At most 4 KiB are read.
pub fn inhibit_reason(locale_conf: &Path) -> &'static str {
    let lang = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(locale_conf)
        .ok()
        .and_then(|file| {
            let mut bytes = Vec::new();
            file.take(LOCALE_MAX_BYTES).read_to_end(&mut bytes).ok()?;
            Some(String::from_utf8_lossy(&bytes).into_owned())
        })
        .and_then(|text| {
            // As in a shell environment file, the last assignment wins.
            text.lines()
                .filter_map(|line| {
                    line.trim()
                        .strip_prefix("LANG=")
                        .map(|value| value.trim().trim_matches(['"', '\'']).to_string())
                })
                .next_back()
        });
    match lang {
        Some(lang) if lang.starts_with("fr") => REASON_FR,
        _ => REASON_EN,
    }
}

/// The inhibitor's command line, fixed: the program by its path, a cleared
/// environment with `PATH` and `LC_ALL` only, input from a pipe `op` keeps,
/// no standard output. Its standard error is `op`'s own, which is the unit's
/// journal: a refusal of the login manager must be somewhere a person can
/// read it.
pub fn inhibitor_command(reason: &str) -> Command {
    let mut command = Command::new(SYSTEMD_INHIBIT);
    command
        .arg("--what=shutdown")
        .arg("--mode=block")
        .arg("--who=hyprnux-droplet")
        .arg(format!("--why={reason}"))
        .arg(CAT)
        .env_clear()
        .env("PATH", "/usr/bin")
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    command
}

/// A shutdown inhibitor held for as long as this value lives. Dropping it
/// closes the pipe, which ends the program the inhibitor runs and so
/// releases the lock, then waits for the child. A child that ended with a
/// status that is not success (it could not take the lock, or died early) is
/// said on stderr then: the run it guarded is over, so it only informs.
#[derive(Debug)]
pub struct Inhibitor {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl Inhibitor {
    /// Starts the inhibitor with `reason`. The caller says on stderr that
    /// it could not, and goes on without: a lock that cannot be taken must
    /// not stop a change.
    pub fn start(reason: &str) -> io::Result<Self> {
        Self::hold(inhibitor_command(reason))
    }

    /// Spawns `command`, whose input is a pipe, and keeps the pipe.
    fn hold(mut command: Command) -> io::Result<Self> {
        let mut child = command.spawn()?;
        let stdin = child.stdin.take();
        Ok(Self { child, stdin })
    }
}

/// The line the drop of an inhibitor says on stderr for how its child
/// ended, or `None` when it ended with success.
fn ended_note(waited: io::Result<ExitStatus>) -> Option<String> {
    let how = match waited {
        Ok(status) if status.success() => return None,
        Ok(status) => status.to_string(),
        Err(error) => format!("it could not be waited for: {error}"),
    };
    Some(format!("! the shutdown inhibitor ended: {how}"))
}

impl Drop for Inhibitor {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Some(note) = ended_note(self.child.wait()) {
            eprintln!("{note}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::store::Outcome;
    use crate::core::compat::{CompatCode, CompatEntry};
    use crate::core::types::DropletName;
    use crate::engine::atomic_write::is_random_name;
    use crate::test_dirs::scratch;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    fn bench() -> (TempDir, u32) {
        let dir = scratch("operation-");
        let uid = fs::metadata(dir.path()).unwrap().uid();
        (dir, uid)
    }

    fn writer_in(dir: &TempDir, uid: u32) -> OperationWriter {
        OperationWriter::new(dir.path().join("hyprnux-droplet"), uid)
    }

    /// The file of the plan: an install of two droplets, half done.
    fn sample() -> OperationFile {
        OperationFile {
            schema: 1,
            id: "3f0c9a5e7b1d4c2e8a6f0b9d1c3e5a77".to_string(),
            verb: Verb::Install,
            name: Some("camera-hm1092-ir".to_string()),
            state: RunState::Running,
            step: Some(Step::Applying),
            progress: Some(Tally { done: 0, total: 2 }),
            droplets: vec!["camera-ipu6".to_string(), "camera-hm1092-ir".to_string()],
            pid: 4242,
            started_at: "2026-12-07T09:30:00Z".to_string(),
            finished_at: None,
            result: None,
        }
    }

    /// The id of a process that has ended and been waited for, so that no
    /// process has it (a test process may start `true`).
    fn dead_pid() -> u32 {
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    /// The file of the plan, running for process `pid`.
    fn running_for(pid: u32) -> OperationFile {
        let mut file = sample();
        file.pid = pid;
        file
    }

    /// The file of an operation refused: closed, with another id.
    fn refusal() -> OperationFile {
        let mut file = sample();
        file.id = "00000000000000000000000000000001".to_string();
        file.pid = std::process::id();
        file.finish(Verdict::Busy);
        file
    }

    /// The six ways of writing, by name.
    const WAYS: [&str; 6] = [
        "write",
        "write_unless_live",
        "write_compat",
        "write_catalog_status",
        "write_inventory",
        "close_if_running",
    ];

    /// A small inventory-shaped value, as the command's JSON would give it.
    fn inventory_sample() -> serde_json::Value {
        serde_json::json!({
            "schema": 1,
            "edition": "community",
            "resolution_error": false,
            "machine": {"vendor": "Example Vendor", "model": "21XX0000"},
            "devices": [{"id": "pci:0000:00:05.0", "state": "applied"}],
            "droplets": [{"name": "camera-ipu6", "state": "applied"}],
            "last_run": null
        })
    }

    /// The status of an admission that took in the series 1790000100.
    fn catalog_sample() -> CatalogStatus {
        CatalogStatus {
            schema: 1,
            last_check: "2026-12-07T11:00:00Z".to_string(),
            outcome: Outcome::Admitted,
            reason: None,
            anchor: Some("hyprnux".to_string()),
            serial: Some(1_790_000_100),
        }
    }

    /// One try at the way `name` of writing, with a closed file (a report of
    /// one droplet for the hook): `Ok` when it wrote or had nothing to do.
    fn way(writer: &OperationWriter, name: &str) -> Result<(), DropletError> {
        match name {
            "write" => writer.write(&refusal()),
            "write_unless_live" => writer.write_unless_live(&refusal()).map(|_| ()),
            "write_compat" => writer.write_compat(&compat_sample(1)),
            "write_catalog_status" => writer.write_catalog_status(&catalog_sample()),
            "write_inventory" => writer.write_inventory(&inventory_sample()),
            _ => writer.close_if_running().map(|_| ()),
        }
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    // The file has exactly the keys of the contract, in its order.
    #[test]
    fn test_file_keys_and_order_are_the_contract() {
        assert_eq!(
            serde_json::to_string(&sample()).unwrap(),
            concat!(
                r#"{"schema":1,"id":"3f0c9a5e7b1d4c2e8a6f0b9d1c3e5a77","verb":"install","#,
                r#""name":"camera-hm1092-ir","state":"running","step":"applying","#,
                r#""progress":{"done":0,"total":2},"#,
                r#""droplets":["camera-ipu6","camera-hm1092-ir"],"pid":4242,"#,
                r#""started_at":"2026-12-07T09:30:00Z","finished_at":null,"result":null}"#
            )
        );
        let mut ended = sample();
        ended.verb = Verb::Undo;
        ended.name = None;
        ended.progress = None;
        ended.finish(Verdict::Busy);
        let json: serde_json::Value = serde_json::to_value(&ended).unwrap();
        assert_eq!(json["name"], serde_json::Value::Null);
        assert_eq!(json["step"], serde_json::Value::Null);
        assert_eq!(json["progress"], serde_json::Value::Null);
        assert_eq!(json["result"], "busy");
        assert_eq!(json["state"], "failed");
    }

    // The closed values are the contract's words, and `sync` parses.
    #[test]
    fn test_closed_values_use_the_contract_words() {
        let words = |value: serde_json::Result<String>| value.unwrap();
        for (verb, word) in [
            (Verb::Install, "install"),
            (Verb::Remove, "remove"),
            (Verb::Undo, "undo"),
            (Verb::Sync, "sync"),
        ] {
            assert_eq!(words(serde_json::to_string(&verb)), format!("\"{word}\""));
            assert_eq!(
                serde_json::from_str::<Verb>(&format!("\"{word}\"")).unwrap(),
                verb
            );
        }
        for (step, word) in [
            (Step::Queued, "queued"),
            (Step::Planning, "planning"),
            (Step::Applying, "applying"),
            (Step::Removing, "removing"),
            (Step::Fetching, "fetching"),
            (Step::Finishing, "finishing"),
        ] {
            assert_eq!(words(serde_json::to_string(&step)), format!("\"{word}\""));
        }
        for (verdict, word) in [
            (Verdict::Ok, "ok"),
            (Verdict::Partial, "partial"),
            (Verdict::Busy, "busy"),
            (Verdict::NotApplicable, "not_applicable"),
            (Verdict::Refused, "refused"),
            (Verdict::Failed, "failed"),
            (Verdict::Interrupted, "interrupted"),
        ] {
            assert_eq!(verdict.as_str(), word);
            assert_eq!(
                words(serde_json::to_string(&verdict)),
                format!("\"{word}\"")
            );
        }
        assert!(serde_json::from_str::<Verb>("\"upgrade\"").is_err());
        assert!(serde_json::from_str::<Verdict>("\"stopped\"").is_err());
    }

    // The keys the contract removed are refused, and so is any other.
    #[test]
    fn test_file_refuses_unknown_and_removed_keys() {
        let line = serde_json::to_string(&sample()).unwrap();
        assert!(serde_json::from_str::<OperationFile>(&line).is_ok());
        for key in ["message", "current", "exit_code", "updated_at", "other"] {
            let changed = line.replacen('{', &format!("{{\"{key}\":null,"), 1);
            assert!(
                serde_json::from_str::<OperationFile>(&changed).is_err(),
                "{key}"
            );
        }
        let progress = line.replace("\"total\":2", "\"total\":2,\"percent\":50");
        assert!(serde_json::from_str::<OperationFile>(&progress).is_err());
    }

    // A started operation is running and queued, with nothing planned, a new
    // 32-digit id, this process's id and a time in whole seconds, UTC.
    #[test]
    fn test_start_is_running_and_queued() {
        let first = OperationFile::start(Verb::Remove, Some("x".to_string())).unwrap();
        let second = OperationFile::start(Verb::Remove, Some("x".to_string())).unwrap();
        assert!(is_random_name("", &first.id), "{}", first.id);
        assert_ne!(first.id, second.id);
        assert_eq!(first.schema, 1);
        assert_eq!(first.pid, std::process::id());
        assert_eq!(first.state, RunState::Running);
        assert_eq!(first.step, Some(Step::Queued));
        assert_eq!(first.progress, None);
        assert!(first.droplets.is_empty());
        assert_eq!(first.finished_at, None);
        assert_eq!(first.result, None);
        assert!(first.started_at.ends_with('Z'), "{}", first.started_at);
        assert!(!first.started_at.contains('.'), "{}", first.started_at);
        let parsed = chrono::DateTime::parse_from_rfc3339(&first.started_at).unwrap();
        assert_eq!(parsed.offset().local_minus_utc(), 0);
    }

    // Planning names the droplets, starts the count at none done and picks
    // the working step of the verb.
    #[test]
    fn test_planned_sets_the_droplets_the_count_and_the_step() {
        for (verb, step) in [
            (Verb::Install, Step::Applying),
            (Verb::Remove, Step::Removing),
            (Verb::Undo, Step::Removing),
            (Verb::Sync, Step::Fetching),
        ] {
            let mut file = OperationFile::start(verb, None).unwrap();
            file.planned(vec!["a".to_string(), "b".to_string(), "c".to_string()]);
            assert_eq!(file.step, Some(step));
            assert_eq!(file.progress, Some(Tally { done: 0, total: 3 }));
            assert_eq!(file.droplets, ["a", "b", "c"]);
        }
    }

    // An end closes the file: ok and not applicable are `done`, every other
    // result is `failed`; no step, the time set, the result named.
    #[test]
    fn test_finish_closes_done_or_failed() {
        for verdict in [
            Verdict::Ok,
            Verdict::Partial,
            Verdict::Busy,
            Verdict::NotApplicable,
            Verdict::Refused,
            Verdict::Failed,
            Verdict::Interrupted,
        ] {
            let mut file = sample();
            file.finish(verdict);
            let closed = matches!(verdict, Verdict::Ok | Verdict::NotApplicable);
            assert_eq!(
                file.state,
                if closed {
                    RunState::Done
                } else {
                    RunState::Failed
                },
                "{verdict:?}"
            );
            assert_eq!(file.step, None);
            assert_eq!(file.result, Some(verdict));
            let at = file.finished_at.unwrap();
            assert!(at.ends_with('Z'), "{at}");
            assert!(chrono::DateTime::parse_from_rfc3339(&at).is_ok());
        }
    }

    // The folder is made `0755` when missing, the file is `0644` and readable
    // back, and no temporary file is left in the folder: only the lock file.
    #[test]
    fn test_write_makes_the_folder_and_a_0644_file() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        assert_eq!(writer.read().unwrap(), None);
        writer.write(&sample()).unwrap();
        let folder = dir.path().join("hyprnux-droplet");
        assert_eq!(
            fs::metadata(&folder).unwrap().mode() & 0o7777,
            0o755,
            "folder"
        );
        let meta = fs::metadata(writer.path()).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o644);
        assert_eq!(meta.uid(), uid);
        assert_eq!(names_in(&folder), [".lock", "operation.json"]);
        let text = fs::read_to_string(writer.path()).unwrap();
        assert!(text.ends_with('\n') && text.len() <= WRITE_MAX_BYTES);
        assert_eq!(writer.read().unwrap(), Some(sample()));
    }

    // A second write replaces the file whole; the reader sees the new one.
    #[test]
    fn test_write_replaces_the_file() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        writer.write(&sample()).unwrap();
        let mut next = sample();
        next.planned(vec!["only".to_string()]);
        next.finish(Verdict::Ok);
        writer.write(&next).unwrap();
        assert_eq!(writer.read().unwrap(), Some(next));
        assert_eq!(
            names_in(&dir.path().join("hyprnux-droplet")),
            [".lock", "operation.json"]
        );
    }

    // A folder that is not clean is never written to: a link to a real
    // folder, a file, another owner, group or other write. The error says
    // why, and nothing is left behind.
    #[test]
    fn test_unclean_folder_means_no_write() {
        let (dir, uid) = bench();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::set_permissions(&real, Permissions::from_mode(0o755)).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let file = dir.path().join("file");
        fs::write(&file, b"x").unwrap();

        let refusals = [
            (OperationWriter::new(link, uid), "not a real folder"),
            (OperationWriter::new(file, uid), "not a real folder"),
            (
                OperationWriter::new(real.clone(), uid + 1),
                "belongs to user",
            ),
        ];
        for (writer, why) in refusals {
            match writer.write(&sample()) {
                Err(DropletError::WriteRefused { reason, .. }) => {
                    assert!(reason.contains(why), "{reason}")
                }
                other => panic!("expected a refusal ({why}), got {other:?}"),
            }
        }
        for mode in [0o775, 0o757, 0o777] {
            fs::set_permissions(&real, Permissions::from_mode(mode)).unwrap();
            let writer = OperationWriter::new(real.clone(), uid);
            match writer.write(&sample()) {
                Err(DropletError::WriteRefused { reason, .. }) => {
                    assert!(reason.contains("can write"), "{mode:o}: {reason}")
                }
                other => panic!("expected a refusal for {mode:o}, got {other:?}"),
            }
            assert!(writer.read().is_err(), "{mode:o}");
        }
        assert!(names_in(&real).is_empty(), "{:?}", names_in(&real));
    }

    // A file over 4 KiB is refused whole: nothing is written.
    #[test]
    fn test_write_refuses_a_file_over_4_kib() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        let mut big = sample();
        big.droplets = (0..200).map(|n| format!("droplet-number-{n:04}")).collect();
        match writer.write(&big) {
            Err(DropletError::WriteRefused { reason, .. }) => {
                assert!(reason.contains("4 KiB"), "{reason}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(!writer.path().exists());
    }

    /// A report of `count` droplets, each with two codes.
    fn compat_sample(count: usize) -> CompatReport {
        CompatReport {
            schema: 1,
            checked_at: "2026-12-07T09:30:00Z".to_string(),
            droplets: (0..count)
                .map(|n| CompatEntry {
                    name: format!("droplet-number-{n:04}"),
                    compat: vec![CompatCode::ModuleNotBuilt, CompatCode::ModuleMissing],
                })
                .collect(),
        }
    }

    // The report is written like the operation file: the folder made
    // `0755`, the file `0644` and readable back, no temporary file left, and
    // the operation file next to it untouched.
    #[test]
    fn test_write_compat_makes_a_0644_file_in_a_clean_folder() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        let folder = dir.path().join("hyprnux-droplet");
        writer.write(&sample()).unwrap();
        let report = compat_sample(2);
        writer.write_compat(&report).unwrap();
        let path = folder.join(COMPAT_FILE);
        assert_eq!(COMPAT_FILE, "compat.json");
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o644);
        assert_eq!(meta.uid(), uid);
        assert_eq!(
            names_in(&folder),
            [".lock", "compat.json", "operation.json"]
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.ends_with('\n') && text.len() <= WRITE_MAX_BYTES);
        assert_eq!(serde_json::from_str::<CompatReport>(&text).unwrap(), report);
        assert_eq!(writer.read().unwrap(), Some(sample()));

        let next = compat_sample(1);
        writer.write_compat(&next).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(serde_json::from_str::<CompatReport>(&text).unwrap(), next);
        assert_eq!(
            names_in(&folder),
            [".lock", "compat.json", "operation.json"]
        );
    }

    // The status of the catalogue is written like the report: `0644`, one
    // line, the closed words of the contract, no temporary file left, and
    // the other files of the folder untouched.
    #[test]
    fn test_write_catalog_status_makes_a_0644_file_with_closed_words() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        let folder = dir.path().join("hyprnux-droplet");
        writer.write(&sample()).unwrap();
        writer.write_compat(&compat_sample(1)).unwrap();
        writer.write_catalog_status(&catalog_sample()).unwrap();
        let path = folder.join(CATALOG_FILE);
        assert_eq!(CATALOG_FILE, "catalog.json");
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o644);
        assert_eq!(meta.uid(), uid);
        assert_eq!(
            names_in(&folder),
            [".lock", "catalog.json", "compat.json", "operation.json"]
        );
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            concat!(
                r#"{"schema":1,"last_check":"2026-12-07T11:00:00Z","outcome":"admitted","#,
                r#""anchor":"hyprnux","serial":1790000100}"#,
                "\n"
            )
        );
        let mut next = catalog_sample();
        next.outcome = Outcome::StoreFull;
        writer.write_catalog_status(&next).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(serde_json::from_str::<CatalogStatus>(&text).unwrap(), next);
        assert_eq!(writer.read().unwrap(), Some(sample()));
    }

    // The inventory is written like the other files: the folder made `0755`,
    // the file `0644`, one line, read back equal, replaced whole by the next
    // write, no temporary file left, and the other files of the folder
    // untouched.
    #[test]
    fn test_write_inventory_makes_a_0644_file_that_reads_back_equal() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        let folder = dir.path().join("hyprnux-droplet");
        writer.write(&sample()).unwrap();
        let value = inventory_sample();
        writer.write_inventory(&value).unwrap();
        let path = folder.join(INVENTORY_FILE);
        assert_eq!(INVENTORY_FILE, "inventory.json");
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o644);
        assert_eq!(meta.uid(), uid);
        assert_eq!(
            fs::metadata(&folder).unwrap().mode() & 0o7777,
            0o755,
            "folder"
        );
        assert_eq!(
            names_in(&folder),
            [".lock", "inventory.json", "operation.json"]
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.ends_with('\n'));
        assert_eq!(text.matches('\n').count(), 1, "one line");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            value
        );
        assert_eq!(writer.read().unwrap(), Some(sample()));

        let mut next = inventory_sample();
        next["droplets"] = serde_json::json!([]);
        writer.write_inventory(&next).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            next
        );
        assert_eq!(
            names_in(&folder),
            [".lock", "inventory.json", "operation.json"]
        );
    }

    // The inventory may pass 4 KiB, which the other files may not, up to
    // 1 MiB with its new line: a file of exactly that size is written, one
    // byte more is refused whole and the file in place is left as it was.
    #[test]
    fn test_write_inventory_is_bounded_at_1_mib() {
        assert_eq!(INVENTORY_MAX_BYTES, 1024 * 1024);
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        let folder = dir.path().join("hyprnux-droplet");
        let path = folder.join(INVENTORY_FILE);
        let padded = |pad: usize| serde_json::json!({ "pad": "x".repeat(pad) });
        let base = serde_json::to_vec(&padded(0)).unwrap().len() + 1;

        let fits = padded(INVENTORY_MAX_BYTES - base);
        writer.write_inventory(&fits).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            INVENTORY_MAX_BYTES as u64
        );
        let before = fs::read(&path).unwrap();

        match writer.write_inventory(&padded(INVENTORY_MAX_BYTES - base + 1)) {
            Err(DropletError::WriteRefused { path, reason }) => {
                assert!(path.ends_with(INVENTORY_FILE), "{path}");
                assert!(reason.contains("1 MiB"), "{reason}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(names_in(&folder), [".lock", "inventory.json"]);
    }

    // A folder that is not clean gets no inventory either: a link, another
    // owner, a group or other write; nothing is left behind.
    #[test]
    fn test_write_inventory_in_an_unclean_folder_writes_nothing() {
        let (dir, uid) = bench();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::set_permissions(&real, Permissions::from_mode(0o755)).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let refusals = [
            (OperationWriter::new(link, uid), "not a real folder"),
            (
                OperationWriter::new(real.clone(), uid + 1),
                "belongs to user",
            ),
        ];
        for (writer, why) in refusals {
            match writer.write_inventory(&inventory_sample()) {
                Err(DropletError::WriteRefused { reason, .. }) => {
                    assert!(reason.contains(why), "{reason}")
                }
                other => panic!("expected a refusal ({why}), got {other:?}"),
            }
        }
        for mode in [0o775, 0o757, 0o777] {
            fs::set_permissions(&real, Permissions::from_mode(mode)).unwrap();
            let writer = OperationWriter::new(real.clone(), uid);
            match writer.write_inventory(&inventory_sample()) {
                Err(DropletError::WriteRefused { reason, .. }) => {
                    assert!(reason.contains("can write"), "{mode:o}: {reason}")
                }
                other => panic!("expected a refusal for {mode:o}, got {other:?}"),
            }
        }
        assert!(names_in(&real).is_empty(), "{:?}", names_in(&real));
    }

    // A folder that is not clean gets no report either: a link, another
    // owner, a group or other write; nothing is left behind.
    #[test]
    fn test_write_compat_in_an_unclean_folder_writes_nothing() {
        let (dir, uid) = bench();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::set_permissions(&real, Permissions::from_mode(0o755)).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let refusals = [
            (OperationWriter::new(link, uid), "not a real folder"),
            (
                OperationWriter::new(real.clone(), uid + 1),
                "belongs to user",
            ),
        ];
        for (writer, why) in refusals {
            match writer.write_compat(&compat_sample(1)) {
                Err(DropletError::WriteRefused { reason, .. }) => {
                    assert!(reason.contains(why), "{reason}")
                }
                other => panic!("expected a refusal ({why}), got {other:?}"),
            }
        }
        for mode in [0o775, 0o757, 0o777] {
            fs::set_permissions(&real, Permissions::from_mode(mode)).unwrap();
            let writer = OperationWriter::new(real.clone(), uid);
            match writer.write_compat(&compat_sample(1)) {
                Err(DropletError::WriteRefused { reason, .. }) => {
                    assert!(reason.contains("can write"), "{mode:o}: {reason}")
                }
                other => panic!("expected a refusal for {mode:o}, got {other:?}"),
            }
        }
        assert!(names_in(&real).is_empty(), "{:?}", names_in(&real));
    }

    // A report over 4 KiB is cut, never refused: the first droplets that
    // fit are kept, in order, and one more would not have fit.
    #[test]
    fn test_write_compat_cuts_a_big_report_to_fit() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        let full = compat_sample(200);
        let size = |report: &CompatReport| serde_json::to_vec(report).unwrap().len() + 1;
        assert!(size(&full) > WRITE_MAX_BYTES);
        writer.write_compat(&full).unwrap();
        let path = dir.path().join("hyprnux-droplet").join(COMPAT_FILE);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.len() <= WRITE_MAX_BYTES, "{}", text.len());
        let written = serde_json::from_str::<CompatReport>(&text).unwrap();
        let kept = written.droplets.len();
        assert!(kept > 0 && kept < 200, "{kept}");
        assert_eq!(written.droplets, full.droplets[..kept]);
        assert_eq!(written.checked_at, full.checked_at);
        let mut one_more = full.clone();
        one_more.droplets.truncate(kept + 1);
        assert!(size(&one_more) > WRITE_MAX_BYTES);
    }

    // The reader refuses a link, a folder, another owner, a file over
    // 64 KiB and text that is not the file; it says nothing for no file.
    #[test]
    fn test_read_refuses_what_is_not_the_file() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        writer.write(&sample()).unwrap();
        let folder = dir.path().join("hyprnux-droplet");
        let path = writer.path();

        let other_owner = OperationWriter::new(folder.clone(), uid + 1);
        assert!(other_owner.read().is_err());

        fs::remove_file(&path).unwrap();
        assert_eq!(writer.read().unwrap(), None);

        fs::write(folder.join("target.json"), b"{}").unwrap();
        std::os::unix::fs::symlink(folder.join("target.json"), &path).unwrap();
        assert!(writer.read().is_err(), "a link");
        fs::remove_file(&path).unwrap();

        fs::create_dir(&path).unwrap();
        assert!(matches!(
            writer.read(),
            Err(DropletError::EngineFileRefused { .. })
        ));
        fs::remove_dir(&path).unwrap();

        fs::write(&path, vec![b' '; READ_MAX_BYTES as usize + 1]).unwrap();
        assert!(matches!(
            writer.read(),
            Err(DropletError::EngineFileRefused { .. })
        ));

        fs::write(&path, b"not json").unwrap();
        assert!(matches!(
            writer.read(),
            Err(DropletError::JsonSerialization(_))
        ));
    }

    // `op finish` closes a file that still runs, for a process that is gone,
    // as failed, interrupted, with the time; a file that is closed, or no
    // file, is left untouched.
    #[test]
    fn test_close_if_running_closes_only_a_running_file() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        assert!(!writer.close_if_running().unwrap());
        assert!(!writer.path().exists());
        assert!(!dir.path().join("hyprnux-droplet").exists());

        let running = running_for(dead_pid());
        writer.write(&running).unwrap();
        assert!(writer.close_if_running().unwrap());
        let closed = writer.read().unwrap().unwrap();
        assert_eq!(closed.state, RunState::Failed);
        assert_eq!(closed.result, Some(Verdict::Interrupted));
        assert_eq!(closed.step, None);
        assert!(closed.finished_at.is_some());
        assert_eq!(closed.id, running.id);
        assert_eq!(closed.droplets, running.droplets);

        let before = fs::read(writer.path()).unwrap();
        assert!(!writer.close_if_running().unwrap());
        assert_eq!(fs::read(writer.path()).unwrap(), before);

        let mut done = running_for(dead_pid());
        done.finish(Verdict::Ok);
        writer.write(&done).unwrap();
        let before = fs::read(writer.path()).unwrap();
        assert!(!writer.close_if_running().unwrap());
        assert_eq!(fs::read(writer.path()).unwrap(), before);
    }

    // A file that says running for a process that is alive is a run that goes
    // on: `op finish` leaves it as it is.
    #[test]
    fn test_close_if_running_leaves_a_live_running_file() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        writer.write(&running_for(std::process::id())).unwrap();
        let before = fs::read(writer.path()).unwrap();
        assert!(!writer.close_if_running().unwrap());
        assert_eq!(fs::read(writer.path()).unwrap(), before);
        assert_eq!(writer.read().unwrap().unwrap().state, RunState::Running);
    }

    // A refusal never replaces the file of a live operation, whatever the
    // refusal says, and the file stays exactly as it was.
    #[test]
    fn test_write_unless_live_leaves_a_live_running_file() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        let live = running_for(std::process::id());
        writer.write(&live).unwrap();
        let before = fs::read(writer.path()).unwrap();
        assert!(!writer.write_unless_live(&refusal()).unwrap());
        assert_eq!(fs::read(writer.path()).unwrap(), before);
        assert_eq!(writer.read().unwrap(), Some(live));
        assert_eq!(
            names_in(&dir.path().join("hyprnux-droplet")),
            [".lock", "operation.json"]
        );
    }

    // A running file whose process is gone, a closed file, no file and a
    // file that is not the contract's are no live operation: the write is made.
    #[test]
    fn test_write_unless_live_writes_over_the_rest() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        let ended = refusal();
        // No folder, no file.
        assert!(writer.write_unless_live(&ended).unwrap());
        assert_eq!(writer.read().unwrap(), Some(ended.clone()));
        // A running file of a dead process.
        writer.write(&running_for(dead_pid())).unwrap();
        assert!(writer.write_unless_live(&ended).unwrap());
        assert_eq!(writer.read().unwrap(), Some(ended.clone()));
        // A closed file, even for a live process.
        let mut closed = running_for(std::process::id());
        closed.finish(Verdict::Ok);
        writer.write(&closed).unwrap();
        assert!(writer.write_unless_live(&ended).unwrap());
        assert_eq!(writer.read().unwrap(), Some(ended.clone()));
        // Text that is not the file.
        fs::write(writer.path(), b"not json").unwrap();
        assert!(writer.write_unless_live(&ended).unwrap());
        assert_eq!(writer.read().unwrap(), Some(ended));
        assert_eq!(
            names_in(&dir.path().join("hyprnux-droplet")),
            [".lock", "operation.json"]
        );
    }

    // A folder that is not clean, or a file over 4 KiB, is refused before
    // anything is read or written, as `write` does.
    #[test]
    fn test_write_unless_live_refuses_what_write_refuses() {
        let (dir, uid) = bench();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::set_permissions(&real, Permissions::from_mode(0o777)).unwrap();
        let writer = OperationWriter::new(real.clone(), uid);
        assert!(matches!(
            writer.write_unless_live(&refusal()),
            Err(DropletError::WriteRefused { .. })
        ));
        let writer = writer_in(&dir, uid);
        let mut big = refusal();
        big.droplets = (0..200).map(|n| format!("droplet-number-{n:04}")).collect();
        assert!(matches!(
            writer.write_unless_live(&big),
            Err(DropletError::WriteRefused { .. })
        ));
        assert!(!writer.path().exists());
        assert!(names_in(&real).is_empty());
    }

    // A process is alive when a signal 0 reaches it; a process that was
    // waited for, a pid of 0 and one over `i32::MAX` are not.
    #[test]
    fn test_pid_alive_tells_live_from_gone() {
        assert!(pid_alive(std::process::id()));
        assert!(!pid_alive(dead_pid()));
        assert!(!pid_alive(0));
        assert!(!pid_alive(i32::MAX as u32 + 1));
        assert!(!pid_alive(u32::MAX));
    }

    // The lock is exclusive: while a guard is held, another descriptor of the
    // lock file cannot lock it; once it drops, it can. The lock file is the
    // only name made in the folder.
    #[test]
    fn test_folder_lock_is_exclusive() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        let folder = dir.path().join("hyprnux-droplet");
        let guard = writer.lock_folder(true).unwrap().unwrap();
        let other = File::open(folder.join(LOCK_FILE)).unwrap();
        assert!(matches!(other.try_lock(), Err(TryLockError::WouldBlock)));
        drop(guard);
        assert!(other.try_lock().is_ok());
        assert_eq!(names_in(&folder), [".lock"]);
        // A missing folder is made for a write, and only then.
        let absent = OperationWriter::new(dir.path().join("absent"), uid);
        assert!(absent.lock_folder(false).unwrap().is_none());
        assert!(!dir.path().join("absent").exists());
        assert!(absent.lock_folder(true).unwrap().is_some());
    }

    // The lock file is a regular file of the owner, mode `0600` with one
    // link, and a write works with it; a lock file left with another mode
    // for its owner alone is set back to `0600`.
    #[test]
    fn test_lock_file_is_0600_owned_and_regular() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        let folder = dir.path().join("hyprnux-droplet");
        let lock = folder.join(LOCK_FILE);
        assert_eq!(LOCK_FILE, ".lock");
        writer.write(&sample()).unwrap();
        let meta = fs::symlink_metadata(&lock).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.mode() & 0o7777, 0o600);
        assert_eq!(meta.uid(), uid);
        assert_eq!(meta.nlink(), 1);
        assert_eq!(writer.read().unwrap(), Some(sample()));
        fs::set_permissions(&lock, Permissions::from_mode(0o700)).unwrap();
        // One value, written then read back: refusal() stamps the time it
        // ends, so two calls can fall on each side of a second.
        let refused = refusal();
        writer.write(&refused).unwrap();
        assert_eq!(fs::metadata(&lock).unwrap().mode() & 0o7777, 0o600);
        assert_eq!(writer.read().unwrap(), Some(refused));
    }

    // A descriptor of the folder locked by an outsider blocks nothing: the
    // lock is on the lock file, so every way of writing goes on at once.
    #[test]
    fn test_a_lock_on_the_folder_does_not_block_a_write() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        let folder = dir.path().join("hyprnux-droplet");
        writer.write(&running_for(dead_pid())).unwrap();
        let outsider = File::open(&folder).unwrap();
        outsider.lock().unwrap();
        let started = Instant::now();
        writer.write(&refusal()).unwrap();
        assert!(writer.write_unless_live(&refusal()).unwrap());
        writer.write_compat(&compat_sample(1)).unwrap();
        writer.write(&running_for(dead_pid())).unwrap();
        assert!(writer.close_if_running().unwrap());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(
            writer.read().unwrap().unwrap().result,
            Some(Verdict::Interrupted)
        );
    }

    // A lock file that is a link (dangling or not), that has a permission
    // bit for group or others, or that has another link is refused with its
    // reason, and nothing is written, by each way of writing.
    #[test]
    fn test_a_bad_lock_file_refuses_the_write() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        let folder = dir.path().join("hyprnux-droplet");
        let lock = folder.join(LOCK_FILE);
        let elsewhere = dir.path().join("elsewhere");
        writer.write(&sample()).unwrap();
        let before = fs::read(writer.path()).unwrap();
        let expect = |why: &str| {
            for name in WAYS {
                match way(&writer, name) {
                    Err(DropletError::WriteRefused { reason, .. }) => {
                        assert!(reason.contains(why), "{name}, {why}: {reason}")
                    }
                    other => panic!("{name}: expected a refusal ({why}), got {other:?}"),
                }
            }
            assert_eq!(fs::read(writer.path()).unwrap(), before);
            let mut names = names_in(&folder);
            names.retain(|name| name != LOCK_FILE);
            assert_eq!(names, ["operation.json"], "{why}");
        };

        for mode in [0o640, 0o604, 0o644, 0o660, 0o666, 0o4600] {
            fs::set_permissions(&lock, Permissions::from_mode(mode)).unwrap();
            expect("group and others must have no access");
        }
        fs::remove_file(&lock).unwrap();

        symlink(&elsewhere, &lock).unwrap();
        expect("it is a link");
        fs::write(&elsewhere, b"").unwrap();
        fs::set_permissions(&elsewhere, Permissions::from_mode(0o600)).unwrap();
        expect("it is a link");
        fs::remove_file(&lock).unwrap();

        fs::hard_link(&elsewhere, &lock).unwrap();
        expect("2 links, not 1");
        fs::remove_file(&lock).unwrap();

        fs::create_dir(&lock).unwrap();
        let folder_refused = writer.write(&refusal());
        assert!(folder_refused.is_err());
        assert_eq!(fs::read(writer.path()).unwrap(), before);
        fs::remove_dir(&lock).unwrap();

        writer.write(&refusal()).unwrap();
    }

    // While another descriptor holds the lock file's lock, a write fails
    // with a plain error once its bound has passed, in well under a second
    // for a bound of 100 ms, and writes nothing, by each way of writing.
    #[test]
    fn test_a_held_lock_file_skips_the_write_after_the_bound() {
        let (dir, uid) = bench();
        let bound = Duration::from_millis(100);
        let writer = writer_in(&dir, uid).with_lock_wait(bound);
        let folder = dir.path().join("hyprnux-droplet");
        writer.write(&running_for(dead_pid())).unwrap();
        let before = fs::read(writer.path()).unwrap();
        let holder = File::open(folder.join(LOCK_FILE)).unwrap();
        holder.lock().unwrap();

        for name in WAYS {
            let started = Instant::now();
            let result = way(&writer, name);
            let waited = started.elapsed();
            match result {
                Err(DropletError::WriteRefused { path, reason }) => {
                    assert!(path.ends_with(LOCK_FILE), "{name}: {path}");
                    assert!(reason.contains("the write is skipped"), "{name}: {reason}");
                }
                other => panic!("{name}: expected a refusal, got {other:?}"),
            }
            assert!(waited >= bound, "{name}: {waited:?}");
            assert!(waited < Duration::from_secs(1), "{name}: {waited:?}");
        }
        assert_eq!(fs::read(writer.path()).unwrap(), before);
        assert_eq!(names_in(&folder), [".lock", "operation.json"]);

        drop(holder);
        assert!(writer.close_if_running().unwrap());
        assert_eq!(
            writer.read().unwrap().unwrap().result,
            Some(Verdict::Interrupted)
        );
    }

    // The default bound is two seconds, tried again every 20 ms.
    #[test]
    fn test_the_default_bound_is_two_seconds() {
        assert_eq!(LOCK_WAIT, Duration::from_secs(2));
        assert_eq!(LOCK_RETRY, Duration::from_millis(20));
        let writer = OperationWriter::system();
        assert_eq!(writer.lock_wait, LOCK_WAIT);
    }

    // The lock file is never left locked by a write: after each way of
    // writing, and after one that was skipped, another descriptor takes the
    // lock at once.
    #[test]
    fn test_writes_release_the_folder_lock() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        let lock = dir.path().join("hyprnux-droplet").join(LOCK_FILE);
        let free = |lock: &Path| File::open(lock).unwrap().try_lock().is_ok();
        writer.write(&running_for(dead_pid())).unwrap();
        assert!(free(&lock));
        assert!(writer.write_unless_live(&refusal()).unwrap());
        assert!(free(&lock));
        writer.write(&running_for(dead_pid())).unwrap();
        assert!(writer.close_if_running().unwrap());
        assert!(free(&lock));
        assert!(!writer.close_if_running().unwrap());
        assert!(free(&lock));
        writer.write_compat(&compat_sample(1)).unwrap();
        assert!(free(&lock));
        let slow = writer.clone().with_lock_wait(Duration::ZERO);
        let holder = File::open(&lock).unwrap();
        holder.lock().unwrap();
        assert!(slow.write(&refusal()).is_err());
        drop(holder);
        assert!(free(&lock));
    }

    // No write skips the lock, and the file is replaced in one place only:
    // the one call that moves a file is in the function that asks for the
    // folder's guard, no other call moves a file or writes one in a single
    // call, and each way of writing takes the lock before it stores.
    #[test]
    fn test_the_file_is_replaced_only_under_the_folder_lock() {
        let source = include_str!("operation.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        assert_eq!(code.matches("fs::rename(").count(), 1);
        assert_eq!(code.matches("rename(").count(), 1);
        assert_eq!(code.matches("fs::write(").count(), 0);
        let at = code.find("fs::rename(").unwrap();
        let start = code[..at].rfind("\n    fn ").unwrap();
        let signature = &code[start..start + code[start..].find('{').unwrap()];
        assert!(signature.contains("&FolderLock"), "{signature}");
        assert_eq!(code.matches(".store(").count(), 6);
        assert_eq!(code.matches("lock_folder(").count(), 3);
        for name in [
            "write",
            "write_unless_live",
            "write_compat",
            "write_catalog_status",
            "write_inventory",
            "close_if_running",
        ] {
            let start = code.find(&format!("pub fn {name}(")).unwrap();
            let body = &code[start..start + code[start..].find("\n    }\n").unwrap()];
            let lock = body.find("self.lock_").unwrap_or_else(|| panic!("{name}"));
            assert!(lock < body.find("self.store(").unwrap(), "{name}");
        }
    }

    // The reason is French only when the LANG= line starts with `fr`, with
    // or without quotes; any other case, a missing file included, is English.
    #[test]
    fn test_inhibit_reason_follows_the_language() {
        assert_eq!(REASON_FR, "Modification des droplets en cours");
        assert_eq!(REASON_EN, "Changing hardware droplets");
        let (dir, _) = bench();
        let at = |text: &str| {
            let path = dir.path().join("locale.conf");
            fs::write(&path, text).unwrap();
            inhibit_reason(&path)
        };
        assert_eq!(at("LANG=fr_FR.UTF-8\n"), REASON_FR);
        assert_eq!(at("LANG=\"fr_CA.UTF-8\"\n"), REASON_FR);
        assert_eq!(at("LC_TIME=en_GB\nLANG='fr_BE'\n"), REASON_FR);
        assert_eq!(at("  LANG=fr_FR.UTF-8  \n"), REASON_FR);
        assert_eq!(at("LANG=en_US.UTF-8\n"), REASON_EN);
        assert_eq!(at("LANG=en_US.UTF-8\nLANG=fr_FR.UTF-8\n"), REASON_FR);
        assert_eq!(at("LANG=fr_FR.UTF-8\nLANG=en_US.UTF-8\n"), REASON_EN);
        assert_eq!(at("LANG=C\n"), REASON_EN);
        assert_eq!(at("LC_MESSAGES=fr_FR.UTF-8\n"), REASON_EN);
        assert_eq!(at("#LANG=fr_FR.UTF-8\n"), REASON_EN);
        assert_eq!(at(""), REASON_EN);
        assert_eq!(inhibit_reason(&dir.path().join("absent")), REASON_EN);
        // Only 4 KiB are read: a LANG line after them is not seen.
        let late = format!("{}\nLANG=fr_FR\n", "#".repeat(5000));
        assert_eq!(at(&late), REASON_EN);
    }

    // The inhibitor's command line is exactly the contract's: the program by
    // its path, these arguments, a cleared environment with two variables.
    #[test]
    fn test_inhibitor_command_line_is_fixed() {
        assert_eq!(SYSTEMD_INHIBIT, "/usr/bin/systemd-inhibit");
        assert_eq!(CAT, "/usr/bin/cat");
        let command = inhibitor_command(REASON_EN);
        assert_eq!(command.get_program(), SYSTEMD_INHIBIT);
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(
            args,
            [
                "--what=shutdown",
                "--mode=block",
                "--who=hyprnux-droplet",
                "--why=Changing hardware droplets",
                "/usr/bin/cat"
            ]
        );
        let mut envs: Vec<_> = command
            .get_envs()
            .map(|(key, value)| (key.to_str().unwrap(), value.and_then(|v| v.to_str())))
            .collect();
        envs.sort();
        assert_eq!(envs, [("LC_ALL", Some("C")), ("PATH", Some("/usr/bin"))]);
    }

    // The guard keeps the program running while it lives, ends it when
    // dropped (the pipe closes, the program stops, it is waited for).
    #[test]
    fn test_inhibitor_ends_its_child_when_dropped() {
        let mut command = Command::new(CAT);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let held = Inhibitor::hold(command).unwrap();
        let proc = format!("/proc/{}", held.child.id());
        assert!(Path::new(&proc).exists());
        drop(held);
        assert!(!Path::new(&proc).exists(), "the child was not waited for");
    }

    // A child that ended with success says nothing; one that failed, or that
    // could not be waited for, gets a line for stderr that says so.
    #[test]
    fn test_inhibitor_says_how_a_failed_child_ended() {
        let status = |program: &str| Command::new(program).status().unwrap();
        assert_eq!(ended_note(Ok(status("/usr/bin/true"))), None);
        let bad = ended_note(Ok(status("/usr/bin/false"))).unwrap();
        assert!(bad.starts_with("! the shutdown inhibitor ended: "), "{bad}");
        assert!(bad.contains("exit status: 1"), "{bad}");
        let lost = ended_note(Err(io::Error::other("no child"))).unwrap();
        assert!(lost.contains("could not be waited for: no child"), "{lost}");
    }

    // The inhibitor's standard error is inherited, so that the unit's journal
    // keeps what it says; its standard output is dropped.
    #[test]
    fn test_inhibitor_command_keeps_stderr_and_drops_stdout() {
        let source = include_str!("operation.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        let start = code.find("pub fn inhibitor_command(").unwrap();
        let body = &code[start..start + code[start..].find("\n}\n").unwrap()];
        assert!(body.contains(".stdout(Stdio::null())"));
        assert!(body.contains(".stderr(Stdio::inherit())"));
        assert!(!body.contains(".stderr(Stdio::null())"));
    }

    // An inhibitor that cannot start is an error for the caller to report.
    #[test]
    fn test_inhibitor_that_cannot_start_is_an_error() {
        let command = Command::new("/nonexistent/inhibitor");
        assert!(Inhibitor::hold(command).is_err());
    }

    fn pacman_noted(status: &str) -> DropletError {
        DropletError::PacmanFailed {
            action: "-S",
            status: status.to_string(),
            outcome: "added packages are removed, nothing is applied".to_string(),
        }
    }

    // The words a stopped pacman step says are still the ones read here.
    #[test]
    fn test_interruption_text_is_the_one_packages_writes() {
        let source = include_str!("packages.rs");
        assert!(
            source.contains(&format!("{{ended}}; signal {{signal}}{NOTED_MARK}\"")),
            "packages.rs no longer says `{NOTED_MARK}`"
        );
    }

    // A run is an interruption when pacman's status says a signal was noted,
    // whether it surfaces bare, rolled back, with the packages kept or as the
    // text of an incomplete undo; no other failure is one.
    #[test]
    fn test_is_interruption_reads_the_noted_signal() {
        let noted = "exit 1; signal 2 noted while it ran";
        assert!(is_interruption(&pacman_noted(noted)));
        assert!(!is_interruption(&pacman_noted("exit 1")));
        let left = DropletError::PackagesLeft {
            status: noted.to_string(),
            removal: "exit 1".to_string(),
            kept: Vec::new(),
        };
        assert!(is_interruption(&left));
        let rolled = DropletError::RolledBack {
            cause: Box::new(pacman_noted(noted)),
            outcome: "rolled back".to_string(),
            partial: true,
        };
        assert!(is_interruption(&rolled));
        let kept = DropletError::PackagesKept {
            droplet: "x".to_string(),
            cause: Box::new(pacman_noted(noted)),
            kept: "pkg".to_string(),
        };
        assert!(is_interruption(&kept));
        let undo = |left: &str| DropletError::UndoIncomplete {
            reverted: 1,
            total: 2,
            left: left.to_string(),
        };
        assert!(is_interruption(&undo(&kept.to_string())));
        assert!(!is_interruption(&undo("droplet 'x' stays applied")));
        assert!(!is_interruption(&DropletError::LockBusy));
        assert!(!is_interruption(&DropletError::InstallRefused("x".into())));
        let name = DropletName::new("x".to_string()).unwrap();
        assert!(!is_interruption(&DropletError::DropletNotFound(
            name.to_string()
        )));
    }
}

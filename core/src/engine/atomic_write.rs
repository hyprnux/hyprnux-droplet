//! The one way the engine creates and removes files under `/`.
//!
//! Every folder on the way is opened from the root one part at a time,
//! `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, and must belong to the owner of
//! the policy (root in production) with no write bit for group or others.
//! Each later step names its file relative to a folder already open, as
//! `/proc/self/fd/<fd>/<name>`: the kernel resolves that from the open
//! descriptor, so a folder swapped for a link after its check is never
//! followed. This is the `openat` chain, written without `unsafe`.
//!
//! A new file is born in the staging folder, `O_CREAT | O_EXCL |
//! O_NOFOLLOW`, filled through its descriptor, owned, moded and synced
//! there, then renamed into place with `RENAME_NOREPLACE` (through
//! `tempfile`, already a dependency): an existing target is refused, never
//! replaced. A removed file is first moved into the staging folder,
//! then compared by `(st_dev, st_ino)` with the descriptor that was hashed;
//! a mismatch is put back.
//!
//! The root and the owner are set by this library only: no command-line
//! option or environment variable reaches them.

use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{fchown, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::core::types::{CreatableDir, FileMode};
use crate::core::yaml_bounds::expands_past;
use crate::error::DropletError;

/// Where new files are born and removed files pass. Created by
/// the engine in `0700` if missing; any other state is refused.
pub const STAGING_DIR: &str = "/etc/hyprnux/droplets/staging";
const STAGING_MODE: u32 = 0o700;

/// Mode of a file between its creation and its `fchmod`.
const STAGED_FILE_MODE: u32 = 0o600;
/// Mode of a folder between its creation and its `fchmod`, then
/// `DIR_MODE`.
const NEW_DIR_MODE: u32 = 0o700;
const DIR_MODE: u32 = 0o755;
/// Largest file the remover reads to prove its hash (the journal's bound);
/// a larger one is not a file the engine wrote.
const MAX_PROOF_BYTES: u64 = 1024 * 1024;
const MAX_PATH_LEN: usize = 4096;
const MAX_PART_LEN: usize = 255;
/// Random bytes in a staged name, written in hex.
const NAME_RANDOM_BYTES: usize = 16;
const NEW_PREFIX: &str = ".hx-";
const DEL_PREFIX: &str = ".hx-del-";

/// Who must own every folder on the way and every file written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerPolicy {
    owner_uid: u32,
}

impl OwnerPolicy {
    /// Production: everything belongs to root.
    pub const fn root() -> Self {
        Self { owner_uid: 0 }
    }

    /// Tests only: the user running them.
    #[cfg(test)]
    pub(crate) const fn with_uid(owner_uid: u32) -> Self {
        Self { owner_uid }
    }

    pub const fn owner_uid(&self) -> u32 {
        self.owner_uid
    }

    /// Group given to written files: root's under root, kept otherwise.
    fn owner_gid(&self) -> Option<u32> {
        (self.owner_uid == 0).then_some(0)
    }
}

/// What a created file was: its removal checks all of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileProof {
    /// sha256 of the bytes written, lower-case hex.
    pub sha256: String,
    pub mode: FileMode,
    pub uid: u32,
    pub gid: u32,
}

/// Outcome of removing a written file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileRemoval {
    /// Moved out, proved to be the hashed inode, then deleted.
    Removed,
    /// Nothing at the target.
    Missing,
    /// Not the written file (type, links, owner, mode, size or hash):
    /// left untouched.
    Changed(String),
    /// Swapped between the hash and the move: put back in place.
    Replaced,
    /// Swapped, and its place was taken again: left in the staging folder
    /// under this name.
    LeftInStaging(String),
}

/// Outcome of making sure an allowed folder exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirCreation {
    /// Created by this call, `0755`, owned by the policy's owner.
    Created,
    /// Already there and safe: used as it is, never changed.
    Existing,
}

/// Outcome of removing a created folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirRemoval {
    Removed,
    Missing,
    /// Something else lives in it: kept.
    NotEmpty,
    /// Not a folder of the owner (a link, a file, another owner): kept.
    Changed(String),
}

/// What a look at a path found, nothing written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Look {
    /// Nothing at the path.
    Missing,
    /// A regular file and its bytes.
    File(Vec<u8>),
    /// Anything else, never opened, or a file larger than the bound.
    Other(String),
}

/// Failure points for tests; absent from the engine.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Hooks {
    pub(crate) before_rename: Option<Box<dyn Fn()>>,
    pub(crate) fail_before_rename: bool,
    pub(crate) after_hash: Option<Box<dyn Fn()>>,
    /// The run stops dead (a panic, nothing after it runs) at this
    /// checkpoint, counted from 1.
    pub(crate) cut_at: Option<usize>,
    pub(crate) checkpoints: std::cell::Cell<usize>,
}

/// What a run writes in its journal before each step, so that a cut can be
/// undone with proof. The writer calls it; the journal of
/// the run answers. [`NoIntent`] writes nothing.
pub trait Intent {
    /// `dir` is missing and is about to be created.
    fn before_mkdir(&mut self, dir: &CreatableDir) -> Result<(), DropletError>;
    /// `dir`, announced by [`Intent::before_mkdir`], was there after all:
    /// it is not the run's.
    fn mkdir_found_existing(&mut self, dir: &CreatableDir) -> Result<(), DropletError>;
    /// The file for `target` is staged as `staged` in the staging folder,
    /// owned, moded and synced, and `proof` is what it is: it is about to
    /// be renamed into place.
    fn before_rename(
        &mut self,
        target: &str,
        staged: &str,
        proof: &FileProof,
    ) -> Result<(), DropletError>;
    /// A step announced above is done.
    fn done(&mut self) {}
}

/// No journal: plain creation (tests, and the patcher's own entry).
pub struct NoIntent;

impl Intent for NoIntent {
    fn before_mkdir(&mut self, _dir: &CreatableDir) -> Result<(), DropletError> {
        Ok(())
    }

    fn mkdir_found_existing(&mut self, _dir: &CreatableDir) -> Result<(), DropletError> {
        Ok(())
    }

    fn before_rename(&mut self, _: &str, _: &str, _: &FileProof) -> Result<(), DropletError> {
        Ok(())
    }
}

/// Creates and removes files under one root for one owner.
pub struct Writer {
    root: PathBuf,
    policy: OwnerPolicy,
    #[cfg(test)]
    pub(crate) hooks: Hooks,
}

impl Writer {
    /// The engine's writer: root `/`, everything owned by root.
    pub fn system() -> Self {
        Self {
            root: PathBuf::from("/"),
            policy: OwnerPolicy::root(),
            #[cfg(test)]
            hooks: Hooks::default(),
        }
    }

    /// Tests only: another root and owner.
    #[cfg(test)]
    pub(crate) fn with_root(root: &Path, policy: OwnerPolicy) -> Self {
        Self {
            root: root.to_path_buf(),
            policy,
            hooks: Hooks::default(),
        }
    }

    /// The root this writer works under.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// A test cut stops the run dead here; nothing in the engine.
    pub(crate) fn checkpoint(&self) {
        #[cfg(test)]
        {
            let count = self.hooks.checkpoints.get() + 1;
            self.hooks.checkpoints.set(count);
            if self.hooks.cut_at == Some(count) {
                panic!("cut injected by a test at checkpoint {count}");
            }
        }
    }

    /// Creates `target` (an absolute system path) holding `contents`, in
    /// `mode`, owned by the policy's owner. Its folder must already exist
    /// and pass the checks; it is never created. An existing target of any
    /// kind is refused before anything is written.
    pub fn create(
        &self,
        target: &str,
        contents: &[u8],
        mode: FileMode,
    ) -> Result<FileProof, DropletError> {
        self.create_with(target, contents, mode, &mut NoIntent)
    }

    /// [`Writer::create`], telling `intent` the staged name and the proof
    /// before the rename, and when the file is in place.
    pub fn create_with(
        &self,
        target: &str,
        contents: &[u8],
        mode: FileMode,
        intent: &mut dyn Intent,
    ) -> Result<FileProof, DropletError> {
        let (parts, name) = split_path(target)?;
        let dir = self.open_dirs(target, &parts)?;
        let place = at(&dir, name);
        match fs::symlink_metadata(&place) {
            Ok(_) => return Err(DropletError::TargetExists(target.to_string())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(failed(target, "checking the target", e)),
        }

        let staging = self.open_staging()?;
        same_device(target, &dir, &staging)?;
        let staged_name = random_name(NEW_PREFIX).map_err(|e| failed(target, "naming", e))?;
        let staged = Staged {
            place: at(&staging, &staged_name),
        };
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(STAGED_FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&staged.place)
            .map_err(|e| failed(target, "creating the staged file", e))?;
        file.write_all(contents)
            .map_err(|e| failed(target, "filling the staged file", e))?;
        fchown(
            &file,
            Some(self.policy.owner_uid()),
            self.policy.owner_gid(),
        )
        .map_err(|e| failed(target, "setting the owner", e))?;
        file.set_permissions(Permissions::from_mode(mode.as_u32()))
            .map_err(|e| failed(target, "setting the mode", e))?;
        file.sync_all()
            .map_err(|e| failed(target, "syncing the staged file", e))?;
        let meta = file
            .metadata()
            .map_err(|e| failed(target, "reading the staged file", e))?;
        if meta.uid() != self.policy.owner_uid() || meta.mode() & 0o7777 != mode.as_u32() {
            return Err(refuse(
                target,
                format!(
                    "the staged file is uid {} mode {:04o} after fchown and fchmod",
                    meta.uid(),
                    meta.mode() & 0o7777
                ),
            ));
        }
        // Closed while still staged: a watcher of the target folder sees
        // the rename only, never a close.
        drop(file);
        let proof = FileProof {
            sha256: sha256_hex(contents),
            mode,
            uid: meta.uid(),
            gid: meta.gid(),
        };
        intent.before_rename(target, &staged_name, &proof)?;

        #[cfg(test)]
        {
            if let Some(hook) = &self.hooks.before_rename {
                hook();
            }
            if self.hooks.fail_before_rename {
                return Err(failed(
                    target,
                    "renaming into place",
                    io::Error::other("failure injected by a test"),
                ));
            }
        }

        rename_noreplace(&staged.place, &place).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                DropletError::TargetExists(target.to_string())
            } else {
                failed(target, "renaming into place", e)
            }
        })?;
        // Dropping `staged` unlinks the staged name if the rename fell back
        // to link and could not unlink it; after a real rename it is gone.
        drop(staged);
        dir.sync_all()
            .map_err(|e| failed(target, "syncing the target folder", e))?;
        intent.done();

        Ok(proof)
    }

    /// Removes `target` if it is still exactly the file `proof` describes:
    /// moved into the staging folder, compared with the hashed descriptor,
    /// then deleted. A file that changed is kept; one swapped during
    /// the removal is put back. Never rewrites a file.
    pub fn remove_file(
        &self,
        target: &str,
        proof: &FileProof,
    ) -> Result<FileRemoval, DropletError> {
        let (parts, name) = split_path(target)?;
        // A missing folder on the way: the file is gone too (a resume
        // after its folders were removed finds it so).
        let Some(dir) = self.open_dirs_found(target, &parts)? else {
            return Ok(FileRemoval::Missing);
        };
        let place = at(&dir, name);
        let seen = match fs::symlink_metadata(&place) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(FileRemoval::Missing),
            Err(e) => return Err(failed(target, "checking the target", e)),
        };
        if !seen.file_type().is_file() {
            return Ok(FileRemoval::Changed(format!(
                "it is a {}, not a regular file",
                kind(&seen)
            )));
        }
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&place)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(FileRemoval::Missing),
            Err(e) => return Err(failed(target, "opening the target", e)),
        };
        let meta = file
            .metadata()
            .map_err(|e| failed(target, "reading the target", e))?;
        if (meta.dev(), meta.ino()) != (seen.dev(), seen.ino()) {
            return Ok(FileRemoval::Changed(
                "it was swapped while being opened".to_string(),
            ));
        }
        if let Some(reason) = self.differs(&meta, proof) {
            return Ok(FileRemoval::Changed(reason));
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_PROOF_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| failed(target, "reading the target", e))?;
        if bytes.len() as u64 > MAX_PROOF_BYTES {
            return Ok(FileRemoval::Changed(format!(
                "it is larger than {MAX_PROOF_BYTES} bytes"
            )));
        }
        if sha256_hex(&bytes) != proof.sha256 {
            return Ok(FileRemoval::Changed(
                "its sha256 differs from the one written".to_string(),
            ));
        }

        #[cfg(test)]
        if let Some(hook) = &self.hooks.after_hash {
            hook();
        }

        let staging = self.open_staging()?;
        same_device(target, &dir, &staging)?;
        let parked_name = random_name(DEL_PREFIX).map_err(|e| failed(target, "naming", e))?;
        let parked = at(&staging, &parked_name);
        match rename_noreplace(&place, &parked) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(FileRemoval::Missing),
            Err(e) => return Err(failed(target, "moving into the staging folder", e)),
        }
        let moved = fs::symlink_metadata(&parked)
            .map_err(|e| failed(target, "checking the moved file", e))?;
        if (moved.dev(), moved.ino()) != (meta.dev(), meta.ino()) {
            let outcome = match rename_noreplace(&parked, &place) {
                Ok(()) => FileRemoval::Replaced,
                Err(_) => FileRemoval::LeftInStaging(parked_name),
            };
            dir.sync_all()
                .map_err(|e| failed(target, "syncing the target folder", e))?;
            return Ok(outcome);
        }
        match fs::symlink_metadata(&place) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => {
                return Err(refuse(
                    target,
                    "it is still in its folder after the move".to_string(),
                ))
            }
        }
        fs::remove_file(&parked).map_err(|e| failed(target, "deleting the moved file", e))?;
        dir.sync_all()
            .map_err(|e| failed(target, "syncing the target folder", e))?;
        staging
            .sync_all()
            .map_err(|e| failed(target, "syncing the staging folder", e))?;
        Ok(FileRemoval::Removed)
    }

    /// Makes sure the folder `dir`, one of the allowed folders, exists. Its parents are
    /// opened and checked like every folder on the way; a missing `dir` is
    /// created `0700`, owned, then moded `0755` (the umask has no effect).
    /// One already there must pass the same checks, and is never changed:
    /// a link, a file, another owner or a write bit for group or others is
    /// refused.
    pub fn ensure_dir(&self, dir: &CreatableDir) -> Result<DirCreation, DropletError> {
        self.ensure_dir_with(dir, &mut NoIntent)
    }

    /// [`Writer::ensure_dir`], telling `intent` before a missing folder is
    /// created, and if it turned out to be there after all.
    pub fn ensure_dir_with(
        &self,
        dir: &CreatableDir,
        intent: &mut dyn Intent,
    ) -> Result<DirCreation, DropletError> {
        let path = dir.as_str();
        let (parts, name) = split_path(path)?;
        let parent = self.open_dirs(path, &parts)?;
        let place = at(&parent, name);
        let absent = matches!(
            fs::symlink_metadata(&place),
            Err(e) if e.kind() == io::ErrorKind::NotFound
        );
        if absent {
            intent.before_mkdir(dir)?;
        }
        let outcome = match DirBuilder::new().mode(NEW_DIR_MODE).create(&place) {
            Ok(()) => DirCreation::Created,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => DirCreation::Existing,
            Err(e) => return Err(failed(path, "creating the folder", e)),
        };
        if absent && outcome == DirCreation::Existing {
            intent.mkdir_found_existing(dir)?;
        }
        let opened = open_dir(&place).map_err(|e| {
            refuse(
                path,
                format!("it cannot be opened as a folder without following links: {e}"),
            )
        })?;
        if outcome == DirCreation::Created {
            fchown(
                &opened,
                Some(self.policy.owner_uid()),
                self.policy.owner_gid(),
            )
            .map_err(|e| failed(path, "setting the folder owner", e))?;
            opened
                .set_permissions(Permissions::from_mode(DIR_MODE))
                .map_err(|e| failed(path, "setting the folder mode", e))?;
            let meta = opened
                .metadata()
                .map_err(|e| failed(path, "reading the created folder", e))?;
            if meta.mode() & 0o7777 != DIR_MODE {
                return Err(refuse(
                    path,
                    format!(
                        "the created folder is {:04o} after fchmod",
                        meta.mode() & 0o7777
                    ),
                ));
            }
        }
        self.check_dir(path, &opened, path)?;
        if outcome == DirCreation::Created {
            parent
                .sync_all()
                .map_err(|e| failed(path, "syncing the parent folder", e))?;
            intent.done();
        }
        Ok(outcome)
    }

    /// Takes the run lock: `flock(LOCK_EX | LOCK_NB)` on the staging folder,
    /// no lock file. It is opened like by every write
    /// (`open_staging`): every folder on the way checked, opened
    /// `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` (pacman and its hooks never
    /// inherit it), created in `0700` if missing, and it must be a
    /// folder of the owner in `0700` exactly. Only root opens it, so no
    /// other account can hold the lock. A link, a file or another mode is
    /// refused, never repaired. Held elsewhere: refused at once, nothing
    /// done.
    pub fn lock(&self) -> Result<crate::engine::lock::RunLock, DropletError> {
        let staging = self.open_staging()?;
        crate::engine::lock::RunLock::hold(staging, &self.root)
    }

    /// Reads `file` under this writer's root, for its owner only (see
    /// [`read_engine_file`]).
    pub fn read(&self, file: EngineFile) -> Result<Option<Vec<u8>>, DropletError> {
        read_engine_file(&self.root, &[self.policy.owner_uid()], file)
    }

    /// Deletes `file`, one of the engine's own files, then syncs its
    /// folder (the journal, once the state is written). It must be what
    /// the engine writes (see [`check_engine_meta`]); anything else is
    /// refused and left. Missing: `false`.
    pub fn discard(&self, file: EngineFile) -> Result<bool, DropletError> {
        let target = file.path();
        let (parts, name) = split_path(target)?;
        let dir = self.open_dirs(target, &parts)?;
        let place = at(&dir, name);
        match fs::symlink_metadata(&place) {
            Ok(meta) => check_engine_meta(file, &meta, &[self.policy.owner_uid()])?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(failed(target, "checking the file", e)),
        }
        fs::remove_file(&place).map_err(|e| failed(target, "deleting the file", e))?;
        dir.sync_all()
            .map_err(|e| failed(target, "syncing its folder", e))?;
        Ok(true)
    }

    /// The names in the staging folder, sorted; nothing is opened but the
    /// folder (a resume lists what it leaves there).
    pub fn staging_names(&self) -> Result<Vec<String>, DropletError> {
        let staging = self.open_staging()?;
        let entries = fs::read_dir(at(&staging, "."))
            .map_err(|e| failed(STAGING_DIR, "listing the staging folder", e))?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| failed(STAGING_DIR, "listing the staging folder", e))?;
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        Ok(names)
    }

    /// Checks the staging folder, creating it if it is missing, so a
    /// refused one stops a caller before it writes anything.
    pub fn check_staging(&self) -> Result<(), DropletError> {
        self.open_staging().map(drop)
    }

    /// Removes the folder `path` if it is an empty folder of the owner;
    /// anything in it keeps it. Never follows a link.
    pub fn remove_dir(&self, path: &str) -> Result<DirRemoval, DropletError> {
        let (parts, name) = split_path(path)?;
        let Some(parent) = self.open_dirs_found(path, &parts)? else {
            return Ok(DirRemoval::Missing);
        };
        let place = at(&parent, name);
        let meta = match fs::symlink_metadata(&place) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(DirRemoval::Missing),
            Err(e) => return Err(failed(path, "checking the folder", e)),
        };
        if !meta.is_dir() {
            return Ok(DirRemoval::Changed(format!(
                "it is a {}, not a folder",
                kind(&meta)
            )));
        }
        if meta.uid() != self.policy.owner_uid() {
            return Ok(DirRemoval::Changed(format!(
                "it belongs to uid {}",
                meta.uid()
            )));
        }
        match fs::remove_dir(&place) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(DirRemoval::Missing),
            Err(e)
                if e.kind() == io::ErrorKind::DirectoryNotEmpty
                    || e.raw_os_error() == Some(libc::EEXIST) =>
            {
                return Ok(DirRemoval::NotEmpty)
            }
            Err(e) => return Err(failed(path, "removing the folder", e)),
        }
        parent
            .sync_all()
            .map_err(|e| failed(path, "syncing the parent folder", e))?;
        Ok(DirRemoval::Removed)
    }

    /// Whether anything is at `path`, links not followed. The
    /// folders on the way are checked like for a write; nothing is
    /// created, changed or removed, and only those folders are opened.
    pub fn exists(&self, path: &str) -> Result<bool, DropletError> {
        let (parts, name) = split_path(path)?;
        let dir = self.open_dirs(path, &parts)?;
        match fs::symlink_metadata(at(&dir, name)) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(failed(path, "checking the path", e)),
        }
    }

    /// Reads `path` if it is a regular file, nothing written.
    /// The folders on the way are checked like for a write, and nothing is
    /// followed. Anything but a regular file is never opened; a regular
    /// file is opened read-only and non-blocking, proved to be the file
    /// looked at, and read up to [`MAX_PROOF_BYTES`].
    pub fn look(&self, path: &str) -> Result<Look, DropletError> {
        let (parts, name) = split_path(path)?;
        let dir = self.open_dirs(path, &parts)?;
        let place = at(&dir, name);
        let seen = match fs::symlink_metadata(&place) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Look::Missing),
            Err(e) => return Err(failed(path, "checking the path", e)),
        };
        if !seen.file_type().is_file() {
            return Ok(Look::Other(format!("a {}", kind(&seen))));
        }
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&place)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Look::Missing),
            Err(e) => return Err(failed(path, "opening the file", e)),
        };
        let meta = file
            .metadata()
            .map_err(|e| failed(path, "reading the file", e))?;
        if (meta.dev(), meta.ino()) != (seen.dev(), seen.ino()) {
            return Ok(Look::Other("a file swapped while being opened".to_string()));
        }
        let mut bytes = Vec::new();
        (&file)
            .take(MAX_PROOF_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| failed(path, "reading the file", e))?;
        if bytes.len() as u64 > MAX_PROOF_BYTES {
            return Ok(Look::Other(format!(
                "a file larger than {MAX_PROOF_BYTES} bytes"
            )));
        }
        Ok(Look::File(bytes))
    }

    /// Opens the root, then each of `parts` below it, checking every one.
    fn open_dirs(&self, shown: &str, parts: &[&str]) -> Result<File, DropletError> {
        self.walk_dirs(shown, parts, false)?
            .ok_or_else(|| refuse(shown, "a folder on the way is missing".to_string()))
    }

    /// Like [`Writer::open_dirs`], but a missing folder on the way is
    /// `None`: nothing can be below it (a removal finds nothing). A link
    /// or any other failure is refused as ever.
    fn open_dirs_found(&self, shown: &str, parts: &[&str]) -> Result<Option<File>, DropletError> {
        self.walk_dirs(shown, parts, true)
    }

    fn walk_dirs(
        &self,
        shown: &str,
        parts: &[&str],
        missing_is_none: bool,
    ) -> Result<Option<File>, DropletError> {
        let mut dir = open_dir(&self.root).map_err(|e| {
            refuse(
                shown,
                format!("the root {} cannot be opened: {e}", self.root.display()),
            )
        })?;
        self.check_dir(shown, &dir, "/")?;
        let mut walked = String::new();
        for part in parts {
            walked.push('/');
            walked.push_str(part);
            dir = match open_dir(&at(&dir, part)) {
                Ok(next) => next,
                Err(e) if missing_is_none && e.kind() == io::ErrorKind::NotFound => {
                    return Ok(None)
                }
                Err(e) => {
                    return Err(refuse(
                        shown,
                        format!(
                            "{walked} cannot be opened as a folder without following links: {e}"
                        ),
                    ))
                }
            };
            self.check_dir(shown, &dir, &walked)?;
        }
        Ok(Some(dir))
    }

    fn check_dir(&self, shown: &str, dir: &File, walked: &str) -> Result<(), DropletError> {
        check_folder(dir, walked, &[self.policy.owner_uid()]).map_err(|reason| match reason {
            Folder::Unreadable(e) => failed(shown, "reading a folder", e),
            Folder::Refused(reason) => refuse(shown, reason),
        })
    }

    /// Writes `file`, one of the engine's own files, whole: born in the
    /// staging folder like a created file, then renamed over the previous
    /// one. Only an [`EngineFile`] reaches it, never a free path,
    /// so it never replaces a droplet target. The previous
    /// file, if any, must be a regular file of the owner, not writable by
    /// group or others: anything else is refused and left as it is. A
    /// link put in its place after that check is replaced, never followed.
    /// No copy of the previous file is kept.
    pub fn replace(&self, file: EngineFile, contents: &[u8]) -> Result<FileProof, DropletError> {
        let target = file.path();
        if contents.len() as u64 > file.max_bytes() {
            return Err(file.refused(format!("is larger than {} bytes", file.max_bytes())));
        }
        let (parts, name) = split_path(target)?;
        let dir = self.open_dirs(target, &parts)?;
        let place = at(&dir, name);
        match fs::symlink_metadata(&place) {
            Ok(meta) => check_engine_meta(file, &meta, &[self.policy.owner_uid()])?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(failed(target, "checking the target", e)),
        }

        let staging = self.open_staging()?;
        same_device(target, &dir, &staging)?;
        let staged_name = random_name(NEW_PREFIX).map_err(|e| failed(target, "naming", e))?;
        let staged = Staged {
            place: at(&staging, &staged_name),
        };
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(STAGED_FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&staged.place)
            .map_err(|e| failed(target, "creating the staged file", e))?;
        out.write_all(contents)
            .map_err(|e| failed(target, "filling the staged file", e))?;
        fchown(&out, Some(self.policy.owner_uid()), self.policy.owner_gid())
            .map_err(|e| failed(target, "setting the owner", e))?;
        out.set_permissions(Permissions::from_mode(file.mode().as_u32()))
            .map_err(|e| failed(target, "setting the mode", e))?;
        out.sync_all()
            .map_err(|e| failed(target, "syncing the staged file", e))?;
        let meta = out
            .metadata()
            .map_err(|e| failed(target, "reading the staged file", e))?;
        if meta.uid() != self.policy.owner_uid() || meta.mode() & 0o7777 != file.mode().as_u32() {
            return Err(refuse(
                target,
                format!(
                    "the staged file is uid {} mode {:04o} after fchown and fchmod",
                    meta.uid(),
                    meta.mode() & 0o7777
                ),
            ));
        }
        drop(out);

        #[cfg(test)]
        {
            if let Some(hook) = &self.hooks.before_rename {
                hook();
            }
            if self.hooks.fail_before_rename {
                return Err(failed(
                    target,
                    "renaming into place",
                    io::Error::other("failure injected by a test"),
                ));
            }
        }

        fs::rename(&staged.place, &place).map_err(|e| failed(target, "renaming into place", e))?;
        drop(staged);
        dir.sync_all()
            .map_err(|e| failed(target, "syncing the target folder", e))?;

        Ok(FileProof {
            sha256: sha256_hex(contents),
            mode: file.mode(),
            uid: meta.uid(),
            gid: meta.gid(),
        })
    }

    /// Opens the staging folder, creating it in `0700` if it is missing;
    /// a link, a file, another owner or another mode is refused.
    fn open_staging(&self) -> Result<File, DropletError> {
        let (parts, name) = split_path(STAGING_DIR)?;
        let parent = self.open_dirs(STAGING_DIR, &parts)?;
        let place = at(&parent, name);
        let refused = |e: io::Error| {
            refuse(
                STAGING_DIR,
                format!("it cannot be opened as a folder without following links: {e}"),
            )
        };
        let staging = match open_dir(&place) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                DirBuilder::new()
                    .mode(STAGING_MODE)
                    .create(&place)
                    .map_err(|e| failed(STAGING_DIR, "creating the staging folder", e))?;
                let dir = open_dir(&place).map_err(refused)?;
                dir.set_permissions(Permissions::from_mode(STAGING_MODE))
                    .map_err(|e| failed(STAGING_DIR, "setting the staging mode", e))?;
                dir
            }
            Err(e) => return Err(refused(e)),
        };
        let meta = staging
            .metadata()
            .map_err(|e| failed(STAGING_DIR, "reading the staging folder", e))?;
        if !meta.is_dir() {
            return Err(refuse(
                STAGING_DIR,
                format!("it is a {}, not a folder", kind(&meta)),
            ));
        }
        if meta.uid() != self.policy.owner_uid() {
            return Err(refuse(
                STAGING_DIR,
                format!(
                    "it belongs to uid {}, not {}",
                    meta.uid(),
                    self.policy.owner_uid()
                ),
            ));
        }
        if meta.mode() & 0o7777 != STAGING_MODE {
            return Err(refuse(
                STAGING_DIR,
                format!("it is {:04o}, not 0700", meta.mode() & 0o7777),
            ));
        }
        Ok(staging)
    }

    /// Why a target is not the file `proof` describes, if it is not.
    fn differs(&self, meta: &Metadata, proof: &FileProof) -> Option<String> {
        let mode = meta.mode() & 0o7777;
        if meta.nlink() != 1 {
            Some(format!("it has {} links", meta.nlink()))
        } else if meta.uid() != self.policy.owner_uid() || meta.uid() != proof.uid {
            Some(format!("it belongs to uid {}", meta.uid()))
        } else if meta.gid() != proof.gid {
            Some(format!("its group is gid {}", meta.gid()))
        } else if mode != proof.mode.as_u32() {
            Some(format!(
                "its mode is {mode:04o}, not {:04o}",
                proof.mode.as_u32()
            ))
        } else {
            None
        }
    }
}

/// A staged name, unlinked when dropped (never past a successful rename:
/// the name is gone by then).
struct Staged {
    place: PathBuf,
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.place);
    }
}

/// Splits an absolute, canonical path into its folders and its last part.
/// Never normalised: an empty, `.` or `..` part, a control byte, a part
/// over 255 bytes, a path over 4096 bytes or a file right under `/` is
/// refused.
fn split_path(path: &str) -> Result<(Vec<&str>, &str), DropletError> {
    let invalid = |reason: &str| refuse(path, reason.to_string());
    if path.len() > MAX_PATH_LEN {
        return Err(invalid("the path is longer than 4096 bytes"));
    }
    let rest = path
        .strip_prefix('/')
        .ok_or_else(|| invalid("the path is not absolute"))?;
    let mut parts: Vec<&str> = rest.split('/').collect();
    let canonical = parts.iter().all(|part| {
        !part.is_empty()
            && *part != "."
            && *part != ".."
            && part.len() <= MAX_PART_LEN
            && !part.bytes().any(|b| b.is_ascii_control())
    });
    if !canonical {
        return Err(invalid(
            "the path is not canonical (empty, `.` or `..` part, control byte or long part)",
        ));
    }
    let name = parts.pop().ok_or_else(|| invalid("the path has no name"))?;
    if parts.is_empty() {
        return Err(invalid("the path has no folder"));
    }
    Ok((parts, name))
}

/// `name` inside the open folder `dir`, resolved from its descriptor.
pub(crate) fn at(dir: &File, name: &str) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}/{name}", dir.as_raw_fd()))
}

fn open_dir(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

/// `rename` that fails with `AlreadyExists` instead of replacing:
/// `renameat2(RENAME_NOREPLACE)`, or `link` then `unlink` on a filesystem
/// without it. Neither deletes anything on failure.
pub(crate) fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let mut path = tempfile::TempPath::from_path(from);
    path.disable_cleanup(true);
    path.persist_noclobber(to).map_err(|e| e.error)
}

fn same_device(shown: &str, dir: &File, staging: &File) -> Result<(), DropletError> {
    let dir_dev = dir
        .metadata()
        .map_err(|e| failed(shown, "reading the target folder", e))?
        .dev();
    let staging_dev = staging
        .metadata()
        .map_err(|e| failed(shown, "reading the staging folder", e))?
        .dev();
    if dir_dev != staging_dev {
        return Err(DropletError::CrossDevice(shown.to_string()));
    }
    Ok(())
}

pub(crate) fn random_name(prefix: &str) -> io::Result<String> {
    let mut bytes = [0u8; NAME_RANDOM_BYTES];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("{prefix}{}", hex::encode(bytes)))
}

/// Whether `text` is `prefix` then the random part of [`random_name`]:
/// 32 lower-case hex digits, nothing else.
pub(crate) fn is_random_name(prefix: &str, text: &str) -> bool {
    text.strip_prefix(prefix).is_some_and(|rest| {
        rest.len() == NAME_RANDOM_BYTES * 2
            && rest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// A name a new file is born under in the staging folder.
pub(crate) fn is_staged_name(name: &str) -> bool {
    is_random_name(NEW_PREFIX, name)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub(crate) fn kind(meta: &Metadata) -> &'static str {
    let kind = meta.file_type();
    if kind.is_symlink() {
        "link"
    } else if kind.is_dir() {
        "folder"
    } else if kind.is_file() {
        "regular file"
    } else {
        "special file"
    }
}

fn refuse(path: &str, reason: String) -> DropletError {
    DropletError::WriteRefused {
        path: path.to_string(),
        reason,
    }
}

fn failed(path: &str, step: &'static str, source: io::Error) -> DropletError {
    DropletError::WriteFailed {
        path: path.to_string(),
        step,
        source,
    }
}

/// Largest engine file read or written (1 MiB).
const MAX_ENGINE_FILE_BYTES: u64 = 1024 * 1024;

/// The files the engine writes for itself. A closed type: [`Writer::replace`]
/// and [`read_engine_file`] take nothing else, never a free path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineFile {
    /// The applied droplets, `/etc/hyprnux/droplets/state.yaml`.
    State,
    /// The steps of the run in progress,
    /// `/etc/hyprnux/droplets/journal.yaml`.
    Journal,
    /// The configuration of the catalogue,
    /// `/etc/hyprnux/droplets/catalog.toml`.
    CatalogConfig,
}

impl EngineFile {
    pub const fn path(self) -> &'static str {
        match self {
            Self::State => crate::engine::state::STATE_FILE,
            Self::Journal => crate::engine::journal::JOURNAL_FILE,
            Self::CatalogConfig => crate::catalog::config::CONFIG_FILE,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::State => "state file",
            Self::Journal => "journal file",
            Self::CatalogConfig => "catalogue configuration",
        }
    }

    /// `0644` for the state and the configuration of the catalogue, `0600`
    /// for the journal.
    pub fn mode(self) -> FileMode {
        match self {
            Self::State | Self::CatalogConfig => FileMode::default(),
            Self::Journal => FileMode::owner_only(),
        }
    }

    pub const fn max_bytes(self) -> u64 {
        MAX_ENGINE_FILE_BYTES
    }

    fn refused(self, reason: String) -> DropletError {
        DropletError::EngineFileRefused {
            label: self.label(),
            path: self.path().to_string(),
            reason,
        }
    }
}

/// What a folder check found wrong.
enum Folder {
    Unreadable(io::Error),
    Refused(String),
}

/// An open folder must be a folder of one of `owners`, not writable by
/// group or others.
fn check_folder(dir: &File, walked: &str, owners: &[u32]) -> Result<(), Folder> {
    let meta = dir.metadata().map_err(Folder::Unreadable)?;
    if !meta.is_dir() {
        return Err(Folder::Refused(format!("{walked} is not a folder")));
    }
    if !owners.contains(&meta.uid()) {
        let owners: Vec<String> = owners.iter().map(u32::to_string).collect();
        return Err(Folder::Refused(format!(
            "{walked} belongs to uid {}, not {}",
            meta.uid(),
            owners.join(" or ")
        )));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(Folder::Refused(format!(
            "{walked} is writable by group or others ({:04o})",
            meta.mode() & 0o7777
        )));
    }
    Ok(())
}

/// An engine file found in place must be a regular file of one of
/// `owners`, with one link, not writable by group or others, within its
/// bound.
pub(crate) fn check_engine_meta(
    file: EngineFile,
    meta: &Metadata,
    owners: &[u32],
) -> Result<(), DropletError> {
    let mode = meta.mode() & 0o7777;
    if meta.file_type().is_symlink() {
        Err(file.refused("is a link".to_string()))
    } else if !meta.file_type().is_file() {
        Err(file.refused(format!("is a {}, not a regular file", kind(meta))))
    } else if !owners.contains(&meta.uid()) {
        Err(file.refused(format!("is not owned by root (uid {})", meta.uid())))
    } else if mode & 0o022 != 0 {
        Err(file.refused(format!("is writable by group or others ({mode:04o})")))
    } else if meta.nlink() != 1 {
        Err(file.refused(format!("has {} links", meta.nlink())))
    } else if meta.len() > file.max_bytes() {
        Err(file.refused(format!("is larger than {} bytes", file.max_bytes())))
    } else {
        Ok(())
    }
}

/// Reads `file` under `root`, nothing written. Every folder from
/// `root` down is opened without following a link and must belong to one
/// of `owners`, not writable by group or others; the file is checked the
/// same way, opened `O_NOFOLLOW | O_NONBLOCK`, proved to be the file
/// checked, and read up to its bound. A missing folder or file is `None`.
/// The engine reads at `/` for root only; read-only commands pass their
/// `--sysroot` and its owners.
pub fn read_engine_file(
    root: &Path,
    owners: &[u32],
    file: EngineFile,
) -> Result<Option<Vec<u8>>, DropletError> {
    let target = file.path();
    let (parts, name) = split_path(target)?;
    let refused = |reason: Folder| match reason {
        Folder::Unreadable(e) => failed(target, "reading a folder", e),
        Folder::Refused(reason) => file.refused(format!("cannot be read: {reason}")),
    };
    let mut dir = open_dir(root).map_err(|e| {
        file.refused(format!(
            "cannot be read: the root {} cannot be opened: {e}",
            root.display()
        ))
    })?;
    check_folder(&dir, "/", owners).map_err(refused)?;
    let mut walked = String::new();
    for part in &parts {
        walked.push('/');
        walked.push_str(part);
        dir = match open_dir(&at(&dir, part)) {
            Ok(next) => next,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(file.refused(format!(
                    "cannot be read: {walked} cannot be opened as a folder \
                     without following links: {e}"
                )))
            }
        };
        check_folder(&dir, &walked, owners).map_err(refused)?;
    }
    let place = at(&dir, name);
    let seen = match fs::symlink_metadata(&place) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(failed(target, "checking the file", e)),
    };
    check_engine_meta(file, &seen, owners)?;
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&place)
        .map_err(|e| failed(target, "opening the file", e))?;
    let meta = opened
        .metadata()
        .map_err(|e| failed(target, "reading the file", e))?;
    if (meta.dev(), meta.ino()) != (seen.dev(), seen.ino()) {
        return Err(file.refused("was swapped while being opened".to_string()));
    }
    check_engine_meta(file, &meta, owners)?;
    let mut bytes = Vec::new();
    (&opened)
        .take(file.max_bytes() + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| failed(target, "reading the file", e))?;
    if bytes.len() as u64 > file.max_bytes() {
        return Err(file.refused(format!("is larger than {} bytes", file.max_bytes())));
    }
    // YAML aliases must not get around that cap: a document that expands
    // past twice the cap is refused like one past the cap. The catalogue
    // configuration is TOML and has no aliases.
    let yaml = matches!(file, EngineFile::State | EngineFile::Journal);
    let bound = (file.max_bytes() as usize).saturating_mul(2);
    let text = std::str::from_utf8(&bytes).unwrap_or("");
    if yaml && expands_past(text, bound) {
        return Err(file.refused(format!("is larger than {} bytes", file.max_bytes())));
    }
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::ffi::CString;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::rc::Rc;
    use tempfile::TempDir;
    use walkdir::WalkDir;

    const TARGET: &str = "/etc/hyprnux/hyprland.d/40-droplet-t.lua";
    const TARGET_NAME: &str = "40-droplet-t.lua";
    const BODY: &[u8] = b"-- >>> DROPLET:t:BEGIN\nx = 1\n-- <<< DROPLET:t:END\n";

    /// A test root with the folders of a system: all `0755`, owned by the
    /// user running the tests, who is the owner of the policy.
    struct Bench {
        _tmp: TempDir,
        root: PathBuf,
        uid: u32,
    }

    impl Bench {
        fn new() -> Self {
            Self::with_dirs(&[
                "etc",
                "etc/hyprnux",
                "etc/hyprnux/hyprland.d",
                "etc/hyprnux/droplets",
            ])
        }

        fn with_dirs(dirs: &[&str]) -> Self {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path().to_path_buf();
            for dir in dirs {
                fs::create_dir(root.join(dir)).unwrap();
                fs::set_permissions(root.join(dir), Permissions::from_mode(0o755)).unwrap();
            }
            let uid = fs::metadata(&root).unwrap().uid();
            Self {
                _tmp: tmp,
                root,
                uid,
            }
        }

        fn writer(&self) -> Writer {
            Writer::with_root(&self.root, OwnerPolicy::with_uid(self.uid))
        }

        fn path(&self, system_path: &str) -> PathBuf {
            self.root.join(system_path.trim_start_matches('/'))
        }

        fn staging_names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(self.path(STAGING_DIR))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        /// Path, type, mode, owner and content (sha256 or link target) of
        /// every entry under the root, links never followed.
        fn tree(&self) -> Vec<String> {
            WalkDir::new(&self.root)
                .follow_links(false)
                .sort_by_file_name()
                .into_iter()
                .map(|e| {
                    let e = e.unwrap();
                    let meta = fs::symlink_metadata(e.path()).unwrap();
                    let rel = e.path().strip_prefix(&self.root).unwrap().display();
                    let kind = meta.file_type();
                    let what = if kind.is_symlink() {
                        format!("link {}", fs::read_link(e.path()).unwrap().display())
                    } else if kind.is_file() {
                        format!("file {}", sha256_hex(&fs::read(e.path()).unwrap()))
                    } else if kind.is_dir() {
                        "dir".to_string()
                    } else {
                        "other".to_string()
                    };
                    format!(
                        "{rel} {what} {:o} {} {}",
                        meta.mode() & 0o7777,
                        meta.uid(),
                        meta.nlink()
                    )
                })
                .collect()
        }
    }

    fn mode(text: &str) -> FileMode {
        FileMode::new(text.to_string()).unwrap()
    }

    fn make_fifo(path: &Path) {
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: path is NUL-terminated and only read by mkfifo.
        let rc = unsafe { libc::mkfifo(path.as_ptr(), 0o644) };
        assert_eq!(rc, 0, "mkfifo: {}", io::Error::last_os_error());
    }

    fn assert_refused(result: Result<impl std::fmt::Debug, DropletError>, what: &str) {
        match result {
            Err(DropletError::WriteRefused { .. }) => {}
            other => panic!("{what}: expected WriteRefused, got {other:?}"),
        }
    }

    // ---- inotify (the test reads events, it never waits) ----

    const MASK: u32 = libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MODIFY
        | libc::IN_ATTRIB
        | libc::IN_CLOSE_WRITE
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO;

    fn watch(dir: &Path) -> OwnedFd {
        // SAFETY: inotify_init1 takes flags only and returns a new
        // descriptor or -1.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0, "inotify_init1: {}", io::Error::last_os_error());
        // SAFETY: fd was just returned by the kernel and nothing else owns it.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let path = CString::new(dir.as_os_str().as_bytes()).unwrap();
        // SAFETY: fd is a live inotify descriptor and path is NUL-terminated.
        let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), path.as_ptr(), MASK) };
        assert!(wd >= 0, "inotify_add_watch: {}", io::Error::last_os_error());
        fd
    }

    /// Events queued so far: the kernel queues them during the syscalls, so
    /// reading after the call sees them all.
    fn events(fd: &OwnedFd) -> Vec<(u32, String)> {
        let mut file = File::from(fd.try_clone().unwrap());
        let mut buf = vec![0u8; 65536];
        let mut out = Vec::new();
        loop {
            let n = match file.read(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("reading inotify events: {e}"),
            };
            let mut at = 0;
            while at + 16 <= n {
                let mask = u32::from_ne_bytes(buf[at + 4..at + 8].try_into().unwrap());
                let len = u32::from_ne_bytes(buf[at + 12..at + 16].try_into().unwrap()) as usize;
                let name = &buf[at + 16..at + 16 + len];
                let name = name.split(|b| *b == 0).next().unwrap_or_default();
                out.push((mask & MASK, String::from_utf8_lossy(name).into_owned()));
                at += 16 + len;
            }
        }
        out
    }

    // ---- Staging ----

    #[test]
    fn test_staging_created_0700_when_missing() {
        let b = Bench::new();
        b.writer().create(TARGET, BODY, mode("0644")).unwrap();
        let meta = fs::symlink_metadata(b.path(STAGING_DIR)).unwrap();
        assert!(meta.is_dir());
        assert_eq!(meta.mode() & 0o7777, 0o700);
        assert!(b.staging_names().is_empty());
    }

    // ---- creation ----

    #[test]
    fn test_created_0644_hashed_and_nothing_in_target_dir_before_rename() {
        let b = Bench::new();
        let mut w = b.writer();
        let seen = Rc::new(RefCell::new(None));
        let (seen_in, dir) = (Rc::clone(&seen), b.path("/etc/hyprnux/hyprland.d"));
        w.hooks.before_rename = Some(Box::new(move || {
            let names: Vec<String> = fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            *seen_in.borrow_mut() = Some(names);
        }));
        let proof = w.create(TARGET, BODY, mode("0644")).unwrap();

        assert_eq!(seen.borrow().clone(), Some(Vec::<String>::new()));
        let meta = fs::symlink_metadata(b.path(TARGET)).unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.mode() & 0o7777, 0o644);
        assert_eq!(meta.nlink(), 1);
        assert_eq!(fs::read(b.path(TARGET)).unwrap(), BODY);
        assert_eq!(proof.sha256, sha256_hex(BODY));
        assert_eq!(proof.mode, mode("0644"));
        assert_eq!(proof.uid, b.uid);
        assert_eq!(proof.gid, meta.gid());
        assert!(b.staging_names().is_empty());
    }

    #[test]
    fn test_each_file_mode_is_set_whatever_the_umask() {
        for text in ["0644", "0640", "0600"] {
            let b = Bench::new();
            b.writer().create(TARGET, BODY, mode(text)).unwrap();
            let got = fs::metadata(b.path(TARGET)).unwrap().mode() & 0o7777;
            assert_eq!(got, mode(text).as_u32(), "mode {text}");
        }
    }

    #[test]
    fn test_absent_parent_refused_and_never_created() {
        let b = Bench::with_dirs(&["etc", "etc/hyprnux", "etc/hyprnux/droplets"]);
        let before = b.tree();
        assert_refused(
            b.writer().create(TARGET, BODY, mode("0644")),
            "absent hyprland.d",
        );
        assert_eq!(b.tree(), before);
    }

    // ---- An existing target is refused, the tree stays ----

    #[test]
    fn test_existing_target_of_any_kind_refused_tree_identical() {
        type Setup = fn(&Bench);
        let cases: [(&str, Setup); 8] = [
            ("link", |b| {
                fs::write(b.path("/etc/outside.lua"), "outside = 1\n").unwrap();
                std::os::unix::fs::symlink(b.path("/etc/outside.lua"), b.path(TARGET)).unwrap();
            }),
            ("two hard links", |b| {
                fs::write(b.path(TARGET), BODY).unwrap();
                fs::hard_link(b.path(TARGET), b.path("/etc/other.lua")).unwrap();
            }),
            ("fifo", |b| make_fifo(&b.path(TARGET))),
            ("folder", |b| fs::create_dir(b.path(TARGET)).unwrap()),
            ("setuid 04644", |b| {
                fs::write(b.path(TARGET), BODY).unwrap();
                fs::set_permissions(b.path(TARGET), Permissions::from_mode(0o4644)).unwrap();
            }),
            ("group-writable 0664", |b| {
                fs::write(b.path(TARGET), BODY).unwrap();
                fs::set_permissions(b.path(TARGET), Permissions::from_mode(0o664)).unwrap();
            }),
            ("other-writable 0646", |b| {
                fs::write(b.path(TARGET), BODY).unwrap();
                fs::set_permissions(b.path(TARGET), Permissions::from_mode(0o646)).unwrap();
            }),
            ("same file already there", |b| {
                b.writer().create(TARGET, BODY, mode("0644")).unwrap();
            }),
        ];
        for (what, setup) in cases {
            let b = Bench::new();
            setup(&b);
            let before = b.tree();
            match b.writer().create(TARGET, b"other = 2\n", mode("0644")) {
                Err(DropletError::TargetExists(path)) => assert_eq!(path, TARGET, "{what}"),
                other => panic!("{what}: expected TargetExists, got {other:?}"),
            }
            assert_eq!(b.tree(), before, "{what}: tree changed");
        }
    }

    #[test]
    fn test_removal_keeps_a_target_that_is_not_the_written_file() {
        type Change = fn(&Bench, &mut FileProof);
        let cases: [(&str, Change); 8] = [
            ("mode 0664", |b, _| {
                fs::set_permissions(b.path(TARGET), Permissions::from_mode(0o664)).unwrap();
            }),
            ("setuid 04644", |b, _| {
                fs::set_permissions(b.path(TARGET), Permissions::from_mode(0o4644)).unwrap();
            }),
            ("second hard link", |b, _| {
                fs::hard_link(b.path(TARGET), b.path("/etc/other.lua")).unwrap();
            }),
            ("replaced by a link", |b, _| {
                fs::write(b.path("/etc/copy.lua"), BODY).unwrap();
                fs::remove_file(b.path(TARGET)).unwrap();
                std::os::unix::fs::symlink(b.path("/etc/copy.lua"), b.path(TARGET)).unwrap();
            }),
            ("replaced by a folder", |b, _| {
                fs::remove_file(b.path(TARGET)).unwrap();
                fs::create_dir(b.path(TARGET)).unwrap();
            }),
            ("replaced by a fifo", |b, _| {
                fs::remove_file(b.path(TARGET)).unwrap();
                make_fifo(&b.path(TARGET));
            }),
            ("content changed", |b, _| {
                fs::write(b.path(TARGET), b"x = 2\n").unwrap();
            }),
            ("other owner in the proof", |_, proof| proof.uid += 1),
        ];
        for (what, change) in cases {
            let b = Bench::new();
            let mut proof = b.writer().create(TARGET, BODY, mode("0644")).unwrap();
            change(&b, &mut proof);
            let before = b.tree();
            match b.writer().remove_file(TARGET, &proof) {
                Ok(FileRemoval::Changed(_)) => {}
                other => panic!("{what}: expected Changed, got {other:?}"),
            }
            assert_eq!(b.tree(), before, "{what}: tree changed");
        }
    }

    // ---- One rename seen by a watcher of the target folder ----

    #[test]
    fn test_one_moved_to_on_create_one_moved_from_on_remove() {
        let b = Bench::new();
        let w = b.writer();
        w.create("/etc/hyprnux/droplets/warm-up.lua", BODY, mode("0644"))
            .unwrap();
        let fd = watch(&b.path("/etc/hyprnux/hyprland.d"));

        let proof = w.create(TARGET, BODY, mode("0644")).unwrap();
        assert_eq!(
            events(&fd),
            vec![(libc::IN_MOVED_TO, TARGET_NAME.to_string())]
        );

        assert_eq!(w.remove_file(TARGET, &proof).unwrap(), FileRemoval::Removed);
        assert_eq!(
            events(&fd),
            vec![(libc::IN_MOVED_FROM, TARGET_NAME.to_string())]
        );
    }

    // ---- Part without root: staging in any other state ----

    #[test]
    fn test_staging_link_0755_or_file_refused_nothing_written() {
        type Setup = fn(&Bench);
        let cases: [(&str, Setup); 3] = [
            ("link to a 0700 folder", |b| {
                let real = b.path("/etc/hyprnux/real-staging");
                fs::create_dir(&real).unwrap();
                fs::set_permissions(&real, Permissions::from_mode(0o700)).unwrap();
                std::os::unix::fs::symlink(&real, b.path(STAGING_DIR)).unwrap();
            }),
            ("folder in 0755", |b| {
                fs::create_dir(b.path(STAGING_DIR)).unwrap();
                fs::set_permissions(b.path(STAGING_DIR), Permissions::from_mode(0o755)).unwrap();
            }),
            ("regular file", |b| {
                fs::write(b.path(STAGING_DIR), b"").unwrap()
            }),
        ];
        for (what, setup) in cases {
            let b = Bench::new();
            setup(&b);
            let before = b.tree();
            assert_refused(b.writer().create(TARGET, BODY, mode("0644")), what);
            assert_eq!(b.tree(), before, "{what}: tree changed");
        }
    }

    /// The bench root is the first folder checked: a policy for another
    /// uid is refused there, before the staging folder.
    #[test]
    fn test_root_of_other_owner_refused_nothing_written() {
        let b = Bench::new();
        let before = b.tree();
        let other = b.uid.wrapping_add(1);
        let w = Writer::with_root(&b.root, OwnerPolicy::with_uid(other));
        match w.create(TARGET, BODY, mode("0644")) {
            Err(DropletError::WriteRefused { path, reason }) => {
                assert_eq!(path, TARGET);
                assert_eq!(reason, format!("/ belongs to uid {}, not {other}", b.uid));
            }
            got => panic!("expected WriteRefused, got {got:?}"),
        }
        assert_eq!(b.tree(), before);
    }

    /// Staging owned by another uid, every folder on the way the owner's:
    /// only root can give a folder away, so this runs in a root container
    /// with `--ignored`.
    #[test]
    #[ignore = "needs root: run in a root container with --ignored"]
    fn test_staging_of_other_owner_refused_nothing_written() {
        let b = Bench::new();
        assert_eq!(b.uid, 0, "needs root: only root can give a folder away");
        let staging = b.path(STAGING_DIR);
        fs::create_dir(&staging).unwrap();
        fs::set_permissions(&staging, Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::chown(&staging, Some(65534), Some(65534)).unwrap();
        let before = b.tree();
        let w = b.writer();
        let refused_by_staging = |what: &str, result: Result<(), DropletError>| {
            match result {
                Err(DropletError::WriteRefused { path, reason }) => {
                    assert_eq!(path, STAGING_DIR, "{what}");
                    assert_eq!(reason, "it belongs to uid 65534, not 0", "{what}");
                }
                got => panic!("{what}: expected WriteRefused, got {got:?}"),
            }
            assert_eq!(b.tree(), before, "{what}: tree changed");
        };
        refused_by_staging("create", w.create(TARGET, BODY, mode("0644")).map(drop));
        refused_by_staging("check_staging", w.check_staging());
    }

    // ---- A failure between fsync and rename ----

    #[test]
    fn test_failure_before_rename_leaves_target_absent_and_staging_empty() {
        let b = Bench::new();
        let mut w = b.writer();
        w.hooks.fail_before_rename = true;
        match w.create(TARGET, BODY, mode("0644")) {
            Err(DropletError::WriteFailed { .. }) => {}
            other => panic!("expected WriteFailed, got {other:?}"),
        }
        assert!(fs::symlink_metadata(b.path(TARGET)).is_err());
        assert!(b.staging_names().is_empty());
    }

    // ---- The target folder is checked, never trusted ----

    #[test]
    fn test_target_folder_link_or_writable_by_group_or_others_refused() {
        type Setup = fn(&Bench);
        let cases: [(&str, Setup); 3] = [
            ("hyprland.d is a link", |b| {
                let real = b.path("/etc/real-hyprland.d");
                fs::create_dir(&real).unwrap();
                fs::set_permissions(&real, Permissions::from_mode(0o755)).unwrap();
                fs::remove_dir(b.path("/etc/hyprnux/hyprland.d")).unwrap();
                std::os::unix::fs::symlink(&real, b.path("/etc/hyprnux/hyprland.d")).unwrap();
            }),
            ("hyprland.d is 0775", |b| {
                fs::set_permissions(
                    b.path("/etc/hyprnux/hyprland.d"),
                    Permissions::from_mode(0o775),
                )
                .unwrap();
            }),
            ("etc is 0757", |b| {
                fs::set_permissions(b.path("/etc"), Permissions::from_mode(0o757)).unwrap();
            }),
        ];
        for (what, setup) in cases {
            let b = Bench::new();
            setup(&b);
            let before = b.tree();
            assert_refused(b.writer().create(TARGET, BODY, mode("0644")), what);
            assert_eq!(b.tree(), before, "{what}: tree changed");
        }
    }

    // ---- Removal by a move into the staging folder ----

    #[test]
    fn test_unchanged_file_removed_then_missing() {
        let b = Bench::new();
        let w = b.writer();
        let proof = w.create(TARGET, BODY, mode("0644")).unwrap();
        assert_eq!(w.remove_file(TARGET, &proof).unwrap(), FileRemoval::Removed);
        assert!(fs::symlink_metadata(b.path(TARGET)).is_err());
        assert!(b.staging_names().is_empty());
        assert_eq!(w.remove_file(TARGET, &proof).unwrap(), FileRemoval::Missing);
    }

    #[test]
    fn test_file_swapped_between_hash_and_move_is_put_back() {
        let b = Bench::new();
        let mut w = b.writer();
        let proof = w.create(TARGET, BODY, mode("0644")).unwrap();
        let (target, imposter) = (b.path(TARGET), b.path("/etc/hyprnux/hyprland.d/x.tmp"));
        w.hooks.after_hash = Some(Box::new(move || {
            fs::write(&imposter, BODY).unwrap();
            fs::set_permissions(&imposter, Permissions::from_mode(0o644)).unwrap();
            fs::rename(&imposter, &target).unwrap();
        }));

        assert_eq!(
            w.remove_file(TARGET, &proof).unwrap(),
            FileRemoval::Replaced
        );
        let meta = fs::symlink_metadata(b.path(TARGET)).unwrap();
        assert!(meta.is_file());
        assert_eq!(fs::read(b.path(TARGET)).unwrap(), BODY);
        assert!(b.staging_names().is_empty());
    }

    // ---- A created folder ----

    #[test]
    fn test_created_folder_removed_when_empty_kept_otherwise() {
        let b = Bench::new();
        let w = b.writer();
        let dir = "/etc/libcamera";

        fs::create_dir(b.path(dir)).unwrap();
        fs::set_permissions(b.path(dir), Permissions::from_mode(0o755)).unwrap();
        assert_eq!(w.remove_dir(dir).unwrap(), DirRemoval::Removed);
        assert!(fs::symlink_metadata(b.path(dir)).is_err());
        assert_eq!(w.remove_dir(dir).unwrap(), DirRemoval::Missing);

        fs::create_dir(b.path(dir)).unwrap();
        fs::write(b.path("/etc/libcamera/foreign.yaml"), b"x: 1\n").unwrap();
        assert_eq!(w.remove_dir(dir).unwrap(), DirRemoval::NotEmpty);
        assert!(b.path("/etc/libcamera/foreign.yaml").exists());

        let link = "/etc/wireplumber";
        std::os::unix::fs::symlink(b.path(dir), b.path(link)).unwrap();
        match w.remove_dir(link).unwrap() {
            DirRemoval::Changed(_) => {}
            other => panic!("link: expected Changed, got {other:?}"),
        }
        assert!(fs::symlink_metadata(b.path(link))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    // ---- targets are canonical absolute paths, never normalised ----

    #[test]
    fn test_target_paths_must_be_canonical() {
        let b = Bench::new();
        let before = b.tree();
        for bad in [
            "",
            "/",
            "etc/hyprnux/hyprland.d/40-droplet-t.lua",
            "/etc/hyprnux/./hyprland.d/40-droplet-t.lua",
            "/etc/hyprnux//hyprland.d/40-droplet-t.lua",
            "/etc/hyprnux/hyprland.d/../hyprland.d/40-droplet-t.lua",
            "/etc/hyprnux/hyprland.d/40-droplet-t.lua/",
            "/etc/hyprnux/hyprland.d/40-droplet-\u{1}.lua",
            "/40-droplet-t.lua",
        ] {
            assert_refused(b.writer().create(bad, BODY, mode("0644")), bad);
        }
        assert_refused(b.writer().remove_dir("/etc/../etc"), "remove_dir ..");
        assert_eq!(b.tree(), before);
    }
}

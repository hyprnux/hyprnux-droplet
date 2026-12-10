//! The store of the admitted catalogue, and the one writer that fills it.
//!
//! The store is a folder of root's, `/var/lib/hyprnux/droplet-catalog`, that
//! every account can read:
//!
//! - `pointer.json`: the one point of validation. It names the series that
//!   is current, with the digest of its index, the withdrawals kept from the
//!   indexes that were admitted, and the floor of each source of indexes;
//! - `status.json`: what the last admission did, in a closed vocabulary;
//! - `series/<signer>-<serial>/index.json` and `index.json.sig`: one folder
//!   for each admitted index, written whole and never changed. The folder is
//!   named by the signer and the serial, because two signers may issue the
//!   same serial: `official-<serial>`, or `local-<name>-<serial>`. The first
//!   version named it by the serial alone, and those folders are still read
//!   (see [`SeriesDir`]);
//! - `objects/<sha256>`: every manifest and every file the series cite,
//!   named by their digest and written once.
//!
//! # The writer
//!
//! It is not the engine's [`Writer`](crate::engine::atomic_write::Writer),
//! whose closed lists of targets and fixed staging folder do not fit a store
//! that grows. A series is built in a work area, `<store>/.new-<random>`, in
//! the store's own root, so that every rename stays on one file system.
//! Every folder is opened from the descriptor of its parent, with
//! `O_DIRECTORY | O_NOFOLLOW`, and every file is born `O_CREAT | O_EXCL |
//! O_NOFOLLOW`, in mode `0644`, then synced; then the folder is synced. The
//! names come from validated types only: a serial from the verified
//! integer, a digest from a [`Digest`], a fixed word for the rest. No name
//! found in the folder the fetch left is ever used.
//!
//! The order of publication is the guarantee: the objects first (each one
//! moved into place with `RENAME_NOREPLACE`), then the series folder, whole,
//! with `RENAME_NOREPLACE`, then the pointer, by one rename over the old
//! one. A cut anywhere leaves the old pointer and a work area, a few
//! objects, or an orphan series that no pointer names; the next cleanup
//! removes them, and a reader never sees anything but the old state or the
//! new one.
//!
//! # Locks
//!
//! - The admission lock is taken on `.lock`, a file of root's in mode `0600`,
//!   and not on the descriptor of the store's folder: the folder is readable
//!   by every account, and any account could hold a lock on a folder it can
//!   open, which would keep admission busy for good. A second admission
//!   finds the lock held and stops at once.
//! - Readers take a shared lock on the series they read. It only keeps the
//!   cleanup, which takes an exclusive one on each old series and skips
//!   those that are busy, from removing a series under a reader. A reader
//!   that finds the lock held by someone else goes on without it, because
//!   refusing to read would let any account switch the catalogue off, and
//!   the series the pointer names is never removed.
//!
//! # The cap
//!
//! The store may hold [`MAX_STORE_BYTES`]. Past it, the new series is
//! refused with [`StoreError::Full`], the old one is kept and the status
//! says `store-full`. Objects the store holds already are not written again
//! and do not count again.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, Permissions, TryLockError};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use hyprnux_settings_attest::documents::{LocalAnchorName, SIGNATURE_CAP};
use hyprnux_settings_attest::Digest;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::anchors::Signer;
use super::index::{
    note_is_valid, parse_index, parse_manifest, Withdrawal, WithdrawalReason, MAX_INDEX_BYTES,
    MAX_MANIFEST_BYTES, MAX_NOTE_CHARS,
};
use crate::core::discovery::{at_os, open_dir, read_held, Trust};
use crate::core::types::DropletName;
use crate::engine::atomic_write::{at, is_random_name, random_name, rename_noreplace};

/// The store of the running system.
pub const STORE_DIR: &str = "/var/lib/hyprnux/droplet-catalog";
/// The pointer, in the store.
pub const POINTER_FILE: &str = "pointer.json";
/// The status of the last admission, in the store.
pub const STATUS_FILE: &str = "status.json";
/// The folder of the series, in the store.
pub const SERIES_DIR: &str = "series";
/// The folder of the objects, in the store.
pub const OBJECTS_DIR: &str = "objects";
/// The index of a series, in its folder.
pub const INDEX_FILE: &str = "index.json";
/// The detached signature of the index of a series, in its folder.
pub const SIGNATURE_FILE: &str = "index.json.sig";
/// The lock file of the admission, in the store.
pub const LOCK_FILE: &str = ".lock";
/// A work area, or a file not yet in place, is this then 32 random hex
/// digits: nothing else in the store has such a name.
pub const WORK_PREFIX: &str = ".new-";
/// The most the store holds, in bytes.
pub const MAX_STORE_BYTES: u64 = 64 << 20;
/// The largest pointer read. 1024 withdrawals of the longest kind fit well
/// below it.
pub const MAX_POINTER_BYTES: u64 = 1 << 20;
/// The largest `status.json` read: a few short words and two numbers.
pub const MAX_STATUS_BYTES: u64 = 1 << 12;
/// The most withdrawals the pointer keeps.
pub const MAX_RETAINED: usize = 1024;
/// The most sources of indexes whose floor the pointer keeps.
pub const MAX_FLOORS: usize = 64;
/// The version of the pointer this code writes and reads.
pub const POINTER_VERSION: u32 = 1;
/// The schema of `status.json`, and of its copy `catalog.json`.
pub const STATUS_SCHEMA: u32 = 1;

/// Mode of every folder of the store, set on the descriptor whatever the
/// umask says: a reader that cannot enter a folder cannot read the catalogue.
const DIR_MODE: u32 = 0o755;
/// Mode of every file of the store, set the same way.
const FILE_MODE: u32 = 0o644;
/// Mode of the lock file: nobody but its owner opens it.
const LOCK_MODE: u32 = 0o600;
/// The folder of the series in a work area.
const WORK_SERIES: &str = "s";
/// The folder of the objects in a work area.
const WORK_OBJECTS: &str = "o";
/// The deepest a removal goes: a work area holds two levels.
const MAX_REMOVE_DEPTH: usize = 6;
/// How many tries a reader makes when the pointer moves under it.
pub const READ_ATTEMPTS: usize = 3;

/// Why the store could not be read or written. Nothing here goes into
/// `status.json`: its text is for the journal.
#[derive(Debug, Error)]
pub enum StoreError {
    /// A folder or a file that is not what the store needs.
    #[error("{path}: {why}")]
    Refused { path: String, why: String },
    /// A system call failed.
    #[error("{path}: {step}: {source}")]
    Io {
        path: String,
        step: &'static str,
        #[source]
        source: io::Error,
    },
    /// Another admission holds the lock of the store.
    #[error("another admission holds the lock of the store")]
    Busy,
    /// The new series would take the store past its cap.
    #[error("the store would pass {max} bytes")]
    Full { max: u64 },
    /// The pointer is there but is not a pointer.
    #[error("the pointer is refused: {0}")]
    BadPointer(String),
    /// A document could not be written as JSON.
    #[error("a document could not be encoded: {0}")]
    Encode(#[from] serde_json::Error),
}

fn refuse(path: &str, why: impl Into<String>) -> StoreError {
    StoreError::Refused {
        path: path.to_string(),
        why: why.into(),
    }
}

/// The error of a failed step on `shown`, for `map_err`.
fn failed<'a>(shown: &'a str, step: &'static str) -> impl FnOnce(io::Error) -> StoreError + 'a {
    move |source| StoreError::Io {
        path: shown.to_string(),
        step,
        source,
    }
}

/// Who gave a droplet to the machine: it decides which withdrawals reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// The shipped droplets folder of the package.
    Package,
    /// An index of the catalogue, signed by this signer.
    Catalog(Signer),
}

/// One withdrawal kept by the pointer, with the signer that published it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retained {
    /// The signer of the index the withdrawal came from.
    pub signer: Signer,
    pub name: DropletName,
    pub below: Option<u32>,
    pub reason: WithdrawalReason,
    pub note: Option<String>,
    pub replaced_by: Option<DropletName>,
}

impl Retained {
    /// The withdrawal of an index signed by `signer`.
    pub fn from_index(signer: &Signer, withdrawal: &Withdrawal) -> Self {
        Self {
            signer: signer.clone(),
            name: withdrawal.name.clone(),
            below: withdrawal.below,
            reason: withdrawal.reason,
            note: withdrawal.note.clone(),
            replaced_by: withdrawal.replaced_by.clone(),
        }
    }

    /// What identifies a withdrawal in the pointer: who published it, and
    /// which droplet it is about.
    pub fn key(&self) -> (String, String) {
        (self.signer.to_string(), self.name.as_str().to_string())
    }

    /// Whether this withdrawal hits `version` of the droplet `name`, wherever
    /// the droplet comes from.
    pub fn hits(&self, name: &DropletName, version: u32) -> bool {
        self.name == *name && self.below.is_none_or(|below| version < below)
    }

    /// Whether a droplet that comes from `origin` can be held back by this
    /// withdrawal at all, whatever its name and version.
    ///
    /// A withdrawal of the official anchor reaches every droplet, the
    /// package's included. One that a local anchor published is a developer's
    /// catalogue talking: it restricts only the droplets that same local
    /// index offers, never a droplet of the package or of the official index.
    pub fn reaches(&self, origin: &Origin) -> bool {
        match &self.signer {
            Signer::Hyprnux => true,
            local => matches!(origin, Origin::Catalog(signer) if signer == local),
        }
    }

    /// Whether this withdrawal holds back `version` of `name` when the
    /// droplet comes from `origin`: it [`reaches`](Retained::reaches) that
    /// origin and [`hits`](Retained::hits) that version.
    pub fn applies_to(&self, name: &DropletName, version: u32, origin: &Origin) -> bool {
        self.reaches(origin) && self.hits(name, version)
    }

    /// The same withdrawal as an index lists it, which is what the selection
    /// of a version takes (see [`super::select`]).
    pub fn to_withdrawal(&self) -> Withdrawal {
        Withdrawal {
            name: self.name.clone(),
            below: self.below,
            reason: self.reason,
            note: self.note.clone(),
            replaced_by: self.replaced_by.clone(),
        }
    }
}

/// The pointer: the series that is current, and what the store must never
/// forget. It is the one point of validation: the floor of the active source
/// is written in the same file as the series, so it cannot lag behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pointer {
    /// The signer of the active index.
    pub anchor: Signer,
    /// The series of the active index.
    pub serial: u64,
    /// The digest of the bytes of the active index.
    pub sha256: Digest,
    /// The withdrawals kept, which hold in every state of the catalogue.
    pub withdrawn: Vec<Retained>,
    /// The highest series admitted for each source, by the signer's word.
    /// It never goes down.
    pub floors: BTreeMap<String, u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct WirePointer {
    version: u32,
    anchor: String,
    serial: u64,
    sha256: Digest,
    withdrawn: Vec<WireRetained>,
    floors: BTreeMap<String, u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct WireRetained {
    signer: String,
    name: DropletName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    below: Option<u32>,
    reason: WithdrawalReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replaced_by: Option<DropletName>,
}

impl From<&Retained> for WireRetained {
    fn from(kept: &Retained) -> Self {
        Self {
            signer: kept.signer.to_string(),
            name: kept.name.clone(),
            below: kept.below,
            reason: kept.reason,
            note: kept.note.clone(),
            replaced_by: kept.replaced_by.clone(),
        }
    }
}

impl WireRetained {
    fn into_retained(self) -> Result<Retained, String> {
        let signer = Signer::parse(&self.signer)
            .ok_or_else(|| "a withdrawal names a signer that is not one".to_string())?;
        if let Some(note) = &self.note {
            if !note_is_valid(note) {
                return Err(format!(
                    "the note of the withdrawal of {} is not 1 to {MAX_NOTE_CHARS} characters \
                     without a control character",
                    self.name
                ));
            }
        }
        Ok(Retained {
            signer,
            name: self.name,
            below: self.below,
            reason: self.reason,
            note: self.note,
            replaced_by: self.replaced_by,
        })
    }
}

impl Pointer {
    /// The pointer `bytes` hold, or why they are not one: the version, the
    /// signers, the counts, the notes and the floor of the active source are
    /// all checked here, so that nothing downstream has to.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let wire: WirePointer = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if wire.version != POINTER_VERSION {
            return Err(format!(
                "version {} is not the version {POINTER_VERSION}",
                wire.version
            ));
        }
        let anchor =
            Signer::parse(&wire.anchor).ok_or_else(|| "the anchor is not a signer".to_string())?;
        if wire.withdrawn.len() > MAX_RETAINED {
            return Err(format!("more than {MAX_RETAINED} withdrawals"));
        }
        if wire.floors.len() > MAX_FLOORS {
            return Err(format!("more than {MAX_FLOORS} floors"));
        }
        if wire.floors.keys().any(|word| Signer::parse(word).is_none()) {
            return Err("a floor names a signer that is not one".to_string());
        }
        if wire
            .floors
            .get(&wire.anchor)
            .is_none_or(|floor| *floor < wire.serial)
        {
            return Err("the floor of the anchor is below its series".to_string());
        }
        let withdrawn = wire
            .withdrawn
            .into_iter()
            .map(WireRetained::into_retained)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            anchor,
            serial: wire.serial,
            sha256: wire.sha256,
            withdrawn,
            floors: wire.floors,
        })
    }

    /// The bytes of the pointer: JSON and a new line.
    pub fn to_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        let wire = WirePointer {
            version: POINTER_VERSION,
            anchor: self.anchor.to_string(),
            serial: self.serial,
            sha256: self.sha256.clone(),
            withdrawn: self.withdrawn.iter().map(WireRetained::from).collect(),
            floors: self.floors.clone(),
        };
        let mut bytes = serde_json::to_vec(&wire)?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    /// The highest series this machine has admitted for `signer`: the floor
    /// that source keeps, and the active series when it is the source's.
    pub fn held_floor(&self, signer: &Signer) -> u64 {
        let kept = self.floors.get(&signer.to_string()).copied().unwrap_or(0);
        if self.anchor == *signer {
            kept.max(self.serial)
        } else {
            kept
        }
    }
}

/// What the last admission did: the closed list of words. Nothing from the
/// fetch folder and nothing from an error message is ever one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// A new series was admitted.
    Admitted,
    /// The fetch found nothing newer, or the series is the one admitted.
    Unchanged,
    /// The fetch could not reach the server.
    Unreachable,
    /// The server answered with an error.
    HttpError,
    /// The fetch stopped on a size bound.
    TooLarge,
    /// The signature did not verify.
    BadSignature,
    /// Automatic search is off.
    Off,
    /// The fetch left no result, or one that is not of the vocabulary.
    FetchFailed,
    /// The index is not an index; the reason says which rule.
    Invalid,
    /// No anchor is installed.
    NoAnchor,
    /// The index is out of its dates.
    Stale,
    /// The index was issued in the future: try again later.
    Clock,
    /// The index is signed by a local anchor, a developer's catalogue, and
    /// the administrator did not choose that catalogue, and that anchor, as
    /// the source.
    LocalNotChosen,
    /// The series is not above the floor of its source.
    BelowFloor,
    /// A manifest or a file is missing or is not what the index says.
    BadFiles,
    /// The new series would not fit in the store.
    StoreFull,
    /// The store could not be read or written.
    StoreError,
}

impl Outcome {
    /// The word: `admitted`, `unchanged`, `unreachable`, `http-error`,
    /// `too-large`, `bad-signature`, `off`, `fetch-failed`, `invalid`,
    /// `no-anchor`, `stale`, `clock`, `local-not-chosen`, `below-floor`,
    /// `bad-files`, `store-full` or `store-error`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::Unchanged => "unchanged",
            Self::Unreachable => "unreachable",
            Self::HttpError => "http-error",
            Self::TooLarge => "too-large",
            Self::BadSignature => "bad-signature",
            Self::Off => "off",
            Self::FetchFailed => "fetch-failed",
            Self::Invalid => "invalid",
            Self::NoAnchor => "no-anchor",
            Self::Stale => "stale",
            Self::Clock => "clock",
            Self::LocalNotChosen => "local-not-chosen",
            Self::BelowFloor => "below-floor",
            Self::BadFiles => "bad-files",
            Self::StoreFull => "store-full",
            Self::StoreError => "store-error",
        }
    }
}

/// `status.json`, and its copy `catalog.json` in the folder Settings watches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogStatus {
    pub schema: u32,
    /// When the admission looked, as a UTC date to the second.
    pub last_check: String,
    pub outcome: Outcome,
    /// The reason word of an `invalid` outcome, from the closed list of the
    /// verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The signer of the series now current.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
    /// The series now current.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<u64>,
}

/// Proof that this process holds the admission lock of the store.
#[derive(Debug)]
pub struct StoreLock {
    file: File,
}

impl Drop for StoreLock {
    /// Unlocks explicitly: a lock belongs to the open file description, and
    /// a child forked by another thread would keep a copy of it until its
    /// `exec`.
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// A lock on one series folder: shared for a reader, exclusive for the
/// cleanup. It lasts as long as this value.
#[derive(Debug)]
pub struct SeriesLock {
    dir: File,
}

impl SeriesLock {
    /// A shared lock on the open series folder `dir`, or `None` when
    /// someone else holds an exclusive one (see the module for why a reader
    /// goes on without).
    pub fn shared(dir: &File) -> Option<Self> {
        let dir = dir.try_clone().ok()?;
        dir.try_lock_shared().ok()?;
        Some(Self { dir })
    }

    /// An exclusive lock on the open series folder `dir`, or `None` when it
    /// is busy.
    pub fn exclusive(dir: &File) -> Option<Self> {
        let dir = dir.try_clone().ok()?;
        dir.try_lock().ok()?;
        Some(Self { dir })
    }
}

impl Drop for SeriesLock {
    fn drop(&mut self) {
        let _ = self.dir.unlock();
    }
}

/// What a cleanup removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cleaned {
    /// Work areas and half-written files a cut admission left.
    pub work: usize,
    /// Old series folders.
    pub series: usize,
    /// Objects no kept series and no pinned digest cites.
    pub objects: usize,
}

/// The store, at a root and for an owner.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
    owner_uid: u32,
    max_bytes: u64,
}

impl Store {
    /// The store of the running system, which root must own.
    pub fn system() -> Self {
        Self::new(PathBuf::from(STORE_DIR), 0)
    }

    /// A store at `root`, which `owner_uid` must own. The tests give a
    /// folder of their own and their own user.
    pub fn new(root: PathBuf, owner_uid: u32) -> Self {
        Self {
            root,
            owner_uid,
            max_bytes: MAX_STORE_BYTES,
        }
    }

    /// The same store with another cap, in bytes.
    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// The folder of the store.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn shown(&self, rel: &str) -> String {
        self.root.join(rel).display().to_string()
    }

    fn trust(&self) -> Trust {
        Trust {
            owners: vec![self.owner_uid],
        }
    }

    /// A real folder of the right owner, with no write bit for the group or
    /// others: what every folder and file of the store must be.
    fn check_meta(&self, shown: &str, meta: &Metadata) -> Result<(), StoreError> {
        if meta.uid() != self.owner_uid {
            return Err(refuse(
                shown,
                format!(
                    "it belongs to user {}, not to user {}",
                    meta.uid(),
                    self.owner_uid
                ),
            ));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(refuse(
                shown,
                format!(
                    "its mode is {:04o}: group and others must not write",
                    meta.mode() & 0o7777
                ),
            ));
        }
        Ok(())
    }

    fn check_dir(&self, shown: &str, dir: &File) -> Result<(), StoreError> {
        let meta = dir
            .metadata()
            .map_err(failed(shown, "reading the folder"))?;
        self.check_meta(shown, &meta)
    }

    /// The root of the store, opened without following a link and checked.
    /// `None` when it does not exist.
    pub fn open(&self) -> Result<Option<File>, StoreError> {
        let shown = self.root.display().to_string();
        let dir = match open_dir(&self.root) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(refuse(
                    &shown,
                    format!("it cannot be opened as a folder without following links: {e}"),
                ))
            }
        };
        self.check_dir(&shown, &dir)?;
        Ok(Some(dir))
    }

    /// [`Store::open`], making the folder first when it is missing: `0755`
    /// whatever the umask says. The folders above it are the system's own.
    pub fn ensure(&self) -> Result<File, StoreError> {
        let shown = self.root.display().to_string();
        let missing = matches!(
            fs::symlink_metadata(&self.root),
            Err(e) if e.kind() == io::ErrorKind::NotFound
        );
        if missing {
            DirBuilder::new()
                .recursive(true)
                .mode(DIR_MODE)
                .create(&self.root)
                .map_err(failed(&shown, "creating the store"))?;
            let made = open_dir(&self.root).map_err(failed(&shown, "opening the new store"))?;
            made.set_permissions(Permissions::from_mode(DIR_MODE))
                .map_err(failed(&shown, "setting the mode of the store"))?;
        }
        self.open()?
            .ok_or_else(|| refuse(&shown, "it vanished while it was being opened"))
    }

    /// The folder `name` of `parent`, opened without following a link and
    /// checked. `label` is how errors name it. `None` when it is missing.
    fn open_sub(&self, parent: &File, name: &str, label: &str) -> Result<Option<File>, StoreError> {
        let shown = self.shown(label);
        let dir = match open_dir(&at(parent, name)) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(refuse(
                    &shown,
                    format!("it cannot be opened as a folder without following links: {e}"),
                ))
            }
        };
        self.check_dir(&shown, &dir)?;
        Ok(Some(dir))
    }

    /// [`Store::open_sub`] for a folder that must be there: made when it is
    /// missing.
    fn ensure_sub(&self, parent: &File, name: &str) -> Result<File, StoreError> {
        if let Some(dir) = self.open_sub(parent, name, name)? {
            return Ok(dir);
        }
        let shown = self.shown(name);
        match make_dir_in(parent, name) {
            Ok(dir) => {
                self.check_dir(&shown, &dir)?;
                return Ok(dir);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(failed(&shown, "creating the folder")(e)),
        }
        self.open_sub(parent, name, name)?
            .ok_or_else(|| refuse(&shown, "it vanished while it was being opened"))
    }

    /// Takes the admission lock, which proves nothing else is writing: a
    /// second admission finds [`StoreError::Busy`]. The lock file is
    /// refused unless it is a regular file of the right owner, with one link
    /// and no access for the group or others.
    pub fn lock(&self, root: &File) -> Result<StoreLock, StoreError> {
        let shown = self.shown(LOCK_FILE);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(LOCK_MODE)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(at(root, LOCK_FILE))
            .map_err(|source| match source.raw_os_error() {
                Some(libc::ELOOP) => refuse(&shown, "it is a link, not a file of its own"),
                _ => StoreError::Io {
                    path: shown.clone(),
                    step: "opening the lock file",
                    source,
                },
            })?;
        let meta = file
            .metadata()
            .map_err(failed(&shown, "checking the lock file"))?;
        if !meta.file_type().is_file() {
            return Err(refuse(&shown, "it is not a regular file"));
        }
        if meta.uid() != self.owner_uid {
            return Err(refuse(
                &shown,
                format!(
                    "it belongs to user {}, not to user {}",
                    meta.uid(),
                    self.owner_uid
                ),
            ));
        }
        if meta.mode() & 0o7077 != 0 {
            return Err(refuse(
                &shown,
                format!(
                    "its mode is {:04o}: group and others must have no access",
                    meta.mode() & 0o7777
                ),
            ));
        }
        if meta.nlink() != 1 {
            return Err(refuse(
                &shown,
                format!("it has {} links, not 1", meta.nlink()),
            ));
        }
        match file.try_lock() {
            Ok(()) => Ok(StoreLock { file }),
            Err(TryLockError::WouldBlock) => Err(StoreError::Busy),
            Err(TryLockError::Error(source)) => Err(failed(&shown, "taking the lock")(source)),
        }
    }

    /// The bytes of the file `name` of the open folder `dir`: held and
    /// checked before it is opened, never through a link, at most `max`
    /// bytes, read once. `None` when there is no such file.
    fn read_in(
        &self,
        dir: &File,
        name: &str,
        label: &str,
        max: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let shown = self.shown(label);
        match fs::symlink_metadata(at(dir, name)) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(failed(&shown, "looking for the file")(e)),
        }
        read_held(dir, OsStr::new(name), &self.trust(), max)
            .map(Some)
            .map_err(|why| refuse(&shown, why.to_string()))
    }

    /// The pointer, read once. `None` when the store has none yet.
    pub fn read_pointer(&self, root: &File) -> Result<Option<Pointer>, StoreError> {
        match self.read_in(root, POINTER_FILE, POINTER_FILE, MAX_POINTER_BYTES)? {
            Some(bytes) => Pointer::parse(&bytes)
                .map(Some)
                .map_err(StoreError::BadPointer),
            None => Ok(None),
        }
    }

    /// `status.json`, read once: what the last admission did. `None` when
    /// there is none yet. Read-only, for the commands that show it.
    pub fn read_status(&self, root: &File) -> Result<Option<CatalogStatus>, StoreError> {
        let Some(bytes) = self.read_in(root, STATUS_FILE, STATUS_FILE, MAX_STATUS_BYTES)? else {
            return Ok(None);
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| refuse(&self.shown(STATUS_FILE), format!("not a status: {error}")))
    }

    /// The folder of the series `serial` of `signer`, opened and checked,
    /// with the name it was found under. `None` when the series is not
    /// there.
    ///
    /// A folder written by the first version, named by the serial alone, is
    /// read when the one named by the signer is not there: it is the series
    /// of whichever signer was active then, and nothing here has to know
    /// which, because the caller checks the index against the digest of the
    /// pointer and the signature against the signer the pointer names. It is
    /// not migrated by a copy: the next admission publishes its series under
    /// the new name, and the cleanup removes the old folder as it removes any
    /// other series that is no longer needed.
    pub fn open_series(
        &self,
        root: &File,
        signer: &Signer,
        serial: u64,
    ) -> Result<Option<(File, SeriesDir)>, StoreError> {
        let Some(series) = self.open_sub(root, SERIES_DIR, SERIES_DIR)? else {
            return Ok(None);
        };
        for dir in [SeriesDir::of(signer, serial), SeriesDir::Legacy(serial)] {
            let name = dir.name();
            let label = format!("{SERIES_DIR}/{name}");
            if let Some(open) = self.open_sub(&series, &name, &label)? {
                return Ok(Some((open, dir)));
            }
        }
        Ok(None)
    }

    /// The index and the signature of the open series folder `series`, which
    /// is `dir`, each read once and bounded.
    pub fn read_series(
        &self,
        series: &File,
        dir: &SeriesDir,
    ) -> Result<(Vec<u8>, Vec<u8>), StoreError> {
        let label = format!("{SERIES_DIR}/{}", dir.name());
        let missing = |name: &str| refuse(&self.shown(&format!("{label}/{name}")), "missing");
        let index = self
            .read_in(series, INDEX_FILE, &label, MAX_INDEX_BYTES as u64)?
            .ok_or_else(|| missing(INDEX_FILE))?;
        let signature = self
            .read_in(series, SIGNATURE_FILE, &label, SIGNATURE_CAP as u64)?
            .ok_or_else(|| missing(SIGNATURE_FILE))?;
        Ok((index, signature))
    }

    /// The object `digest`, at most `max` bytes, read once. The bytes are
    /// not hashed here: the caller checks them against what it expected.
    pub fn read_object(
        &self,
        root: &File,
        digest: &Digest,
        max: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(objects) = self.open_sub(root, OBJECTS_DIR, OBJECTS_DIR)? else {
            return Ok(None);
        };
        let name = digest.to_string();
        self.read_in(&objects, &name, &format!("{OBJECTS_DIR}/{name}"), max)
    }

    /// How many bytes the files of the store hold.
    pub fn size(&self, root: &File) -> Result<u64, StoreError> {
        let shown = self.root.display().to_string();
        tree_bytes(root, 0).map_err(failed(&shown, "measuring the store"))
    }

    /// Starts a new series: its work area, empty, and the room it may fill.
    pub fn begin(&self, root: &File, _lock: &StoreLock) -> Result<Staging, StoreError> {
        let objects = self.ensure_sub(root, OBJECTS_DIR)?;
        let series = self.ensure_sub(root, SERIES_DIR)?;
        let used = self.size(root)?;
        Staging::create(root, objects, series, used, self.max_bytes)
    }

    /// Publishes `staging` as the series of `pointer`, and makes `pointer`
    /// the pointer: the objects first, then the series folder whole, then
    /// the pointer by one rename. `previous` is the pointer being replaced.
    ///
    /// A series folder of that signer and number that is already there and
    /// that `previous` does not name is the leftover of a cut admission: it is
    /// removed, if no reader holds it, and the publication tried again. One
    /// that `previous` names is never touched.
    pub fn publish(
        &self,
        root: &File,
        _lock: &StoreLock,
        staging: Staging,
        previous: Option<&Pointer>,
        pointer: &Pointer,
    ) -> Result<(), StoreError> {
        let name = SeriesDir::of(&pointer.anchor, pointer.serial).name();
        let label = format!("{SERIES_DIR}/{name}");
        let shown = self.shown(&label);
        staging
            .seal()
            .map_err(failed(&shown, "syncing the work area"))?;
        for digest in &staging.staged {
            let object = digest.to_string();
            let from = at(&staging.objects, &object);
            let to = at(&staging.shared_objects, &object);
            match rename_noreplace(&from, &to) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(failed(&shown, "publishing an object")(e)),
            }
        }
        staging
            .shared_objects
            .sync_all()
            .map_err(failed(&shown, "syncing the objects"))?;

        let from = at(&staging.area, WORK_SERIES);
        let to = at(&staging.shared_series, &name);
        match rename_noreplace(&from, &to) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if previous.is_some_and(|held| {
                    held.anchor == pointer.anchor && held.serial == pointer.serial
                }) {
                    return Err(refuse(&shown, "it is the series the pointer names"));
                }
                if !self.remove_series(&staging.shared_series, &name)? {
                    return Err(refuse(&shown, "a leftover of a cut is held by a reader"));
                }
                rename_noreplace(&from, &to).map_err(failed(&shown, "publishing the series"))?;
            }
            Err(e) => return Err(failed(&shown, "publishing the series")(e)),
        }
        staging
            .shared_series
            .sync_all()
            .map_err(failed(&shown, "syncing the series"))?;
        root.sync_all()
            .map_err(failed(&shown, "syncing the store"))?;

        let bytes = pointer.to_bytes()?;
        replace_file(root, POINTER_FILE, &bytes)
            .map_err(failed(&self.shown(POINTER_FILE), "replacing the pointer"))
    }

    /// Replaces `status.json`.
    pub fn write_status(
        &self,
        root: &File,
        _lock: &StoreLock,
        status: &CatalogStatus,
    ) -> Result<(), StoreError> {
        let mut bytes = serde_json::to_vec(status)?;
        bytes.push(b'\n');
        replace_file(root, STATUS_FILE, &bytes)
            .map_err(failed(&self.shown(STATUS_FILE), "replacing the status"))
    }

    /// Removes the series `name` of the open folder `series`, unless a
    /// reader holds it: `false` then, and nothing is touched.
    fn remove_series(&self, series: &File, name: &str) -> Result<bool, StoreError> {
        let shown = self.shown(&format!("{SERIES_DIR}/{name}"));
        let dir = open_dir(&at(series, name)).map_err(failed(&shown, "opening the series"))?;
        let Some(_held) = SeriesLock::exclusive(&dir) else {
            return Ok(false);
        };
        remove_any(series, name).map_err(failed(&shown, "removing the series"))?;
        Ok(true)
    }

    /// The digests the series in `kept` cite: each manifest the index names
    /// and each file those list. A manifest that is not in the store is a
    /// version of another edition, never fetched: it cites nothing. `None`
    /// when an index or a manifest that is there cannot be read or parsed: a
    /// store that cannot say what it needs must not remove anything on that
    /// account.
    fn cited(
        &self,
        root: &File,
        series: Option<&File>,
        kept: &[SeriesDir],
    ) -> Option<BTreeSet<Digest>> {
        let mut found = BTreeSet::new();
        for dir in kept {
            let name = dir.name();
            let dir = self.open_sub(series?, &name, &name).ok()??;
            let bytes = self
                .read_in(&dir, INDEX_FILE, &name, MAX_INDEX_BYTES as u64)
                .ok()??;
            let index = parse_index(&bytes).ok()?;
            for droplet in &index.droplets {
                for version in &droplet.versions {
                    found.insert(version.manifest.clone());
                    let held = self
                        .read_object(root, &version.manifest, MAX_MANIFEST_BYTES as u64)
                        .ok()?;
                    // A version of another edition was never fetched: it has
                    // no manifest here and nothing more to cite.
                    let Some(manifest) = held else { continue };
                    let manifest = parse_manifest(&manifest).ok()?;
                    found.extend(manifest.files.iter().map(|file| file.sha256.clone()));
                }
            }
        }
        Some(found)
    }

    /// Removes what the store no longer needs, under the lock:
    ///
    /// - every work area and half-written file a cut admission left;
    /// - every series but the one the pointer names and the ones of the most
    ///   recent serial below it, skipping those a reader holds. Two signers
    ///   may each have issued that serial, and nothing says which of them
    ///   matters more, so each one is kept. With no pointer, none is kept: a
    ///   series no pointer names is a leftover;
    /// - every object that no kept series cites and that is not in `pinned`,
    ///   the digests the caller needs to keep (the next lots pass the ones
    ///   of the droplets applied from the catalogue). When a kept series
    ///   cannot be read, no object is removed.
    pub fn cleanup(
        &self,
        root: &File,
        lock: &StoreLock,
        pinned: &[Digest],
    ) -> Result<Cleaned, StoreError> {
        self.clean(root, lock, Some(pinned))
    }

    /// [`Store::cleanup`] for a caller that cannot say which digests it
    /// needs to keep, because what it keeps them for could not be read: the
    /// work areas and the old series go as always, and no object is removed.
    /// Keeping an object that is no longer needed costs room until the next
    /// pass; removing one that a droplet applied from the catalogue still
    /// needs would leave that droplet without the copy it is repaired from.
    pub fn cleanup_keeping_every_object(
        &self,
        root: &File,
        lock: &StoreLock,
    ) -> Result<Cleaned, StoreError> {
        self.clean(root, lock, None)
    }

    /// The cleanup; `pinned` is `None` when no object may be removed.
    fn clean(
        &self,
        root: &File,
        _lock: &StoreLock,
        pinned: Option<&[Digest]>,
    ) -> Result<Cleaned, StoreError> {
        let shown = self.root.display().to_string();
        let mut done = Cleaned::default();
        for name in list_dir(root).map_err(failed(&shown, "listing the store"))? {
            let Some(text) = name.to_str() else { continue };
            if is_random_name(WORK_PREFIX, text) {
                remove_any(root, text).map_err(failed(&self.shown(text), "removing a leftover"))?;
                done.work += 1;
            }
        }
        let pointer = self.read_pointer(root)?;
        let series = self.open_sub(root, SERIES_DIR, SERIES_DIR)?;
        let mut present: Vec<SeriesDir> = Vec::new();
        if let Some(dir) = &series {
            let names = list_dir(dir).map_err(failed(&shown, "listing the series"))?;
            present.extend(
                names
                    .iter()
                    .filter_map(|n| n.to_str())
                    .filter_map(SeriesDir::parse),
            );
        }
        present.sort_unstable_by_key(|dir| std::cmp::Reverse(dir.serial()));
        // The most recent serial below the current one. Every series of that
        // serial is kept, whoever signed it: picking one of them by the
        // number alone would depend on the order the folders were listed in.
        let before = pointer.as_ref().and_then(|held| {
            present
                .iter()
                .map(SeriesDir::serial)
                .find(|serial| *serial < held.serial)
        });
        let mut kept: Vec<SeriesDir> = Vec::new();
        for dir in present {
            let current = pointer.as_ref().is_some_and(|held| dir.is_named_by(held));
            let wanted = current || Some(dir.serial()) == before;
            let removed = match &series {
                Some(parent) if !wanted => self.remove_series(parent, &dir.name())?,
                _ => false,
            };
            if removed {
                done.series += 1;
            } else {
                kept.push(dir);
            }
        }

        let cited = pinned.and_then(|pinned| {
            let mut cited = self.cited(root, series.as_ref(), &kept)?;
            cited.extend(pinned.iter().cloned());
            Some(cited)
        });
        if let Some(cited) = cited {
            if let Some(objects) = self.open_sub(root, OBJECTS_DIR, OBJECTS_DIR)? {
                let names = list_dir(&objects).map_err(failed(&shown, "listing the objects"))?;
                for name in names {
                    let Some(text) = name.to_str() else { continue };
                    let Ok(digest) = Digest::parse(text) else {
                        continue;
                    };
                    if !cited.contains(&digest) && fs::remove_file(at(&objects, text)).is_ok() {
                        done.objects += 1;
                    }
                }
                objects
                    .sync_all()
                    .map_err(failed(&shown, "syncing the objects"))?;
            }
        }
        root.sync_all()
            .map_err(failed(&shown, "syncing the store"))?;
        Ok(done)
    }
}

/// The folder of one series in the store.
///
/// A serial is only unique among the indexes of one signer: the official
/// signer and a local one may each issue the same number, and a folder named
/// by the number alone would let one replace the other. The folder is
/// therefore named by the signer, then the serial: `official-1790000100`, or
/// `local-dev-1790000100` for the local anchor `dev` (the name of a local
/// anchor holds no more than lowercase letters, digits and dashes, and a
/// serial holds no dash, so the last dash always separates them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeriesDir {
    /// A folder named by the serial alone, as the first version of the store
    /// wrote it. It is read, never written, and the cleanup removes it once
    /// it is no longer one of the two series that are kept.
    Legacy(u64),
    /// The series `serial` of the signer.
    Signed(Signer, u64),
}

impl SeriesDir {
    /// The folder of the series `serial` of `signer`.
    pub fn of(signer: &Signer, serial: u64) -> Self {
        Self::Signed(signer.clone(), serial)
    }

    /// The name of the folder. A serial is written in decimal.
    pub fn name(&self) -> String {
        match self {
            Self::Legacy(serial) => serial.to_string(),
            Self::Signed(Signer::Hyprnux, serial) => format!("official-{serial}"),
            Self::Signed(Signer::Local(name), serial) => format!("local-{name}-{serial}"),
        }
    }

    /// The folder a name stands for, when the name is exactly what
    /// [`SeriesDir::name`] writes: a canonical decimal serial (no sign, no
    /// leading zero), after nothing or after a signer and a dash. Any other
    /// name is not a series of this store.
    pub fn parse(name: &str) -> Option<Self> {
        let canonical = |text: &str| {
            let serial: u64 = text.parse().ok()?;
            (serial.to_string() == text).then_some(serial)
        };
        if let Some(serial) = canonical(name) {
            return Some(Self::Legacy(serial));
        }
        let (signer, serial) = name.rsplit_once('-')?;
        let serial = canonical(serial)?;
        if signer == "official" {
            return Some(Self::Signed(Signer::Hyprnux, serial));
        }
        let local = LocalAnchorName::parse(signer.strip_prefix("local-")?).ok()?;
        Some(Self::Signed(Signer::Local(local), serial))
    }

    /// The serial of the series.
    pub fn serial(&self) -> u64 {
        match self {
            Self::Legacy(serial) | Self::Signed(_, serial) => *serial,
        }
    }

    /// Whether this folder is the one `pointer` names. A folder named by the
    /// serial alone stands for the signer the pointer names, as
    /// [`Store::open_series`] reads it.
    fn is_named_by(&self, pointer: &Pointer) -> bool {
        match self {
            Self::Legacy(serial) => *serial == pointer.serial,
            Self::Signed(signer, serial) => *signer == pointer.anchor && *serial == pointer.serial,
        }
    }
}

/// A series being built: a work area in the root of the store, with the
/// folder the series will be and the folder of its objects. Whatever the
/// way it ends, dropping it removes the work area; a process that is cut
/// leaves it for the next cleanup.
#[derive(Debug)]
pub struct Staging {
    root: File,
    name: String,
    area: File,
    series: File,
    objects: File,
    shared_series: File,
    shared_objects: File,
    bytes: u64,
    limit: u64,
    staged: BTreeSet<Digest>,
}

impl Staging {
    fn create(
        root: &File,
        shared_objects: File,
        shared_series: File,
        used: u64,
        limit: u64,
    ) -> Result<Self, StoreError> {
        let name = random_name(WORK_PREFIX).map_err(failed(WORK_PREFIX, "naming the work area"))?;
        let area = make_dir_in(root, &name).map_err(failed(&name, "creating the work area"))?;
        let series =
            make_dir_in(&area, WORK_SERIES).map_err(failed(&name, "creating the series folder"))?;
        let objects = make_dir_in(&area, WORK_OBJECTS)
            .map_err(failed(&name, "creating the objects folder"))?;
        let root = root
            .try_clone()
            .map_err(failed(&name, "duplicating the descriptor of the store"))?;
        Ok(Self {
            root,
            name,
            area,
            series,
            objects,
            shared_series,
            shared_objects,
            bytes: used,
            limit,
            staged: BTreeSet::new(),
        })
    }

    /// Counts `len` more bytes against the cap.
    fn charge(&mut self, len: usize) -> Result<(), StoreError> {
        let len = u64::try_from(len).unwrap_or(u64::MAX);
        let total = self.bytes.saturating_add(len);
        if total > self.limit {
            return Err(StoreError::Full { max: self.limit });
        }
        self.bytes = total;
        Ok(())
    }

    /// Stages the object `digest`, whose bytes the caller checked. One the
    /// store holds already, or that is staged already, is left as it is and
    /// costs nothing.
    pub fn put_object(&mut self, digest: &Digest, bytes: &[u8]) -> Result<(), StoreError> {
        let name = digest.to_string();
        if self.staged.contains(digest)
            || fs::symlink_metadata(at(&self.shared_objects, &name)).is_ok()
        {
            return Ok(());
        }
        self.charge(bytes.len())?;
        write_file_in(&self.objects, &name, bytes).map_err(failed(&name, "writing an object"))?;
        self.staged.insert(digest.clone());
        Ok(())
    }

    /// Stages the index of the series and its signature.
    pub fn put_index(&mut self, index: &[u8], signature: &[u8]) -> Result<(), StoreError> {
        self.charge(index.len())?;
        self.charge(signature.len())?;
        write_file_in(&self.series, INDEX_FILE, index)
            .map_err(failed(INDEX_FILE, "writing the index"))?;
        write_file_in(&self.series, SIGNATURE_FILE, signature)
            .map_err(failed(SIGNATURE_FILE, "writing the signature"))
    }

    /// Syncs the folders of the work area, so that what is renamed out of it
    /// is already on disk.
    fn seal(&self) -> io::Result<()> {
        self.series.sync_all()?;
        self.objects.sync_all()?;
        self.area.sync_all()
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = remove_any(&self.root, &self.name);
    }
}

/// Makes the folder `name` in `parent`, `0755` whatever the umask says, and
/// opens it.
fn make_dir_in(parent: &File, name: &str) -> io::Result<File> {
    let path = at(parent, name);
    DirBuilder::new().mode(DIR_MODE).create(&path)?;
    let dir = open_dir(&path)?;
    dir.set_permissions(Permissions::from_mode(DIR_MODE))?;
    Ok(dir)
}

/// Writes `bytes` to a new file `name` of `dir`: `O_EXCL`, no link followed,
/// not inherited by a child, mode `0644` set on the descriptor so that the
/// umask does not matter, synced.
fn write_file_in(dir: &File, name: &str, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(at(dir, name))?;
    file.set_permissions(Permissions::from_mode(FILE_MODE))?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Replaces the file `name` of `dir` with `bytes`: a new name in the same
/// folder, synced, moved over the old one by one rename, the folder synced.
/// A reader sees the old file or the new one, never half of one.
fn replace_file(dir: &File, name: &str, bytes: &[u8]) -> io::Result<()> {
    let temp = random_name(WORK_PREFIX)?;
    let moved =
        write_file_in(dir, &temp, bytes).and_then(|()| fs::rename(at(dir, &temp), at(dir, name)));
    if moved.is_err() {
        let _ = fs::remove_file(at(dir, &temp));
    }
    moved?;
    dir.sync_all()
}

/// The names in the open folder `dir`.
fn list_dir(dir: &File) -> io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))? {
        names.push(entry?.file_name());
    }
    Ok(names)
}

/// Removes the entry `name` of `parent`: a file or a link is unlinked, never
/// followed, and a folder is emptied first.
fn remove_any(parent: &File, name: &str) -> io::Result<()> {
    remove_entry(parent, OsStr::new(name), 0)
}

fn remove_entry(parent: &File, name: &OsStr, depth: usize) -> io::Result<()> {
    let path = at_os(parent, name);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !meta.is_dir() {
        return fs::remove_file(&path);
    }
    if depth >= MAX_REMOVE_DEPTH {
        return Err(io::Error::other("the folders are nested too deeply"));
    }
    let dir = open_dir(&path)?;
    for child in list_dir(&dir)? {
        remove_entry(&dir, &child, depth + 1)?;
    }
    fs::remove_dir(&path)
}

/// The bytes of every file under the open folder `dir`.
fn tree_bytes(dir: &File, depth: usize) -> io::Result<u64> {
    let mut total = 0u64;
    for name in list_dir(dir)? {
        let path = at_os(dir, &name);
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_dir() {
            total = total.saturating_add(meta.len());
        } else if depth < MAX_REMOVE_DEPTH {
            total = total.saturating_add(tree_bytes(&open_dir(&path)?, depth + 1)?);
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::admit::test_support::{admitted, Bench};
    use std::os::unix::fs::symlink;

    fn bench() -> Bench {
        Bench::new("store-")
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut found: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        found.sort();
        found
    }

    fn digest(seed: &str) -> Digest {
        Digest::of(seed.as_bytes())
    }

    /// A pointer for the series `serial` of `signer`, with nothing kept.
    fn pointer(signer: Signer, serial: u64) -> Pointer {
        let mut floors = BTreeMap::new();
        floors.insert(signer.to_string(), serial);
        Pointer {
            anchor: signer,
            serial,
            sha256: digest("index"),
            withdrawn: Vec::new(),
            floors,
        }
    }

    fn retained(signer: Signer, name: &str, below: Option<u32>) -> Retained {
        Retained {
            signer,
            name: DropletName::new(name.to_string()).unwrap(),
            below,
            reason: WithdrawalReason::Broken,
            note: Some("It corrupts the tuning file.".to_string()),
            replaced_by: None,
        }
    }

    fn local(name: &str) -> Signer {
        Signer::parse(&format!("local:{name}")).unwrap()
    }

    #[test]
    fn test_series_names_say_the_signer_and_a_canonical_decimal() {
        let official = SeriesDir::of(&Signer::Hyprnux, 1_790_000_000);
        assert_eq!(official.name(), "official-1790000000");
        let dev = SeriesDir::of(&local("dev-1"), 1_790_000_000);
        assert_eq!(dev.name(), "local-dev-1-1790000000");
        for dir in [
            official,
            dev,
            SeriesDir::of(&local("official"), 0),
            SeriesDir::Legacy(1_790_000_000),
        ] {
            assert_eq!(SeriesDir::parse(&dir.name()), Some(dir.clone()), "{dir:?}");
        }
        // Two signers with the same serial never share a folder.
        let first = SeriesDir::of(&Signer::Hyprnux, 7);
        let second = SeriesDir::of(&local("dev"), 7);
        assert_ne!(first.name(), second.name());
        assert_ne!(first.name(), SeriesDir::Legacy(7).name());
        // The name of the first version, the serial alone, is still read.
        assert_eq!(
            SeriesDir::parse("1790000000"),
            Some(SeriesDir::Legacy(1_790_000_000))
        );
        assert_eq!(SeriesDir::parse("0"), Some(SeriesDir::Legacy(0)));
        for bad in [
            "",
            "01",
            "+1",
            "-1",
            "1 ",
            "0x1",
            "1e3",
            "99999999999999999999",
            "official",
            "official-",
            "official-01",
            "official--1",
            "official-+1",
            "official-1-1",
            "hyprnux-1",
            "local-1",
            "local--1",
            "local-Dev-1",
            "local-dev",
            "local-dev-",
            "local-dev-01",
            "local-a b-1",
            "dev-1",
        ] {
            assert_eq!(SeriesDir::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn test_pointer_is_written_and_read_back() {
        let mut held = pointer(Signer::Hyprnux, 1_790_000_100);
        held.withdrawn = vec![
            retained(Signer::Hyprnux, "old-thing", Some(3)),
            retained(local("dev"), "dev-thing", None),
        ];
        held.withdrawn[1].replaced_by = Some(DropletName::new("better".to_string()).unwrap());
        held.floors.insert("local:dev".to_string(), 1_790_000_050);
        let bytes = held.to_bytes().unwrap();
        assert_eq!(bytes.last(), Some(&b'\n'));
        assert_eq!(Pointer::parse(&bytes).unwrap(), held);
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("\"version\":1"), "{text}");
        assert!(text.contains("\"signer\":\"local:dev\""), "{text}");
        assert!(text.contains("\"replacedBy\":\"better\""), "{text}");
    }

    #[test]
    fn test_pointer_is_the_one_point_of_validation() {
        let good = pointer(Signer::Hyprnux, 1_790_000_100);
        let text = String::from_utf8(good.to_bytes().unwrap()).unwrap();
        assert!(Pointer::parse(text.as_bytes()).is_ok());
        let digest = good.sha256.to_string();
        let bad = [
            text.replace("\"version\":1", "\"version\":2"),
            text.replace("\"anchor\":\"hyprnux\"", "\"anchor\":\"Hyprnux\""),
            text.replace("\"anchor\":\"hyprnux\"", "\"anchor\":\"local:\""),
            text.replace(&digest, "ABC"),
            text.replace("\"withdrawn\":[]", "\"withdrawn\":[],\"extra\":1"),
            text.replace("\"floors\":{\"hyprnux\":1790000100}", "\"floors\":{}"),
            text.replace("1790000100}", "1790000099}"),
            text.replace("\"hyprnux\":1790000100", "\"hyprnux\":1790000100,\"x\":1"),
            text.replace("\"withdrawn\":[]", "\"withdrawn\":[{\"signer\":\"x\"}]"),
            String::new(),
            "[]".to_string(),
        ];
        for text in bad {
            assert!(Pointer::parse(text.as_bytes()).is_err(), "{text}");
        }
        let long = format!(
            "\"withdrawn\":[{{\"signer\":\"hyprnux\",\"name\":\"a\",\"reason\":\"other\",\
             \"note\":\"{}\"}}]",
            "n".repeat(MAX_NOTE_CHARS + 1)
        );
        let text = text.replace("\"withdrawn\":[]", &long);
        assert!(Pointer::parse(text.as_bytes()).is_err());
    }

    // The note of a kept withdrawal is shown on a terminal, so a pointer that
    // holds a control character in one is refused like a pointer that is too
    // long, wherever it came from.
    #[test]
    fn test_pointer_refuses_a_note_with_a_control_character() {
        let mut held = pointer(Signer::Hyprnux, 1_790_000_100);
        held.withdrawn = vec![retained(Signer::Hyprnux, "thing", None)];
        assert!(Pointer::parse(&held.to_bytes().unwrap()).is_ok());
        held.withdrawn[0].note = Some("\u{1b}[2Jgone".to_string());
        assert!(Pointer::parse(&held.to_bytes().unwrap()).is_err());
    }

    #[test]
    fn test_pointer_refuses_too_many_withdrawals_and_floors() {
        let mut held = pointer(Signer::Hyprnux, 1_790_000_100);
        held.withdrawn = (0..=MAX_RETAINED)
            .map(|n| retained(Signer::Hyprnux, &format!("thing-{n}"), None))
            .collect();
        assert!(Pointer::parse(&held.to_bytes().unwrap()).is_err());
        held.withdrawn.clear();
        for n in 0..MAX_FLOORS {
            held.floors.insert(format!("local:dev-{n}"), 5);
        }
        assert_eq!(held.floors.len(), MAX_FLOORS + 1);
        assert!(Pointer::parse(&held.to_bytes().unwrap()).is_err());
    }

    #[test]
    fn test_held_floor_is_the_kept_floor_or_the_active_series() {
        let mut held = pointer(Signer::Hyprnux, 200);
        held.floors.insert("local:dev".to_string(), 90);
        assert_eq!(held.held_floor(&Signer::Hyprnux), 200);
        assert_eq!(held.held_floor(&local("dev")), 90);
        assert_eq!(held.held_floor(&local("other")), 0);
        let mut odd = pointer(local("dev"), 300);
        odd.floors.insert("local:dev".to_string(), 250);
        assert_eq!(odd.held_floor(&local("dev")), 300);
    }

    #[test]
    fn test_outcome_words_are_the_closed_vocabulary() {
        let all = [
            Outcome::Admitted,
            Outcome::Unchanged,
            Outcome::Unreachable,
            Outcome::HttpError,
            Outcome::TooLarge,
            Outcome::BadSignature,
            Outcome::Off,
            Outcome::FetchFailed,
            Outcome::Invalid,
            Outcome::NoAnchor,
            Outcome::Stale,
            Outcome::Clock,
            Outcome::LocalNotChosen,
            Outcome::BelowFloor,
            Outcome::BadFiles,
            Outcome::StoreFull,
            Outcome::StoreError,
        ];
        for outcome in all {
            let json = serde_json::to_string(&outcome).unwrap();
            assert_eq!(json, format!("\"{}\"", outcome.as_str()));
            let back: Outcome = serde_json::from_str(&json).unwrap();
            assert_eq!(back, outcome);
        }
        assert_eq!(all.len(), 17);
        assert_eq!(Outcome::LocalNotChosen.as_str(), "local-not-chosen");
    }

    #[test]
    fn test_withdrawals_of_a_local_signer_reach_only_its_own_droplets() {
        let name = DropletName::new("thing".to_string()).unwrap();
        let official = retained(Signer::Hyprnux, "thing", Some(3));
        let dev = retained(local("dev"), "thing", None);
        let packaged = Origin::Package;
        let from_dev = Origin::Catalog(local("dev"));
        let from_other = Origin::Catalog(local("other"));
        let from_official = Origin::Catalog(Signer::Hyprnux);
        for origin in [&packaged, &from_dev, &from_other, &from_official] {
            assert!(official.applies_to(&name, 2, origin));
            assert!(!official.applies_to(&name, 3, origin));
        }
        assert!(dev.applies_to(&name, 9, &from_dev));
        assert!(!dev.applies_to(&name, 9, &packaged));
        assert!(!dev.applies_to(&name, 9, &from_other));
        assert!(!dev.applies_to(&name, 9, &from_official));
        let other_name = DropletName::new("other".to_string()).unwrap();
        assert!(!dev.applies_to(&other_name, 1, &from_dev));
        assert!(dev.hits(&name, 9) && !dev.hits(&other_name, 9));
    }

    #[test]
    fn test_reaches_ignores_the_droplet_and_the_withdrawal_converts_back() {
        let official = retained(Signer::Hyprnux, "thing", Some(3));
        let dev = retained(local("dev"), "thing", None);
        let from_dev = Origin::Catalog(local("dev"));
        assert!(official.reaches(&Origin::Package));
        assert!(official.reaches(&from_dev));
        assert!(dev.reaches(&from_dev));
        assert!(!dev.reaches(&Origin::Package));
        assert!(!dev.reaches(&Origin::Catalog(Signer::Hyprnux)));
        // What an index would list: same droplet, bound, reason and text.
        let listed = official.to_withdrawal();
        assert_eq!(listed.name, official.name);
        assert_eq!(listed.below, Some(3));
        assert_eq!(listed.reason, official.reason);
        assert_eq!(listed.note, official.note);
        assert_eq!(listed.replaced_by, official.replaced_by);
        assert_eq!(Retained::from_index(&Signer::Hyprnux, &listed), official);
    }

    #[test]
    fn test_store_is_made_0755_whatever_the_umask() {
        let bench = bench();
        assert!(bench.store.open().unwrap().is_none());
        let root = bench.store.ensure().unwrap();
        let meta = root.metadata().unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o755);
        assert_eq!(meta.uid(), bench.uid);
        // Again: the folder is used as it is.
        bench.store.ensure().unwrap();
        assert!(bench.store.open().unwrap().is_some());
    }

    #[test]
    fn test_store_root_that_is_a_link_or_not_clean_is_refused() {
        let bench = bench();
        let real = bench.tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::set_permissions(&real, Permissions::from_mode(0o755)).unwrap();
        let link = bench.tmp.path().join("link");
        symlink(&real, &link).unwrap();
        let linked = Store::new(link, bench.uid);
        assert!(matches!(linked.open(), Err(StoreError::Refused { .. })));
        assert!(matches!(linked.ensure(), Err(StoreError::Refused { .. })));
        for mode in [0o775, 0o757, 0o777] {
            fs::set_permissions(&real, Permissions::from_mode(mode)).unwrap();
            let store = Store::new(real.clone(), bench.uid);
            match store.open() {
                Err(StoreError::Refused { why, .. }) => {
                    assert!(why.contains("must not write"), "{why}");
                }
                other => panic!("{mode:o}: {other:?}"),
            }
        }
        fs::set_permissions(&real, Permissions::from_mode(0o755)).unwrap();
        let stranger = Store::new(real, bench.uid + 1);
        match stranger.open() {
            Err(StoreError::Refused { why, .. }) => assert!(why.contains("belongs to"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn test_writer_follows_no_link_and_creates_files_exclusively() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        let elsewhere = bench.tmp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let target = elsewhere.join("victim");
        fs::write(&target, b"untouched").unwrap();

        // A file name taken by a link is never written through.
        let link = bench.store.root().join("trap");
        symlink(&target, &link).unwrap();
        let error = write_file_in(&root, "trap", b"overwritten").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"untouched");
        // So is one taken by a file: nothing is ever replaced.
        fs::write(bench.store.root().join("taken"), b"first").unwrap();
        assert!(write_file_in(&root, "taken", b"second").is_err());
        assert_eq!(
            fs::read(bench.store.root().join("taken")).unwrap(),
            b"first"
        );

        // A folder of the store that is a link is refused, not entered.
        symlink(&elsewhere, bench.store.root().join(SERIES_DIR)).unwrap();
        let lock = bench.store.lock(&root).unwrap();
        assert!(matches!(
            bench.store.begin(&root, &lock),
            Err(StoreError::Refused { .. })
        ));
        assert_eq!(names(&elsewhere), ["victim"]);
        assert_eq!(fs::read(&target).unwrap(), b"untouched");
        // Nothing of the failed start is left to find.
        let work: Vec<String> = names(bench.store.root())
            .into_iter()
            .filter(|name| name.starts_with(WORK_PREFIX))
            .collect();
        assert!(work.is_empty(), "{work:?}");
    }

    #[test]
    fn test_files_and_folders_are_0644_and_0755_whatever_the_umask() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        // A hostile umask changes nothing. It is the whole process's, so it
        // is one that other tests running at the same time can live with:
        // the owner keeps every right.
        // SAFETY: umask has no precondition and cannot fail.
        let before = unsafe { libc::umask(0o077) };
        let dir = make_dir_in(&root, "folder");
        let written = write_file_in(&root, "file", b"bytes");
        // SAFETY: as above.
        unsafe { libc::umask(before) };
        dir.unwrap();
        written.unwrap();
        let folder = fs::metadata(bench.store.root().join("folder")).unwrap();
        let file = fs::metadata(bench.store.root().join("file")).unwrap();
        assert_eq!(folder.mode() & 0o7777, 0o755);
        assert_eq!(file.mode() & 0o7777, 0o644);
    }

    #[test]
    fn test_names_come_from_types_never_from_a_digest_that_is_not_one() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        let lock = bench.store.lock(&root).unwrap();
        let mut staging = bench.store.begin(&root, &lock).unwrap();
        let object = digest("object");
        staging.put_object(&object, b"object").unwrap();
        // Staged twice: one file.
        staging.put_object(&object, b"object").unwrap();
        staging.put_index(b"index", b"signature").unwrap();
        let area = bench.store.root().join(&staging.name);
        assert_eq!(names(&area), ["o", "s"]);
        assert_eq!(names(&area.join("o")), [object.to_string()]);
        assert_eq!(names(&area.join("s")), ["index.json", "index.json.sig"]);
        assert!(is_random_name(WORK_PREFIX, &staging.name));
        let total: usize = ["object", "index", "signature"]
            .iter()
            .map(|s| s.len())
            .sum();
        assert_eq!(staging.bytes, total as u64);
    }

    #[test]
    fn test_series_is_published_whole_and_the_pointer_replaced_by_one_rename() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        let lock = bench.store.lock(&root).unwrap();
        let mut staging = bench.store.begin(&root, &lock).unwrap();
        let object = digest("object");
        staging.put_object(&object, b"object").unwrap();
        staging.put_index(b"index", b"signature").unwrap();
        let area = bench.store.root().join(&staging.name);
        let next = pointer(Signer::Hyprnux, 1_790_000_100);
        bench
            .store
            .publish(&root, &lock, staging, None, &next)
            .unwrap();
        // The work area is gone; the store holds the new state only.
        assert!(!area.exists());
        let series = bench.store.root().join("series/official-1790000100");
        assert_eq!(fs::read(series.join("index.json")).unwrap(), b"index");
        assert_eq!(
            fs::read(series.join("index.json.sig")).unwrap(),
            b"signature"
        );
        let stored = bench.store.root().join(format!("objects/{object}"));
        assert_eq!(fs::read(stored).unwrap(), b"object");
        assert_eq!(bench.store.read_pointer(&root).unwrap(), Some(next));
        for entry in ["pointer.json", "series/official-1790000100/index.json"] {
            let mode = fs::metadata(bench.store.root().join(entry)).unwrap().mode();
            assert_eq!(mode & 0o7777, 0o644, "{entry}");
        }
        let meta = fs::metadata(&series).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o755);
        assert_eq!(
            names(bench.store.root()),
            [".lock", "objects", "pointer.json", "series"]
        );
    }

    #[test]
    fn test_series_published_twice_is_refused_and_a_leftover_is_replaced() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        let lock = bench.store.lock(&root).unwrap();
        let next = pointer(Signer::Hyprnux, 1_790_000_100);
        let publish = |bytes: &[u8], previous: Option<&Pointer>| {
            let mut staging = bench.store.begin(&root, &lock).unwrap();
            staging.put_index(bytes, b"signature").unwrap();
            bench.store.publish(&root, &lock, staging, previous, &next)
        };
        publish(b"first", None).unwrap();
        let series = bench
            .store
            .root()
            .join("series/official-1790000100/index.json");
        // The pointer names the series: it is never replaced.
        match publish(b"second", Some(&next)) {
            Err(StoreError::Refused { why, .. }) => assert!(why.contains("names"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(fs::read(&series).unwrap(), b"first");
        // No pointer names it: a leftover of a cut, replaced whole.
        publish(b"third", None).unwrap();
        assert_eq!(fs::read(&series).unwrap(), b"third");
        // A leftover that a reader holds is not touched.
        let (held, _) = bench
            .store
            .open_series(&root, &Signer::Hyprnux, 1_790_000_100)
            .unwrap()
            .unwrap();
        let reader = SeriesLock::shared(&held).unwrap();
        assert!(matches!(
            publish(b"fourth", None),
            Err(StoreError::Refused { .. })
        ));
        assert_eq!(fs::read(&series).unwrap(), b"third");
        drop(reader);
        publish(b"fifth", None).unwrap();
        assert_eq!(fs::read(&series).unwrap(), b"fifth");
    }

    // A serial is only unique among the indexes of one signer: a local
    // anchor that issues the serial the official signer issued has a folder of
    // its own, and the folder of the other is never replaced nor read for it.
    #[test]
    fn test_two_signers_with_one_serial_have_two_folders() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        let lock = bench.store.lock(&root).unwrap();
        let publish = |bytes: &[u8], next: &Pointer, previous: Option<&Pointer>| {
            let mut staging = bench.store.begin(&root, &lock).unwrap();
            staging.put_index(bytes, b"signature").unwrap();
            bench.store.publish(&root, &lock, staging, previous, next)
        };
        let serial = 1_790_000_100;
        let official_pointer = pointer(Signer::Hyprnux, serial);
        publish(b"official", &official_pointer, None).unwrap();
        let dev_pointer = pointer(local("dev"), serial);
        publish(b"dev", &dev_pointer, Some(&official_pointer)).unwrap();
        let series = bench.store.root().join("series");
        assert_eq!(
            names(&series),
            ["local-dev-1790000100", "official-1790000100"]
        );
        for (signer, text) in [(Signer::Hyprnux, "official"), (local("dev"), "dev")] {
            let (dir, found) = bench
                .store
                .open_series(&root, &signer, serial)
                .unwrap()
                .unwrap();
            assert_eq!(found, SeriesDir::of(&signer, serial));
            let (index, _) = bench.store.read_series(&dir, &found).unwrap();
            assert_eq!(index, text.as_bytes());
        }
        assert!(bench
            .store
            .open_series(&root, &local("other"), serial)
            .unwrap()
            .is_none());
        // The pointer names the series of the local signer: the folder of the
        // official one with the same serial is not the one it names.
        match publish(b"again", &dev_pointer, Some(&dev_pointer)) {
            Err(StoreError::Refused { why, .. }) => assert!(why.contains("names"), "{why}"),
            other => panic!("{other:?}"),
        }
        let done = bench.store.cleanup(&root, &lock, &[]).unwrap();
        assert_eq!(done.series, 1);
        assert_eq!(names(&series), ["local-dev-1790000100"]);
    }

    // Two signers may each have issued the serial just below the current one.
    // Both folders are kept, so the choice never depends on the order the
    // folders are listed in; the older serials go.
    #[test]
    fn test_cleanup_keeps_every_series_of_the_serial_before_the_current_one() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        let lock = bench.store.lock(&root).unwrap();
        let mut previous: Option<Pointer> = None;
        for (signer, serial) in [
            (Signer::Hyprnux, 1_790_000_100),
            (Signer::Hyprnux, 1_790_000_200),
            (local("dev"), 1_790_000_200),
            (Signer::Hyprnux, 1_790_000_300),
        ] {
            let next = pointer(signer, serial);
            let mut staging = bench.store.begin(&root, &lock).unwrap();
            staging.put_index(b"index", b"signature").unwrap();
            let held = previous.as_ref();
            bench
                .store
                .publish(&root, &lock, staging, held, &next)
                .unwrap();
            previous = Some(next);
        }
        let series = bench.store.root().join("series");
        assert_eq!(bench.store.cleanup(&root, &lock, &[]).unwrap().series, 1);
        assert_eq!(
            names(&series),
            [
                "local-dev-1790000200",
                "official-1790000200",
                "official-1790000300"
            ]
        );
    }

    // The first version named a folder by the serial alone. Such a folder is
    // still read, and the series that replace it are named by the signer: the
    // old folder is kept as the series before the current one, then removed.
    #[test]
    fn test_a_folder_named_by_the_serial_alone_is_still_read() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        let lock = bench.store.lock(&root).unwrap();
        let publish = |bytes: &[u8], next: &Pointer, previous: Option<&Pointer>| {
            let mut staging = bench.store.begin(&root, &lock).unwrap();
            staging.put_index(bytes, b"signature").unwrap();
            bench.store.publish(&root, &lock, staging, previous, next)
        };
        let old = pointer(Signer::Hyprnux, 1_790_000_100);
        publish(b"legacy", &old, None).unwrap();
        let series = bench.store.root().join("series");
        fs::rename(
            series.join("official-1790000100"),
            series.join("1790000100"),
        )
        .unwrap();
        let (dir, found) = bench
            .store
            .open_series(&root, &Signer::Hyprnux, 1_790_000_100)
            .unwrap()
            .unwrap();
        assert_eq!(found, SeriesDir::Legacy(1_790_000_100));
        assert_eq!(bench.store.read_series(&dir, &found).unwrap().0, b"legacy");
        drop(dir);
        assert_eq!(bench.store.cleanup(&root, &lock, &[]).unwrap().series, 0);
        assert_eq!(names(&series), ["1790000100"]);
        let next = pointer(Signer::Hyprnux, 1_790_000_200);
        publish(b"next", &next, Some(&old)).unwrap();
        assert_eq!(bench.store.cleanup(&root, &lock, &[]).unwrap().series, 0);
        assert_eq!(names(&series), ["1790000100", "official-1790000200"]);
        let last = pointer(Signer::Hyprnux, 1_790_000_300);
        publish(b"last", &last, Some(&next)).unwrap();
        assert_eq!(bench.store.cleanup(&root, &lock, &[]).unwrap().series, 1);
        assert_eq!(
            names(&series),
            ["official-1790000200", "official-1790000300"]
        );
    }

    #[test]
    fn test_series_move_never_replaces_a_folder() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        let first = bench.store.root().join("a");
        let second = bench.store.root().join("b");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        fs::write(second.join("kept"), b"kept").unwrap();
        let error = rename_noreplace(&first, &second).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(second.join("kept")).unwrap(), b"kept");
        assert!(first.is_dir());
        drop(root);
    }

    #[test]
    fn test_cut_admission_leaves_work_that_the_cleanup_removes() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        let lock = bench.store.lock(&root).unwrap();
        let mut staging = bench.store.begin(&root, &lock).unwrap();
        staging.put_object(&digest("object"), b"object").unwrap();
        staging.put_index(b"index", b"signature").unwrap();
        let work = staging.name.clone();
        // A process that dies runs no destructor: the area stays.
        std::mem::forget(staging);
        let half = format!("{WORK_PREFIX}{}", "0".repeat(32));
        fs::write(bench.store.root().join(&half), b"half a pointer").unwrap();
        // What is not a work area is none of the cleanup's business.
        fs::write(bench.store.root().join(".new-notmine"), b"mine").unwrap();
        assert!(bench.store.root().join(&work).is_dir());
        let done = bench.store.cleanup(&root, &lock, &[]).unwrap();
        assert_eq!(done.work, 2);
        assert!(!bench.store.root().join(&work).exists());
        assert!(!bench.store.root().join(&half).exists());
        assert!(bench.store.root().join(".new-notmine").exists());
    }

    #[test]
    fn test_dropped_staging_removes_its_work_area() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        let lock = bench.store.lock(&root).unwrap();
        let mut staging = bench.store.begin(&root, &lock).unwrap();
        staging.put_object(&digest("object"), b"object").unwrap();
        let area = bench.store.root().join(&staging.name);
        assert!(area.is_dir());
        drop(staging);
        assert!(!area.exists());
    }

    #[test]
    fn test_admission_lock_is_exclusive_and_not_on_the_folder() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        let first = bench.store.lock(&root).unwrap();
        assert!(matches!(bench.store.lock(&root), Err(StoreError::Busy)));
        // A lock on the readable folder itself does not keep admission out.
        let reader = bench.store.open().unwrap().unwrap();
        reader.lock().unwrap();
        drop(first);
        let again = bench.store.lock(&root).unwrap();
        drop(again);
        let meta = fs::metadata(bench.store.root().join(LOCK_FILE)).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o600);
    }

    #[test]
    fn test_lock_file_that_is_not_clean_is_refused() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        let path = bench.store.root().join(LOCK_FILE);
        let elsewhere = bench.tmp.path().join("elsewhere");
        fs::write(&elsewhere, b"").unwrap();
        fs::set_permissions(&elsewhere, Permissions::from_mode(0o600)).unwrap();
        symlink(&elsewhere, &path).unwrap();
        assert!(matches!(
            bench.store.lock(&root),
            Err(StoreError::Refused { .. })
        ));
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"").unwrap();
        for mode in [0o640, 0o604, 0o644, 0o666] {
            fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
            assert!(
                matches!(bench.store.lock(&root), Err(StoreError::Refused { .. })),
                "{mode:o}"
            );
        }
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&path, bench.tmp.path().join("second")).unwrap();
        assert!(matches!(
            bench.store.lock(&root),
            Err(StoreError::Refused { .. })
        ));
    }

    #[test]
    fn test_pointer_that_is_bad_is_an_error_and_one_that_is_missing_is_none() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        assert_eq!(bench.store.read_pointer(&root).unwrap(), None);
        let path = bench.store.root().join(POINTER_FILE);
        fs::write(&path, b"not a pointer").unwrap();
        assert!(matches!(
            bench.store.read_pointer(&root),
            Err(StoreError::BadPointer(_))
        ));
        fs::remove_file(&path).unwrap();
        let elsewhere = bench.tmp.path().join("elsewhere");
        fs::write(&elsewhere, b"{}").unwrap();
        symlink(&elsewhere, &path).unwrap();
        assert!(matches!(
            bench.store.read_pointer(&root),
            Err(StoreError::Refused { .. })
        ));
        fs::remove_file(&path).unwrap();
        fs::write(&path, vec![b' '; MAX_POINTER_BYTES as usize + 1]).unwrap();
        assert!(matches!(
            bench.store.read_pointer(&root),
            Err(StoreError::Refused { .. })
        ));
    }

    #[test]
    fn test_series_lock_is_shared_for_readers_and_exclusive_for_the_cleanup() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        make_dir_in(&root, "folder").unwrap();
        // A lock belongs to the open file description, and a copy of a
        // descriptor shares it: each holder opens the folder of its own, as a
        // reader and the cleanup do.
        let path = bench.store.root().join("folder");
        let open = || open_dir(&path).unwrap();
        let (one, two, three) = (open(), open(), open());
        let first = SeriesLock::shared(&one).unwrap();
        let second = SeriesLock::shared(&two).unwrap();
        assert!(SeriesLock::exclusive(&three).is_none());
        drop(first);
        assert!(SeriesLock::exclusive(&three).is_none());
        drop(second);
        let exclusive = SeriesLock::exclusive(&three).unwrap();
        assert!(SeriesLock::shared(&one).is_none());
        assert!(SeriesLock::exclusive(&two).is_none());
        drop(exclusive);
        assert!(SeriesLock::shared(&one).is_some());
    }

    #[test]
    fn test_store_over_its_cap_refuses_the_new_series() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        let small = bench.store.clone().with_max_bytes(10);
        let lock = small.lock(&root).unwrap();
        let mut staging = small.begin(&root, &lock).unwrap();
        staging.put_object(&digest("a"), b"123456").unwrap();
        assert!(matches!(
            staging.put_object(&digest("b"), b"12345"),
            Err(StoreError::Full { max: 10 })
        ));
        // An object already staged costs nothing the second time.
        staging.put_object(&digest("a"), b"123456").unwrap();
        // One the store holds already costs nothing either.
        assert!(matches!(
            staging.put_index(b"12345", b""),
            Err(StoreError::Full { .. })
        ));
    }

    #[test]
    fn test_size_counts_every_file_of_the_store() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        assert_eq!(bench.store.size(&root).unwrap(), 0);
        let lock = bench.store.lock(&root).unwrap();
        let mut staging = bench.store.begin(&root, &lock).unwrap();
        staging.put_object(&digest("a"), b"12345").unwrap();
        staging.put_index(b"123", b"12").unwrap();
        assert_eq!(bench.store.size(&root).unwrap(), 10);
    }

    #[test]
    fn test_cleanup_keeps_the_two_newest_series_and_what_they_cite() {
        let bench = bench();
        let mut keep = Vec::new();
        for (n, at) in [10, 20, 30, 40].into_iter().enumerate() {
            let done = admitted(&bench, n as u32 + 1, at, &[]);
            keep.push(done);
        }
        let root = bench.store.open().unwrap().unwrap();
        assert_eq!(
            names(&bench.store.root().join("series")),
            [official(admit_serial(30)), official(admit_serial(40))]
        );
        let pointer = bench.store.read_pointer(&root).unwrap().unwrap();
        assert_eq!(pointer.serial, admit_serial(40));
        // Only the objects of the two kept series remain: a manifest and
        // a droplet.yaml for each.
        let objects = names(&bench.store.root().join("objects"));
        assert_eq!(objects.len(), 4, "{objects:?}");
        for digest in &keep[2..] {
            for object in &digest.objects {
                assert!(objects.contains(&object.to_string()), "{object}");
            }
        }
        for digest in &keep[..2] {
            for object in &digest.objects {
                assert!(!objects.contains(&object.to_string()), "{object}");
            }
        }
    }

    fn admit_serial(at: i64) -> u64 {
        u64::try_from(crate::catalog::build::test_support::T0 + at).unwrap()
    }

    /// The folder the official signer's series `serial` is published under.
    fn official(serial: u64) -> String {
        SeriesDir::of(&Signer::Hyprnux, serial).name()
    }

    #[test]
    fn test_cleanup_keeps_pinned_digests() {
        let bench = bench();
        let first = admitted(&bench, 1, 10, &[]);
        let pinned = [first.objects[0].clone(), first.objects[1].clone()];
        for (n, at) in [(2, 20), (3, 30), (4, 40)] {
            admitted(&bench, n, at, &pinned);
        }
        let objects = names(&bench.store.root().join("objects"));
        for digest in &pinned {
            assert!(objects.contains(&digest.to_string()), "{digest}");
        }
        assert_eq!(objects.len(), 6, "{objects:?}");
        // Not pinned any more: gone at the next cleanup.
        let root = bench.store.open().unwrap().unwrap();
        let lock = bench.store.lock(&root).unwrap();
        let done = bench.store.cleanup(&root, &lock, &[]).unwrap();
        assert_eq!(done.objects, 2);
    }

    #[test]
    fn test_cleanup_skips_a_series_a_reader_holds() {
        let bench = bench();
        let first = admitted(&bench, 1, 10, &[]);
        admitted(&bench, 2, 20, &[]);
        let root = bench.store.open().unwrap().unwrap();
        let (old, _) = bench
            .store
            .open_series(&root, &Signer::Hyprnux, admit_serial(10))
            .unwrap()
            .unwrap();
        let reader = SeriesLock::shared(&old).unwrap();
        admitted(&bench, 3, 30, &[]);
        admitted(&bench, 4, 40, &[]);
        let series = names(&bench.store.root().join("series"));
        assert_eq!(
            series,
            [
                official(admit_serial(10)),
                official(admit_serial(30)),
                official(admit_serial(40))
            ]
        );
        // What the held series cites stays with it.
        let objects = names(&bench.store.root().join("objects"));
        for object in &first.objects {
            assert!(objects.contains(&object.to_string()), "{object}");
        }
        drop(reader);
        drop(old);
        let lock = bench.store.lock(&root).unwrap();
        let done = bench.store.cleanup(&root, &lock, &[]).unwrap();
        assert_eq!((done.series, done.objects), (1, 2));
    }

    #[test]
    fn test_cleanup_removes_every_series_when_no_pointer_names_one() {
        let bench = bench();
        admitted(&bench, 1, 10, &[]);
        let root = bench.store.open().unwrap().unwrap();
        fs::remove_file(bench.store.root().join(POINTER_FILE)).unwrap();
        let lock = bench.store.lock(&root).unwrap();
        let done = bench.store.cleanup(&root, &lock, &[]).unwrap();
        assert_eq!((done.series, done.objects), (1, 2));
        assert!(names(&bench.store.root().join("series")).is_empty());
        assert!(names(&bench.store.root().join("objects")).is_empty());
    }

    #[test]
    fn test_cleanup_removes_no_object_when_a_kept_series_cannot_be_read() {
        let bench = bench();
        admitted(&bench, 1, 10, &[]);
        let root = bench.store.open().unwrap().unwrap();
        let index = bench
            .store
            .root()
            .join(format!("series/{}/index.json", official(admit_serial(10))));
        fs::write(&index, b"broken").unwrap();
        let lock = bench.store.lock(&root).unwrap();
        let before = names(&bench.store.root().join("objects"));
        let done = bench.store.cleanup(&root, &lock, &[]).unwrap();
        assert_eq!(done.objects, 0);
        assert_eq!(names(&bench.store.root().join("objects")), before);
    }

    #[test]
    fn test_cleanup_keeping_every_object_removes_series_and_work_but_no_object() {
        let bench = bench();
        let first = admitted(&bench, 1, 10, &[]);
        for (n, at) in [(2, 20), (3, 30), (4, 40)] {
            admitted(&bench, n, at, &first.objects);
        }
        let root = bench.store.open().unwrap().unwrap();
        let half = format!("{WORK_PREFIX}{}", "0".repeat(32));
        fs::write(bench.store.root().join(&half), b"half a pointer").unwrap();
        let before = names(&bench.store.root().join("objects"));
        let lock = bench.store.lock(&root).unwrap();
        let done = bench
            .store
            .cleanup_keeping_every_object(&root, &lock)
            .unwrap();
        assert_eq!((done.work, done.series, done.objects), (1, 0, 0));
        assert_eq!(names(&bench.store.root().join("objects")), before);
        // The same store, cleaned with nothing pinned, does lose the objects
        // of the first series.
        assert_eq!(bench.store.cleanup(&root, &lock, &[]).unwrap().objects, 2);
    }

    #[test]
    fn test_cleanup_refuses_to_work_on_a_bad_pointer() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        fs::write(bench.store.root().join(POINTER_FILE), b"broken").unwrap();
        let lock = bench.store.lock(&root).unwrap();
        assert!(matches!(
            bench.store.cleanup(&root, &lock, &[]),
            Err(StoreError::BadPointer(_))
        ));
    }

    #[test]
    fn test_removal_never_follows_a_link() {
        let bench = bench();
        let root = bench.store.ensure().unwrap();
        let elsewhere = bench.tmp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join("victim"), b"safe").unwrap();
        let area = bench.store.root().join(".new-area");
        fs::create_dir(&area).unwrap();
        symlink(&elsewhere, area.join("link")).unwrap();
        remove_any(&root, ".new-area").unwrap();
        assert!(!area.exists());
        assert_eq!(fs::read(elsewhere.join("victim")).unwrap(), b"safe");
        // A name that is not there is nothing to do.
        remove_any(&root, "absent").unwrap();
    }
}

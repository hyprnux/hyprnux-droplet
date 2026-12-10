//! Admission: what root does with what the unprivileged fetch left behind.
//!
//! The fetch runs as a user that owns nothing, writes into a folder of its
//! own and says in one word how it went. Nothing it did counts: this module
//! reads the folder again as root, verifies everything on the bytes it reads,
//! and writes the store itself with names it builds from verified values.
//! The steps, in this order, each ending the pass at the first refusal:
//!
//! 1. the store is made if it is missing and its lock is taken, without
//!    waiting: a second admission finds it held and ends with
//!    [`AdmitError::Busy`];
//! 2. the pointer is read, because the floors live in it;
//! 3. the `result` line of the fetch folder is read. The words are the
//!    closed list of [`FetchResult`]; anything else, and a folder that
//!    cannot be read, is `fetch-failed`. Only `ok` goes on;
//! 4. the index and its signature are read, held and bounded, then checked
//!    by [`verify_index`] against the anchors: no anchor, a bad signature,
//!    a form that is wrong, an index out of its dates are each a refusal of
//!    their own. An index issued in the future is `clock`: it is tried again
//!    later and nothing, the floors included, is touched. An index signed by
//!    a local anchor that the administrator did not choose is
//!    `local-not-chosen`, and nothing is touched either (see below);
//! 5. the floor of the source (see below);
//! 6. every manifest and every file of the versions this edition is offered
//!    is read the same way, and its digest, its size and its place in the
//!    manifest are checked on the bytes read, which go to the work area as
//!    they come;
//! 7. the series is published and the pointer replaced (see
//!    [`super::store`]), `status.json` is written, its copy goes to the
//!    folder Settings watches, and the store is cleaned. Once the series is
//!    published it is admitted: a status or a copy that cannot be written is
//!    a note of the report, and the cleanup runs all the same.
//!
//! # The floor
//!
//! A source of indexes is `hyprnux` or `local:NAME`. The floor of a source
//! is the highest series ever admitted from it, kept in the pointer and
//! never lowered. A series at or below it is refused: an index that is
//! signed, well formed and not yet expired, but older than the one the
//! machine already took, is a replay. For the official source the floor is
//! also the one the keyring package shipped, which is the series of the last
//! index published when it was built: a machine that has admitted nothing
//! yet takes that very series, and nothing under it. That one comparison is
//! strict, as the publisher's check is, because the shipped series is a
//! legitimate index. The same series with other bytes is a replay too, so
//! it is refused with the others; the same bytes are `unchanged`.
//!
//! # Which withdrawals reach which droplets
//!
//! An index signed by a local anchor is a developer's catalogue, and it is
//! never allowed to speak for the project:
//!
//! - it becomes the active series only when the administrator chose that
//!   catalogue as the source and named its signer
//!   ([`AdmitRequest::accept_local`]), never by a plain fetch. Only the local
//!   anchor of that exact name counts: once its signature is verified and
//!   its signer is any other local anchor, or none was named, an admission
//!   ends with `local-not-chosen`: nothing is written but the status, and no
//!   floor is touched;
//! - its withdrawals restrict only the droplets that same local index
//!   offers. They never touch a droplet of the package, nor one of the
//!   official index;
//! - the withdrawals of the official index stay in the pointer whatever a
//!   local index says or leaves out. A local index cannot lift one, and
//!   neither can a later official index that leaves one out: the set only
//!   grows, and a repeated name keeps whichever entry covers more versions;
//! - every withdrawal in the pointer carries the signer that published it,
//!   and a local droplet is marked with its signer ([`Origin::Catalog`]),
//!   so that [`Retained::applies_to`] can tell the two apart. The pointer,
//!   not the index, is where they live: they hold in every state of the
//!   catalogue, `invalid` and `no-anchor` included.
//!
//! # The fetch folder
//!
//! It holds `result`, `index.json`, `index.json.sig`, and `objects/<sha256>`
//! for every manifest and every file of the versions the fetch kept for the
//! edition. Every name is fixed here or built from a verified digest: no
//! name found in the folder is ever used. The folder and each file must
//! belong to root or to the owner of the folder, and none may be writable by
//! the group or others; no link is followed.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use hyprnux_policy::attestation::GpgvRunner;
use hyprnux_settings_attest::documents::{LocalAnchorName, SIGNATURE_CAP};
use hyprnux_settings_attest::ids::UnixTime;
use hyprnux_settings_attest::{Digest, Timestamp};
use thiserror::Error;

use super::anchors::{Anchors, Signer};
use super::index::{parse_manifest, Index, Withdrawal, MAX_INDEX_BYTES, MAX_MANIFEST_BYTES};
use super::store::{
    CatalogStatus, Cleaned, Outcome, Pointer, Retained, Staging, Store, StoreError, StoreLock,
    MAX_FLOORS, MAX_RETAINED, STATUS_SCHEMA,
};
use super::verify::{verify_index, Checked, InvalidReason, SignedIndex, StaleReason};
use crate::core::discovery::{open_dir, read_held, Trust};
use crate::core::edition::Edition;
use crate::engine::atomic_write::at;
use crate::engine::operation::OperationWriter;

/// The folder the fetch writes, made by its unit.
pub const FETCH_DIR: &str = "/run/hyprnux-droplet-catalog";
/// The line the fetch ends with, in the fetch folder.
pub const RESULT_FILE: &str = "result";
/// The index the fetch took, in the fetch folder.
pub const FETCH_INDEX_FILE: &str = "index.json";
/// The detached signature of that index, in the fetch folder.
pub const FETCH_SIGNATURE_FILE: &str = "index.json.sig";
/// The folder of the manifests and files the fetch took, in the fetch folder.
pub const FETCH_OBJECTS_DIR: &str = "objects";
/// The longest `result` read: the longest word and a new line fit well in it.
const MAX_RESULT_BYTES: u64 = 64;
/// What `last_check` says when the clock is out of what a date can write.
const EPOCH: &str = "1970-01-01T00:00:00Z";
/// The note of a pass that removed no object because the caller could not say
/// which ones the droplets applied from the catalogue still need.
const KEPT_EVERY_OBJECT: &str =
    "cleanup: what the applied droplets need is not known, so no object was removed";

/// What the fetch said, in the words of its closed list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchResult {
    /// `ok`: a new index and its objects are in the folder.
    Ready,
    /// `unchanged`: the server has nothing newer than the series admitted.
    Unchanged,
    /// `unreachable`: no answer from the server.
    Unreachable,
    /// `http-error`: the server answered with an error.
    HttpError,
    /// `too-large`: the fetch stopped on a size bound.
    TooLarge,
    /// `bad-signature`: the first check of the fetch refused the index.
    BadSignature,
    /// `off`: automatic search is off.
    Off,
    /// Anything else, and no result at all.
    FetchFailed,
}

impl FetchResult {
    /// The result a `result` file holds: one word of the list, with or
    /// without its final new line, and nothing else.
    pub fn parse(bytes: &[u8]) -> Self {
        let Ok(text) = std::str::from_utf8(bytes) else {
            return Self::FetchFailed;
        };
        match text.strip_suffix('\n').unwrap_or(text) {
            "ok" => Self::Ready,
            "unchanged" => Self::Unchanged,
            "unreachable" => Self::Unreachable,
            "http-error" => Self::HttpError,
            "too-large" => Self::TooLarge,
            "bad-signature" => Self::BadSignature,
            "off" => Self::Off,
            _ => Self::FetchFailed,
        }
    }

    /// The word the fetch writes in `result`: the inverse of
    /// [`FetchResult::parse`]. `fetch-failed` is the fetch's own word for a
    /// pass that went wrong on its side (a malformed `latest`, a digest that
    /// is not the index's); it reads back as the catch-all it is.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ok",
            Self::Unchanged => "unchanged",
            Self::Unreachable => "unreachable",
            Self::HttpError => "http-error",
            Self::TooLarge => "too-large",
            Self::BadSignature => "bad-signature",
            Self::Off => "off",
            Self::FetchFailed => "fetch-failed",
        }
    }

    /// The outcome of a pass that goes no further than the fetch's word;
    /// `None` for `ok`, which goes on.
    pub const fn outcome(self) -> Option<Outcome> {
        match self {
            Self::Ready => None,
            Self::Unchanged => Some(Outcome::Unchanged),
            Self::Unreachable => Some(Outcome::Unreachable),
            Self::HttpError => Some(Outcome::HttpError),
            Self::TooLarge => Some(Outcome::TooLarge),
            Self::BadSignature => Some(Outcome::BadSignature),
            Self::Off => Some(Outcome::Off),
            Self::FetchFailed => Some(Outcome::FetchFailed),
        }
    }
}

/// The folder the fetch wrote.
#[derive(Debug, Clone)]
pub struct FetchDir {
    root: PathBuf,
}

impl FetchDir {
    /// The folder of the running system.
    pub fn system() -> Self {
        Self::new(PathBuf::from(FETCH_DIR))
    }

    /// The fetch folder at `root`.
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// The folder.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Opens the folder without following a link and checks it: it must
    /// belong to root or to its own owner, and nobody else may write it.
    fn open(&self) -> Result<Fetched, String> {
        let shown = self.root.display().to_string();
        let dir = open_dir(&self.root).map_err(|e| format!("{shown}: {e}"))?;
        let meta = dir.metadata().map_err(|e| format!("{shown}: {e}"))?;
        let mut owners = vec![0];
        if meta.uid() != 0 {
            owners.push(meta.uid());
        }
        let trust = Trust { owners };
        trust
            .check(&meta)
            .map_err(|why| format!("{shown}: {why}"))?;
        let objects = match open_dir(&at(&dir, FETCH_OBJECTS_DIR)) {
            Ok(objects) => {
                let meta = objects
                    .metadata()
                    .map_err(|e| format!("{shown}/{FETCH_OBJECTS_DIR}: {e}"))?;
                trust
                    .check(&meta)
                    .map_err(|why| format!("{shown}/{FETCH_OBJECTS_DIR}: {why}"))?;
                Some(objects)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("{shown}/{FETCH_OBJECTS_DIR}: {e}")),
        };
        Ok(Fetched {
            dir,
            objects,
            trust,
        })
    }
}

/// The fetch folder, open and checked.
struct Fetched {
    dir: File,
    objects: Option<File>,
    trust: Trust,
}

impl Fetched {
    /// The file `name` of the folder: held and checked before it is opened,
    /// never through a link, at most `max` bytes, read once.
    fn read(&self, name: &str, max: u64) -> Result<Vec<u8>, String> {
        read_held(&self.dir, OsStr::new(name), &self.trust, max)
            .map_err(|why| format!("{name}: {why}"))
    }

    /// The object `digest`, read the same way.
    fn object(&self, digest: &Digest, max: u64) -> Result<Vec<u8>, String> {
        let Some(objects) = &self.objects else {
            return Err(format!("the object {digest} is not there"));
        };
        read_held(objects, OsStr::new(digest.as_str()), &self.trust, max)
            .map_err(|why| format!("the object {digest}: {why}"))
    }
}

/// What one admission is given.
#[derive(Clone)]
pub struct AdmitRequest<'a> {
    /// The store to fill.
    pub store: &'a Store,
    /// The folder the fetch left.
    pub fetch: &'a FetchDir,
    /// `gpgv`: [`SystemGpgv`](super::check::SystemGpgv) in the command, a
    /// fake in the tests.
    pub runner: &'a dyn GpgvRunner,
    /// The anchors, read by the caller just before.
    pub anchors: &'a Anchors,
    /// The edition of the machine: the versions offered to it are the ones
    /// whose objects must be there.
    pub edition: Edition,
    /// The time now, for the dates of the index and of the status.
    pub now: UnixTime,
    /// The digests the cleanup must keep whatever the series say, or `None`
    /// when the caller could not work them out: the cleanup then removes no
    /// object at all, since it cannot tell which ones are still needed.
    pub pinned: Option<&'a [Digest]>,
    /// Where the copy of the status goes, when it goes anywhere.
    pub status_copy: Option<&'a OperationWriter>,
    /// The one local anchor whose index may become the active series, set
    /// only when the administrator chose a developer catalogue as the source
    /// and named its signer. The command reads it from `catalog.toml`, where
    /// only `catalog source --developer NAME` writes it, so that a plain
    /// fetch never admits such an index. An index signed by any other local
    /// anchor is `local-not-chosen`, and so is every one when this is
    /// `None`.
    pub accept_local: Option<LocalAnchorName>,
}

/// What one admission did. The texts here are for the journal: none of them
/// goes into `status.json`.
#[derive(Debug)]
pub struct AdmitReport {
    pub outcome: Outcome,
    /// The reason word of an `invalid` outcome.
    pub reason: Option<String>,
    /// Why the pass ended, in words for a person. It may quote what the
    /// fetch left, so it stays out of the status.
    pub detail: Option<String>,
    /// The signer of the series now current.
    pub anchor: Option<String>,
    /// The series now current.
    pub serial: Option<u64>,
    pub cleaned: Cleaned,
    /// What went wrong after the outcome was decided: the status of a series
    /// that was admitted, its copy, the cleanup.
    pub notes: Vec<String>,
}

/// Why an admission could not even note its outcome.
#[derive(Debug, Error)]
pub enum AdmitError {
    /// Another admission holds the lock of the store.
    #[error("busy: another admission is running")]
    Busy,
    /// The store could not be made, opened or written.
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// A pass that ends without a new series, and how.
struct Ended {
    outcome: Outcome,
    reason: Option<String>,
    detail: String,
}

impl Ended {
    fn new(outcome: Outcome, detail: impl Into<String>) -> Self {
        Self {
            outcome,
            reason: None,
            detail: detail.into(),
        }
    }

    fn invalid(reason: &str, detail: impl Into<String>) -> Self {
        Self {
            outcome: Outcome::Invalid,
            reason: Some(reason.to_string()),
            detail: detail.into(),
        }
    }
}

impl From<StoreError> for Ended {
    fn from(error: StoreError) -> Self {
        let outcome = match &error {
            StoreError::Full { .. } => Outcome::StoreFull,
            _ => Outcome::StoreError,
        };
        Self::new(outcome, error.to_string())
    }
}

fn bad_files(detail: impl Into<String>) -> Ended {
    Ended::new(Outcome::BadFiles, detail)
}

/// Runs one admission.
///
/// Whatever the result, a store that was there stays whole: the old series
/// and the old pointer are replaced only by a complete new pair. The error
/// is for a pass that could not note its outcome at all: a series that was
/// published is admitted all the same, and a status that cannot be written
/// for it is a note of the report.
pub fn admit(request: &AdmitRequest<'_>) -> Result<AdmitReport, AdmitError> {
    let store = request.store;
    let root = store.ensure()?;
    let lock = match store.lock(&root) {
        Ok(lock) => lock,
        Err(StoreError::Busy) => return Err(AdmitError::Busy),
        Err(other) => return Err(other.into()),
    };
    let (previous, unreadable) = match store.read_pointer(&root) {
        Ok(pointer) => (pointer, None),
        Err(error) => (None, Some(error)),
    };
    let passed = match unreadable {
        Some(error) => Err(Ended::from(error)),
        None => proceed(request, &root, &lock, previous.as_ref()),
    };
    let (outcome, reason, detail, current) = match passed {
        Ok(next) => (Outcome::Admitted, None, None, Some(next)),
        Err(ended) => (ended.outcome, ended.reason, Some(ended.detail), previous),
    };
    let status = CatalogStatus {
        schema: STATUS_SCHEMA,
        last_check: stamp(request.now),
        outcome,
        reason: reason.clone(),
        anchor: current.as_ref().map(|held| held.anchor.to_string()),
        serial: current.as_ref().map(|held| held.serial),
    };
    let mut notes = Vec::new();
    if let Err(error) = store.write_status(&root, &lock, &status) {
        // A series whose pointer was replaced is admitted, whatever happens
        // to the note about it: the report says so, and the cleanup still
        // runs. Any other pass has nothing to show for itself without it.
        if outcome != Outcome::Admitted {
            return Err(error.into());
        }
        notes.push(format!("status.json: {error}"));
    }
    if let Some(writer) = request.status_copy {
        if let Err(error) = writer.write_catalog_status(&status) {
            notes.push(format!("catalog.json: {error}"));
        }
    }
    let cleaned = match request.pinned {
        Some(pinned) => store.cleanup(&root, &lock, pinned),
        None => {
            notes.push(KEPT_EVERY_OBJECT.to_string());
            store.cleanup_keeping_every_object(&root, &lock)
        }
    };
    let cleaned = match cleaned {
        Ok(cleaned) => cleaned,
        Err(error) => {
            notes.push(format!("cleanup: {error}"));
            Cleaned::default()
        }
    };
    Ok(AdmitReport {
        outcome,
        reason,
        detail,
        anchor: status.anchor,
        serial: status.serial,
        cleaned,
        notes,
    })
}

/// The date of `now` as the status writes it.
fn stamp(now: UnixTime) -> String {
    Timestamp::from_unix_seconds(now.0).map_or_else(|| EPOCH.to_string(), |date| date.to_string())
}

/// Steps 3 to 7: the pointer of the new series, or why there is none.
fn proceed(
    request: &AdmitRequest<'_>,
    root: &File,
    lock: &StoreLock,
    previous: Option<&Pointer>,
) -> Result<Pointer, Ended> {
    let fetched = request
        .fetch
        .open()
        .map_err(|why| Ended::new(Outcome::FetchFailed, why))?;
    let said = match fetched.read(RESULT_FILE, MAX_RESULT_BYTES) {
        Ok(bytes) => FetchResult::parse(&bytes),
        Err(_) => FetchResult::FetchFailed,
    };
    if let Some(outcome) = said.outcome() {
        return Err(Ended::new(
            outcome,
            format!("the fetch said {}", outcome.as_str()),
        ));
    }
    let unusable = |why: String| Ended::new(Outcome::FetchFailed, why);
    let index = fetched
        .read(FETCH_INDEX_FILE, MAX_INDEX_BYTES as u64)
        .map_err(unusable)?;
    let signature = fetched
        .read(FETCH_SIGNATURE_FILE, SIGNATURE_CAP as u64)
        .map_err(unusable)?;

    let signed = match verify_index(
        request.runner,
        request.anchors,
        &index,
        &signature,
        request.now,
    ) {
        Checked::NoAnchor => return Err(Ended::new(Outcome::NoAnchor, "no anchor is installed")),
        Checked::Invalid {
            reason: InvalidReason::Signature,
            detail,
        } => return Err(Ended::new(Outcome::BadSignature, detail)),
        Checked::Invalid { reason, detail } => return Err(Ended::invalid(reason.as_str(), detail)),
        Checked::Stale {
            why: StaleReason::Clock,
            ..
        } => {
            return Err(Ended::new(
                Outcome::Clock,
                "the index was issued after the time now",
            ))
        }
        Checked::Stale {
            why: StaleReason::Expired,
            ..
        } => return Err(Ended::new(Outcome::Stale, "the index is expired")),
        Checked::Verified(signed) => signed,
    };
    let chosen = match &signed.signer {
        Signer::Hyprnux => true,
        Signer::Local(name) => request.accept_local.as_ref() == Some(name),
    };
    if !chosen {
        return Err(Ended::new(
            Outcome::LocalNotChosen,
            format!(
                "the index is signed by {}, a developer's catalogue, which was not chosen as \
                 the source",
                signed.signer
            ),
        ));
    }

    let serial = signed.index.serial;
    let sha256 = Digest::of(&index);
    let admitted = previous.is_some_and(|held| {
        held.anchor == signed.signer && held.serial == serial && held.sha256 == sha256
    });
    if admitted {
        return Err(Ended::new(
            Outcome::Unchanged,
            "this series is the one admitted",
        ));
    }
    if let Some(why) = below_floor(request.anchors, previous, &signed.signer, serial) {
        return Err(Ended::new(Outcome::BelowFloor, why));
    }

    let mut staging = request.store.begin(root, lock)?;
    stage_objects(&fetched, &mut staging, &signed.index, request.edition)?;
    staging.put_index(&index, &signature)?;
    let next = next_pointer(previous, &signed, sha256)?;
    request
        .store
        .publish(root, lock, staging, previous, &next)?;
    Ok(next)
}

/// Why `serial` may not enter for `signer`, when it may not: at or below
/// the highest series admitted for that source, or, for the official
/// source, under the floor of the package.
fn below_floor(
    anchors: &Anchors,
    previous: Option<&Pointer>,
    signer: &Signer,
    serial: u64,
) -> Option<String> {
    let held = previous.map_or(0, |pointer| pointer.held_floor(signer));
    if serial <= held {
        return Some(format!(
            "series {serial} is at or below series {held}, already admitted for {signer}"
        ));
    }
    let package = if *signer == Signer::Hyprnux {
        anchors.floor
    } else {
        0
    };
    if serial < package {
        return Some(format!(
            "series {serial} is below the floor {package} of the keyring package"
        ));
    }
    None
}

/// Reads every manifest and file of the versions offered to `edition`, and
/// puts them in the work area once their digest, their size and their place
/// in their manifest are checked on the bytes read.
fn stage_objects(
    fetched: &Fetched,
    staging: &mut Staging,
    index: &Index,
    edition: Edition,
) -> Result<(), Ended> {
    let mut seen: BTreeSet<Digest> = BTreeSet::new();
    for droplet in &index.droplets {
        let offered = droplet
            .versions
            .iter()
            .filter(|entry| entry.editions.contains(&edition));
        for entry in offered {
            let held = fetched
                .object(&entry.manifest, MAX_MANIFEST_BYTES as u64)
                .map_err(bad_files)?;
            if Digest::of(&held) != entry.manifest {
                return Err(bad_files(format!(
                    "the manifest {} is not what the index says",
                    entry.manifest
                )));
            }
            let manifest = parse_manifest(&held)
                .map_err(|e| bad_files(format!("the manifest {}: {e}", entry.manifest)))?;
            if manifest.name != droplet.name || manifest.version != entry.version {
                return Err(bad_files(format!(
                    "the manifest {} is not the one of {} {}",
                    entry.manifest, droplet.name, entry.version
                )));
            }
            staging.put_object(&entry.manifest, &held)?;
            for file in &manifest.files {
                if !seen.insert(file.sha256.clone()) {
                    continue;
                }
                let bytes = fetched.object(&file.sha256, file.size).map_err(bad_files)?;
                if bytes.len() as u64 != file.size || Digest::of(&bytes) != file.sha256 {
                    return Err(bad_files(format!(
                        "the file {} of {} {} is not what its manifest says",
                        file.sha256, droplet.name, entry.version
                    )));
                }
                staging.put_object(&file.sha256, &bytes)?;
            }
        }
    }
    Ok(())
}

/// The pointer once `signed` is admitted: it names the new series, keeps
/// every floor and raises the one of its source, and keeps the withdrawals
/// of every signer.
fn next_pointer(
    previous: Option<&Pointer>,
    signed: &SignedIndex,
    sha256: Digest,
) -> Result<Pointer, Ended> {
    let serial = signed.index.serial;
    let mut floors: BTreeMap<String, u64> = previous
        .map(|pointer| pointer.floors.clone())
        .unwrap_or_default();
    let source = floors.entry(signed.signer.to_string()).or_insert(0);
    *source = (*source).max(serial);
    if floors.len() > MAX_FLOORS {
        return Err(Ended::new(
            Outcome::StoreFull,
            "the pointer has no room for another source of indexes",
        ));
    }
    let old = match previous {
        Some(pointer) => pointer.withdrawn.as_slice(),
        None => &[],
    };
    let withdrawn = merge_withdrawals(old, &signed.signer, &signed.index.withdrawn);
    if withdrawn.len() > MAX_RETAINED {
        return Err(Ended::new(
            Outcome::StoreFull,
            "the pointer has no room for more withdrawals",
        ));
    }
    Ok(Pointer {
        anchor: signed.signer.clone(),
        serial,
        sha256,
        withdrawn,
        floors,
    })
}

/// Whether `new` holds back every version `old` does: it withdraws the whole
/// droplet, or up to a version at least as high.
fn covers_at_least(new: &Retained, old: &Retained) -> bool {
    match (new.below, old.below) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(new), Some(old)) => new >= old,
    }
}

/// The withdrawals kept after an index signed by `signer` lists `listed`:
/// the old ones, plus the new ones. A droplet already withdrawn by the same
/// signer keeps whichever entry covers more versions, the new one when they
/// cover the same, so that nothing is ever lifted. The entries of the other
/// signers are not read, let alone changed. The order is by signer then
/// name, so the pointer reads the same whatever the order they came in.
pub fn merge_withdrawals(
    old: &[Retained],
    signer: &Signer,
    listed: &[Withdrawal],
) -> Vec<Retained> {
    let mut merged: BTreeMap<(String, String), Retained> = BTreeMap::new();
    for kept in old {
        merged.insert(kept.key(), kept.clone());
    }
    for withdrawal in listed {
        let new = Retained::from_index(signer, withdrawal);
        let key = new.key();
        let keep_old = merged
            .get(&key)
            .is_some_and(|held| !covers_at_least(&new, held));
        if !keep_old {
            merged.insert(key, new);
        }
    }
    merged.into_values().collect()
}

/// A bench for the tests of the store, the admission and the reader: a
/// scratch folder with a store, a fetch folder, a folder for the copy of the
/// status, and a publisher that builds real publications with the builder.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::catalog::anchors::Anchor;
    use crate::catalog::build::test_support::{build_in, put, ship, T0};
    use crate::catalog::layout::{index_path, OBJECTS_DIR};
    use hyprnux_policy::attestation::{GpgvError, GpgvOutput, GpgvRequest};
    use hyprnux_settings_attest::documents::AnchorKey;
    use hyprnux_settings_attest::ids::Fingerprint;
    use std::cell::Cell;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    /// One binary signature packet, as far as the toolkit checks before it
    /// runs `gpgv`.
    pub const SIGNATURE: [u8; 5] = [0x88, 0x03, 1, 2, 3];

    fn fingerprint(digit: char) -> Fingerprint {
        Fingerprint::parse(&digit.to_string().repeat(40)).unwrap()
    }

    fn key(signing: char, primary: char) -> AnchorKey {
        AnchorKey {
            signing: fingerprint(signing),
            primary: fingerprint(primary),
        }
    }

    /// The official anchor lists the pair (A, B), the local anchor `dev` the
    /// pair (C, D); `floor` is the floor of the package.
    pub fn anchors(floor: u64) -> Anchors {
        Anchors {
            anchors: vec![
                Anchor {
                    signer: Signer::Hyprnux,
                    keyring: b"official-keyring".to_vec(),
                    keys: vec![key('A', 'B')],
                },
                Anchor {
                    signer: Signer::Local(LocalAnchorName::parse("dev").unwrap()),
                    keyring: b"dev-keyring".to_vec(),
                    keys: vec![key('C', 'D')],
                },
            ],
            floor,
            ignored: Vec::new(),
        }
    }

    /// [`anchors`], and a second local anchor, `other`, with the pair (E, F).
    pub fn anchors_with_other(floor: u64) -> Anchors {
        let mut found = anchors(floor);
        found.anchors.push(Anchor {
            signer: Signer::Local(LocalAnchorName::parse("other").unwrap()),
            keyring: b"other-keyring".to_vec(),
            keys: vec![key('E', 'F')],
        });
        found
    }

    /// A `gpgv` that gives a fixed answer.
    pub struct FakeGpgv(pub Result<GpgvOutput, GpgvError>);

    impl FakeGpgv {
        /// A good signature by the pair (`signing`, `primary`).
        pub fn signed_by(signing: char, primary: char) -> Self {
            let status = format!(
                "[GNUPG:] NEWSIG\n[GNUPG:] GOODSIG 0123456789ABCDEF Hyprnux\n\
                 [GNUPG:] VALIDSIG {} 2026-12-07 1796000000 0 4 0 22 8 00 {}\n",
                fingerprint(signing),
                fingerprint(primary)
            );
            Self(Ok(GpgvOutput {
                success: true,
                status: status.into_bytes(),
            }))
        }

        /// The official signer.
        pub fn official() -> Self {
            Self::signed_by('A', 'B')
        }

        /// The developer's local signer, `local:dev`.
        pub fn developer() -> Self {
            Self::signed_by('C', 'D')
        }

        /// The second local signer, `local:other`.
        pub fn other_developer() -> Self {
            Self::signed_by('E', 'F')
        }

        /// A signature that does not verify.
        pub fn refusing() -> Self {
            let status = b"[GNUPG:] BADSIG 0123456789ABCDEF Hyprnux\n".to_vec();
            Self(Ok(GpgvOutput {
                success: false,
                status,
            }))
        }

        /// A `gpgv` that does not finish.
        pub fn timing_out() -> Self {
            Self(Err(GpgvError::Timeout))
        }
    }

    impl GpgvRunner for FakeGpgv {
        fn run(&self, _: &GpgvRequest<'_>) -> Result<GpgvOutput, GpgvError> {
            self.0.clone()
        }
    }

    /// What the publisher built and put in the fetch folder.
    pub struct Staged {
        pub serial: u64,
        /// The bytes of the index.
        pub index: Vec<u8>,
        /// The manifest and the files of the one droplet, by digest.
        pub objects: Vec<Digest>,
    }

    pub struct Bench {
        pub tmp: TempDir,
        /// The owner of every folder the bench makes: the user of the test.
        pub uid: u32,
        pub store: Store,
        pub fetch: FetchDir,
        /// The writer of the copy of the status: `<tmp>/run`.
        pub run: OperationWriter,
        pub publisher: PathBuf,
        builds: Cell<usize>,
    }

    impl Bench {
        pub fn new(prefix: &str) -> Self {
            let tmp = crate::test_dirs::scratch(prefix);
            let uid = fs::metadata(tmp.path()).unwrap().uid();
            let fetch = tmp.path().join("fetch");
            fs::create_dir(&fetch).unwrap();
            fs::set_permissions(&fetch, Permissions::from_mode(0o700)).unwrap();
            let publisher = tmp.path().join("publisher");
            fs::create_dir(&publisher).unwrap();
            Self {
                uid,
                store: Store::new(tmp.path().join("store"), uid),
                fetch: FetchDir::new(fetch),
                run: OperationWriter::new(tmp.path().join("run"), uid),
                publisher,
                builds: Cell::new(0),
                tmp,
            }
        }

        /// A path in the fetch folder.
        pub fn fetch_path(&self, rel: &str) -> PathBuf {
            self.fetch.root().join(rel)
        }

        /// A path in the store.
        pub fn store_path(&self, rel: &str) -> PathBuf {
            self.store.root().join(rel)
        }

        /// The names in the folder `dir`, sorted.
        pub fn names(dir: &Path) -> Vec<String> {
            let mut found: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            found.sort();
            found
        }

        fn empty_fetch(&self) {
            for entry in fs::read_dir(self.fetch.root()).unwrap() {
                let path = entry.unwrap().path();
                if fs::symlink_metadata(&path).unwrap().is_dir() {
                    fs::remove_dir_all(&path).unwrap();
                } else {
                    fs::remove_file(&path).unwrap();
                }
            }
        }

        /// Builds the droplet `thing` at `version` into a new publication
        /// issued `at` seconds after the first time of the tests, with the
        /// withdrawals in `withdrawn` (the text of `withdrawn.yaml`, or none
        /// when it is empty), and leaves what a fetch that went well leaves:
        /// `ok`, the index, a signature the fake accepts and the objects.
        pub fn stage(&self, version: u32, at: i64, withdrawn: &str) -> Staged {
            let root = self.publisher.as_path();
            ship(root, "thing", version, &[]);
            if withdrawn.is_empty() {
                let _ = fs::remove_file(root.join("droplets/withdrawn.yaml"));
            } else {
                put(root, "droplets/withdrawn.yaml", withdrawn.as_bytes());
            }
            let count = self.builds.get() + 1;
            self.builds.set(count);
            let out = format!("pub-{count}");
            build_in(root, None, &out, T0 + at, &[]).unwrap();
            let built = root.join(&out);
            let serial = u64::try_from(T0 + at).unwrap();

            self.empty_fetch();
            let fetch = self.fetch.root();
            put(fetch, RESULT_FILE, b"ok\n");
            let index = fs::read(built.join(index_path(serial))).unwrap();
            put(fetch, FETCH_INDEX_FILE, &index);
            put(fetch, FETCH_SIGNATURE_FILE, &SIGNATURE);
            let mut objects = Vec::new();
            for entry in fs::read_dir(built.join(OBJECTS_DIR)).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                let bytes = fs::read(entry.path()).unwrap();
                put(fetch, &format!("{FETCH_OBJECTS_DIR}/{name}"), &bytes);
                objects.push(Digest::parse(&name).unwrap());
            }
            Staged {
                serial,
                index,
                objects,
            }
        }

        /// The request of an admission at `now`, for the community edition,
        /// with the copy of the status going to the bench's folder.
        pub fn request<'a>(
            &'a self,
            runner: &'a dyn GpgvRunner,
            anchors: &'a Anchors,
            now: i64,
            pinned: &'a [Digest],
        ) -> AdmitRequest<'a> {
            AdmitRequest {
                store: &self.store,
                fetch: &self.fetch,
                runner,
                anchors,
                edition: Edition::Community,
                now: UnixTime(now),
                pinned: Some(pinned),
                status_copy: Some(&self.run),
                accept_local: None,
            }
        }

        /// [`Bench::request`] once the administrator chose the developer
        /// catalogue of the local anchor `dev` as the source: an index it
        /// signed may be admitted.
        pub fn request_local<'a>(
            &'a self,
            runner: &'a dyn GpgvRunner,
            anchors: &'a Anchors,
            now: i64,
            pinned: &'a [Digest],
        ) -> AdmitRequest<'a> {
            AdmitRequest {
                accept_local: Some(LocalAnchorName::parse("dev").unwrap()),
                ..self.request(runner, anchors, now, pinned)
            }
        }
    }

    /// Stages and admits the droplet `thing` at `version`, issued `at`
    /// seconds after the first time of the tests, officially signed, and
    /// checks it went in.
    pub fn admitted(bench: &Bench, version: u32, at: i64, pinned: &[Digest]) -> Staged {
        let staged = bench.stage(version, at, "");
        let anchors = anchors(0);
        let runner = FakeGpgv::official();
        let request = bench.request(&runner, &anchors, T0 + at + 60, pinned);
        let report = admit(&request).unwrap();
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        staged
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{
        admitted, anchors, anchors_with_other, Bench, FakeGpgv, Staged, SIGNATURE,
    };
    use super::*;
    use crate::catalog::build::test_support::{put, T0};
    use crate::catalog::store::{Origin, POINTER_FILE, STATUS_FILE};
    use crate::core::types::DropletName;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::time::Duration;

    fn status_of(bench: &Bench) -> CatalogStatus {
        let text = fs::read_to_string(bench.store_path(STATUS_FILE)).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn pointer_of(bench: &Bench) -> Option<Pointer> {
        let root = bench.store.open().unwrap().unwrap();
        bench.store.read_pointer(&root).unwrap()
    }

    /// One admission at `now`, which must not fail as a whole.
    fn run(bench: &Bench, runner: &FakeGpgv, anchors: &Anchors, now: i64) -> AdmitReport {
        admit(&bench.request(runner, anchors, now, &[])).unwrap()
    }

    /// One admission at `now` once the administrator chose a developer
    /// catalogue as the source, which must not fail as a whole.
    fn run_local(bench: &Bench, runner: &FakeGpgv, anchors: &Anchors, now: i64) -> AdmitReport {
        admit(&bench.request_local(runner, anchors, now, &[])).unwrap()
    }

    fn name(text: &str) -> DropletName {
        DropletName::new(text.to_string()).unwrap()
    }

    fn withdrawal(text: &str, below: Option<u32>) -> Withdrawal {
        Withdrawal {
            name: name(text),
            below,
            reason: super::super::index::WithdrawalReason::Broken,
            note: Some("It corrupts the tuning file.".to_string()),
            replaced_by: None,
        }
    }

    fn dev() -> Signer {
        Signer::parse("local:dev").unwrap()
    }

    const OLD_THING: &str = "- name: old-thing\n  reason: broken\n  note: \"Corrupts data.\"\n";

    #[test]
    fn test_fetch_result_words_are_a_closed_list() {
        let words = [
            ("ok", FetchResult::Ready),
            ("unchanged", FetchResult::Unchanged),
            ("unreachable", FetchResult::Unreachable),
            ("http-error", FetchResult::HttpError),
            ("too-large", FetchResult::TooLarge),
            ("bad-signature", FetchResult::BadSignature),
            ("off", FetchResult::Off),
        ];
        for (word, result) in words {
            assert_eq!(FetchResult::parse(word.as_bytes()), result, "{word}");
            let line = format!("{word}\n");
            assert_eq!(FetchResult::parse(line.as_bytes()), result, "{word}");
        }
        for bad in [
            &b""[..],
            b"\n",
            b"OK\n",
            b"ok ",
            b" ok",
            b"ok\nok\n",
            b"ok\r\n",
            b"fetch-failed",
            b"okay",
            b"\xff\xfe",
            b"ok\0",
        ] {
            assert_eq!(FetchResult::parse(bad), FetchResult::FetchFailed, "{bad:?}");
        }
        assert_eq!(FetchResult::Ready.outcome(), None);
        assert_eq!(FetchResult::Off.outcome(), Some(Outcome::Off));
        assert_eq!(
            FetchResult::FetchFailed.outcome(),
            Some(Outcome::FetchFailed)
        );
    }

    #[test]
    fn test_admit_publishes_the_series_the_status_and_its_copy() {
        let bench = Bench::new("admit-");
        let staged = bench.stage(1, 10, "");
        let anchors = anchors(0);
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 70);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        assert_eq!(report.serial, Some(staged.serial));
        assert_eq!(report.anchor.as_deref(), Some("hyprnux"));
        assert_eq!(report.reason, None);
        assert!(report.notes.is_empty(), "{:?}", report.notes);

        let series = format!("series/official-{}", staged.serial);
        let index = fs::read(bench.store_path(&format!("{series}/index.json"))).unwrap();
        assert_eq!(index, staged.index);
        let signature = fs::read(bench.store_path(&format!("{series}/index.json.sig"))).unwrap();
        assert_eq!(signature, SIGNATURE);
        let mut stored = Bench::names(&bench.store_path("objects"));
        let mut wanted: Vec<String> = staged.objects.iter().map(Digest::to_string).collect();
        stored.sort();
        wanted.sort();
        assert_eq!(stored, wanted);
        assert_eq!(
            Bench::names(bench.store.root()),
            [".lock", "objects", "pointer.json", "series", "status.json"]
        );

        let pointer = pointer_of(&bench).unwrap();
        assert_eq!(pointer.anchor, Signer::Hyprnux);
        assert_eq!(pointer.serial, staged.serial);
        assert_eq!(pointer.sha256, Digest::of(&staged.index));
        assert_eq!(pointer.floors.get("hyprnux"), Some(&staged.serial));
        assert!(pointer.withdrawn.is_empty());

        let stamp = Timestamp::from_unix_seconds(T0 + 70).unwrap().to_string();
        assert_eq!(
            status_of(&bench),
            CatalogStatus {
                schema: 1,
                last_check: stamp,
                outcome: Outcome::Admitted,
                reason: None,
                anchor: Some("hyprnux".to_string()),
                serial: Some(staged.serial),
            }
        );
        let copy = fs::read(bench.tmp.path().join("run/catalog.json")).unwrap();
        assert_eq!(copy, fs::read(bench.store_path(STATUS_FILE)).unwrap());
    }

    #[test]
    fn test_status_is_closed_words_and_never_text_from_the_fetch() {
        let bench = Bench::new("admit-");
        bench.stage(1, 10, "");
        fs::write(bench.fetch_path(RESULT_FILE), "weird secret text\n").unwrap();
        let anchors = anchors(0);
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 70);
        assert_eq!(report.outcome, Outcome::FetchFailed);
        let text = fs::read_to_string(bench.store_path(STATUS_FILE)).unwrap();
        let stamp = Timestamp::from_unix_seconds(T0 + 70).unwrap();
        assert_eq!(
            text,
            format!("{{\"schema\":1,\"last_check\":\"{stamp}\",\"outcome\":\"fetch-failed\"}}\n")
        );
        assert!(!text.contains("secret"));
        let copy = fs::read_to_string(bench.tmp.path().join("run/catalog.json")).unwrap();
        assert_eq!(copy, text);
    }

    #[test]
    fn test_every_fetch_word_ends_in_its_outcome_and_touches_nothing() {
        let bench = Bench::new("admit-");
        let first = admitted(&bench, 1, 10, &[]);
        let before = pointer_of(&bench).unwrap();
        let anchors = anchors(0);
        let words = [
            ("unchanged", Outcome::Unchanged),
            ("unreachable", Outcome::Unreachable),
            ("http-error", Outcome::HttpError),
            ("too-large", Outcome::TooLarge),
            ("bad-signature", Outcome::BadSignature),
            ("off", Outcome::Off),
        ];
        for (word, outcome) in words {
            fs::write(bench.fetch_path(RESULT_FILE), format!("{word}\n")).unwrap();
            let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
            assert_eq!(report.outcome, outcome, "{word}");
            assert_eq!(pointer_of(&bench).unwrap(), before, "{word}");
            let status = status_of(&bench);
            assert_eq!(status.outcome, outcome, "{word}");
            // The series now current stays in the status.
            assert_eq!(status.serial, Some(first.serial), "{word}");
            assert_eq!(status.anchor.as_deref(), Some("hyprnux"), "{word}");
        }
    }

    #[test]
    fn test_a_result_that_is_not_a_word_or_not_readable_is_fetch_failed() {
        let bench = Bench::new("admit-");
        bench.stage(1, 10, "");
        let anchors = anchors(0);
        let result = bench.fetch_path(RESULT_FILE);
        let long = "ok".repeat(40);
        for text in [&b"weird\n"[..], b"OK\n", b"ok\nok\n", b"", long.as_bytes()] {
            fs::write(&result, text).unwrap();
            let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
            assert_eq!(report.outcome, Outcome::FetchFailed, "{text:?}");
            assert_eq!(pointer_of(&bench), None);
        }
        // A link is not followed.
        fs::remove_file(&result).unwrap();
        let elsewhere = bench.tmp.path().join("elsewhere");
        fs::write(&elsewhere, b"ok\n").unwrap();
        symlink(&elsewhere, &result).unwrap();
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::FetchFailed);
        // Missing.
        fs::remove_file(&result).unwrap();
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::FetchFailed);
        // The whole folder missing.
        fs::remove_dir_all(bench.fetch.root()).unwrap();
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::FetchFailed);
        assert_eq!(status_of(&bench).outcome, Outcome::FetchFailed);
        assert_eq!(pointer_of(&bench), None);
    }

    #[test]
    fn test_a_fetch_folder_that_is_not_clean_is_not_read() {
        let bench = Bench::new("admit-");
        bench.stage(1, 10, "");
        let anchors = anchors(0);
        let fetch = bench.fetch.root();
        for mode in [0o770, 0o707, 0o777] {
            fs::set_permissions(fetch, Permissions::from_mode(mode)).unwrap();
            let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
            assert_eq!(report.outcome, Outcome::FetchFailed, "{mode:o}");
        }
        fs::set_permissions(fetch, Permissions::from_mode(0o700)).unwrap();
        // A file that others can write.
        let index = bench.fetch_path(FETCH_INDEX_FILE);
        fs::set_permissions(&index, Permissions::from_mode(0o666)).unwrap();
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::FetchFailed);
        fs::set_permissions(&index, Permissions::from_mode(0o644)).unwrap();
        // A link in place of the index.
        let copy = bench.tmp.path().join("copy");
        fs::copy(&index, &copy).unwrap();
        fs::remove_file(&index).unwrap();
        symlink(&copy, &index).unwrap();
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::FetchFailed);
        // Put back, it goes in.
        fs::remove_file(&index).unwrap();
        fs::rename(&copy, &index).unwrap();
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        assert_eq!(pointer_of(&bench).unwrap().serial, T0 as u64 + 10);
    }

    #[test]
    fn test_a_second_admission_is_busy() {
        let bench = Bench::new("admit-");
        bench.stage(1, 10, "");
        let anchors = anchors(0);
        let root = bench.store.ensure().unwrap();
        let held = bench.store.lock(&root).unwrap();
        let runner = FakeGpgv::official();
        match admit(&bench.request(&runner, &anchors, T0 + 70, &[])) {
            Err(AdmitError::Busy) => {}
            other => panic!("{other:?}"),
        }
        assert!(!bench.store_path(STATUS_FILE).exists());
        assert_eq!(Bench::names(&bench.tmp.path().join("fetch")).len(), 4);
        drop(held);
        let report = run(&bench, &runner, &anchors, T0 + 70);
        assert_eq!(report.outcome, Outcome::Admitted);
    }

    #[test]
    fn test_a_signature_that_does_not_verify_admits_nothing() {
        let bench = Bench::new("admit-");
        bench.stage(1, 10, "");
        let anchors = anchors(0);
        let report = run(&bench, &FakeGpgv::refusing(), &anchors, T0 + 70);
        assert_eq!(report.outcome, Outcome::BadSignature);
        assert_eq!(report.reason, None);
        assert_eq!(pointer_of(&bench), None);
        assert!(!bench.store_path("series").exists());
        assert_eq!(status_of(&bench).outcome, Outcome::BadSignature);
        let report = run(&bench, &FakeGpgv::timing_out(), &anchors, T0 + 70);
        assert_eq!(report.outcome, Outcome::Invalid);
        assert_eq!(report.reason.as_deref(), Some("gpgv-timeout"));
        assert_eq!(status_of(&bench).reason.as_deref(), Some("gpgv-timeout"));
    }

    #[test]
    fn test_an_index_that_is_not_one_is_invalid_with_its_reason() {
        let bench = Bench::new("admit-");
        bench.stage(1, 10, "");
        let anchors = anchors(0);
        fs::write(bench.fetch_path(FETCH_INDEX_FILE), b"not an index").unwrap();
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 70);
        assert_eq!(report.outcome, Outcome::Invalid);
        assert_eq!(report.reason.as_deref(), Some("malformed"));
        assert_eq!(pointer_of(&bench), None);
        // Valid JSON that is not the canonical form of what it holds.
        let loose = br#"{ "type": "x" }"#;
        fs::write(bench.fetch_path(FETCH_INDEX_FILE), loose).unwrap();
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 70);
        assert_eq!(report.reason.as_deref(), Some("not-canonical"));
        // A sound one that is not an index: wrong type.
        fs::write(bench.fetch_path(FETCH_INDEX_FILE), br#"{"type":"x"}"#).unwrap();
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 70);
        assert_eq!(report.reason.as_deref(), Some("type"));
        // Over the bound: never read whole.
        let big = vec![b' '; MAX_INDEX_BYTES + 1];
        fs::write(bench.fetch_path(FETCH_INDEX_FILE), big).unwrap();
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 70);
        assert_eq!(report.outcome, Outcome::FetchFailed);
        assert_eq!(pointer_of(&bench), None);
    }

    #[test]
    fn test_no_anchor_admits_nothing() {
        let bench = Bench::new("admit-");
        bench.stage(1, 10, "");
        let none = Anchors::default();
        let report = run(&bench, &FakeGpgv::official(), &none, T0 + 70);
        assert_eq!(report.outcome, Outcome::NoAnchor);
        assert_eq!(pointer_of(&bench), None);
        assert_eq!(status_of(&bench).outcome, Outcome::NoAnchor);
    }

    #[test]
    fn test_an_expired_index_is_stale_and_not_admitted() {
        let bench = Bench::new("admit-");
        bench.stage(1, 10, "");
        let anchors = anchors(0);
        let late = T0 + 10 + 46 * 86_400;
        let report = run(&bench, &FakeGpgv::official(), &anchors, late);
        assert_eq!(report.outcome, Outcome::Stale);
        assert_eq!(pointer_of(&bench), None);
        assert!(!bench.store_path("series").exists());
    }

    #[test]
    fn test_an_index_issued_in_the_future_is_clock_and_touches_no_floor() {
        let bench = Bench::new("admit-");
        let first = admitted(&bench, 1, 10, &[]);
        let before = pointer_of(&bench).unwrap();
        let second = bench.stage(2, 20, "");
        let anchors = anchors(0);
        let early = T0 + 20 - 1000;
        let report = run(&bench, &FakeGpgv::official(), &anchors, early);
        assert_eq!(report.outcome, Outcome::Clock);
        assert_eq!(pointer_of(&bench).unwrap(), before);
        assert_eq!(status_of(&bench).serial, Some(first.serial));
        // Later, with the clock right, the same index goes in.
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        let after = pointer_of(&bench).unwrap();
        assert_eq!(after.serial, second.serial);
        assert_eq!(after.floors.get("hyprnux"), Some(&second.serial));
        // Five minutes of skew are allowed, as everywhere else.
        let third = bench.stage(3, 400, "");
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 400 - 299);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        assert_eq!(pointer_of(&bench).unwrap().serial, third.serial);
    }

    #[test]
    fn test_a_developers_index_is_not_admitted_by_a_plain_fetch() {
        let bench = Bench::new("admit-");
        bench.stage(1, 10, "");
        let anchors = anchors(0);
        let report = run(&bench, &FakeGpgv::developer(), &anchors, T0 + 70);
        assert_eq!(report.outcome, Outcome::LocalNotChosen, "{report:?}");
        assert_eq!(report.reason, None);
        assert_eq!(report.anchor, None);
        assert_eq!(report.serial, None);
        let detail = report.detail.as_deref().unwrap();
        assert!(detail.contains("local:dev"), "{detail}");
        // Nothing is written but the status: no series, no object, no pointer
        // and so no floor.
        assert_eq!(pointer_of(&bench), None);
        assert_eq!(Bench::names(bench.store.root()), [".lock", "status.json"]);
        let stamp = Timestamp::from_unix_seconds(T0 + 70).unwrap().to_string();
        assert_eq!(
            status_of(&bench),
            CatalogStatus {
                schema: 1,
                last_check: stamp,
                outcome: Outcome::LocalNotChosen,
                reason: None,
                anchor: None,
                serial: None,
            }
        );
        let text = fs::read_to_string(bench.store_path(STATUS_FILE)).unwrap();
        assert!(text.contains("\"outcome\":\"local-not-chosen\""), "{text}");
        let copy = fs::read_to_string(bench.tmp.path().join("run/catalog.json")).unwrap();
        assert_eq!(copy, text);
    }

    #[test]
    fn test_a_developers_index_that_is_not_chosen_leaves_the_series_and_the_floors() {
        let bench = Bench::new("admit-");
        let anchors = anchors(0);
        let first = admitted(&bench, 1, 10, &[]);
        let before = pointer_of(&bench).unwrap();
        assert_eq!(before.floors.get("local:dev"), None);
        let objects = Bench::names(&bench.store_path("objects"));
        let series = Bench::names(&bench.store_path("series"));
        // The series is above the official one, so no floor refuses it: only
        // the choice of the administrator is missing.
        let local = bench.stage(2, 20, OLD_THING);
        let report = run(&bench, &FakeGpgv::developer(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::LocalNotChosen, "{report:?}");
        assert_eq!(pointer_of(&bench).unwrap(), before);
        assert!(before.withdrawn.is_empty());
        assert_eq!(Bench::names(&bench.store_path("objects")), objects);
        assert_eq!(Bench::names(&bench.store_path("series")), series);
        // The status says it and still names the series now current.
        let status = status_of(&bench);
        assert_eq!(status.outcome, Outcome::LocalNotChosen);
        assert_eq!(status.anchor.as_deref(), Some("hyprnux"));
        assert_eq!(status.serial, Some(first.serial));
        // The administrator chose that catalogue: the same index goes in.
        let report = run_local(&bench, &FakeGpgv::developer(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        assert_eq!(report.anchor.as_deref(), Some("local:dev"));
        assert_eq!(report.serial, Some(local.serial));
        let pointer = pointer_of(&bench).unwrap();
        assert_eq!(pointer.anchor, dev());
        assert_eq!(pointer.serial, local.serial);
        assert_eq!(pointer.floors.get("local:dev"), Some(&local.serial));
        assert_eq!(pointer.floors.get("hyprnux"), Some(&first.serial));
        assert_eq!(pointer.withdrawn.len(), 1);
        assert_eq!(pointer.withdrawn[0].signer, dev());
        assert_eq!(status_of(&bench).outcome, Outcome::Admitted);
    }

    // The administrator names the one local anchor that signs the catalogue
    // chosen as the source. Another local anchor that signed an index the
    // source serves is a signer nobody chose: nothing is written but the
    // status, and the floor of that anchor stays where it was.
    #[test]
    fn test_a_local_index_is_admitted_only_from_the_anchor_that_was_named() {
        let bench = Bench::new("admit-");
        let anchors = anchors_with_other(0);
        let first = admitted(&bench, 1, 10, &[]);
        let before = pointer_of(&bench).unwrap();
        let objects = Bench::names(&bench.store_path("objects"));
        bench.stage(2, 20, "");
        let other = FakeGpgv::other_developer();
        let report = run_local(&bench, &other, &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::LocalNotChosen, "{report:?}");
        assert_eq!(pointer_of(&bench).unwrap(), before);
        assert_eq!(before.floors.get("local:other"), None);
        assert_eq!(Bench::names(&bench.store_path("objects")), objects);
        assert_eq!(status_of(&bench).serial, Some(first.serial));
        // With no signer named, no local anchor goes in.
        let report = run(&bench, &other, &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::LocalNotChosen, "{report:?}");
        let report = run(&bench, &FakeGpgv::developer(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::LocalNotChosen, "{report:?}");
        assert_eq!(pointer_of(&bench).unwrap(), before);
        // The named anchor still goes in, and only its floor is raised.
        let report = run_local(&bench, &FakeGpgv::developer(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        let pointer = pointer_of(&bench).unwrap();
        assert_eq!(pointer.anchor, dev());
        assert_eq!(pointer.floors.get("local:other"), None);
    }

    #[test]
    fn test_a_series_at_or_below_the_floor_is_refused() {
        let bench = Bench::new("admit-");
        let anchors = anchors(0);
        let newest = admitted(&bench, 2, 20, &[]);
        let before = pointer_of(&bench).unwrap();
        // Older, signed, within its dates: a replay.
        bench.stage(1, 10, "");
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::BelowFloor, "{report:?}");
        assert_eq!(pointer_of(&bench).unwrap(), before);
        // The same series with other bytes is a replay too.
        bench.stage(3, 20, "");
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::BelowFloor, "{report:?}");
        assert_eq!(pointer_of(&bench).unwrap(), before);
        // The same bytes are the series already admitted.
        bench.stage(2, 20, "");
        fs::write(bench.fetch_path(FETCH_INDEX_FILE), &newest.index).unwrap();
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::Unchanged, "{report:?}");
        assert_eq!(status_of(&bench).outcome, Outcome::Unchanged);
        // Above it goes in.
        bench.stage(4, 30, "");
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 90);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
    }

    #[test]
    fn test_the_floor_is_kept_for_each_source_and_never_goes_down() {
        let bench = Bench::new("admit-");
        let anchors = anchors(0);
        let official = admitted(&bench, 1, 20, &[]);
        // A developer's index older than the official one: another source,
        // another floor.
        let local = bench.stage(2, 15, "");
        let report = run_local(&bench, &FakeGpgv::developer(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        assert_eq!(report.anchor.as_deref(), Some("local:dev"));
        let pointer = pointer_of(&bench).unwrap();
        assert_eq!(pointer.anchor, dev());
        assert_eq!(pointer.serial, local.serial);
        assert_eq!(pointer.floors.get("hyprnux"), Some(&official.serial));
        assert_eq!(pointer.floors.get("local:dev"), Some(&local.serial));
        // The official floor holds although the pointer names a developer's
        // series: an official replay under it is refused.
        bench.stage(3, 10, "");
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::BelowFloor, "{report:?}");
        // Above it, the official index takes the pointer back, and the floor
        // of the developer's source stays.
        let next = bench.stage(4, 30, "");
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 90);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        let pointer = pointer_of(&bench).unwrap();
        assert_eq!(pointer.anchor, Signer::Hyprnux);
        assert_eq!(pointer.floors.get("hyprnux"), Some(&next.serial));
        assert_eq!(pointer.floors.get("local:dev"), Some(&local.serial));
        // A developer's replay at or under its own floor is refused.
        bench.stage(5, 15, "");
        let report = run_local(&bench, &FakeGpgv::developer(), &anchors, T0 + 90);
        assert_eq!(report.outcome, Outcome::BelowFloor, "{report:?}");
        bench.stage(6, 12, "");
        let report = run_local(&bench, &FakeGpgv::developer(), &anchors, T0 + 90);
        assert_eq!(report.outcome, Outcome::BelowFloor, "{report:?}");
    }

    #[test]
    fn test_the_floor_of_the_package_is_the_series_shipped_and_nothing_under() {
        let bench = Bench::new("admit-");
        let staged = bench.stage(1, 10, "");
        // The series of the package itself is a legitimate index.
        let at_floor = anchors(staged.serial);
        let report = run(&bench, &FakeGpgv::official(), &at_floor, T0 + 70);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");

        let other = Bench::new("admit-");
        other.stage(1, 10, "");
        let above = anchors(staged.serial + 1);
        let report = run(&other, &FakeGpgv::official(), &above, T0 + 70);
        assert_eq!(report.outcome, Outcome::BelowFloor, "{report:?}");
        assert_eq!(pointer_of(&other), None);
        // The floor of the package is the official source's alone: a
        // developer's index is not held to it.
        let report = run_local(&other, &FakeGpgv::developer(), &above, T0 + 70);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
    }

    #[test]
    fn test_withdrawals_are_kept_with_their_signer() {
        let bench = Bench::new("admit-");
        let anchors = anchors(0);
        bench.stage(1, 10, OLD_THING);
        run(&bench, &FakeGpgv::official(), &anchors, T0 + 70);
        let pointer = pointer_of(&bench).unwrap();
        assert_eq!(pointer.withdrawn.len(), 1);
        let kept = &pointer.withdrawn[0];
        assert_eq!(kept.signer, Signer::Hyprnux);
        assert_eq!(kept.name, name("old-thing"));
        assert_eq!(kept.below, None);
        assert_eq!(kept.note.as_deref(), Some("Corrupts data."));

        // A developer's index withdraws the same name and another one.
        let dev_list = "- name: old-thing\n  reason: other\n- name: dev-thing\n  reason: other\n";
        bench.stage(2, 20, dev_list);
        let report = run_local(&bench, &FakeGpgv::developer(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        let pointer = pointer_of(&bench).unwrap();
        let keys: Vec<(String, String)> = pointer.withdrawn.iter().map(Retained::key).collect();
        let word = |signer: &str, droplet: &str| (signer.to_string(), droplet.to_string());
        assert_eq!(
            keys,
            [
                word("hyprnux", "old-thing"),
                word("local:dev", "dev-thing"),
                word("local:dev", "old-thing")
            ]
        );
        // The official entry is the official one, untouched.
        assert_eq!(pointer.withdrawn[0], *kept);

        // An official index that no longer lists it, and a developer's that
        // lists nothing, lift nothing.
        bench.stage(3, 30, "");
        run(&bench, &FakeGpgv::official(), &anchors, T0 + 90);
        bench.stage(4, 25, "");
        run_local(&bench, &FakeGpgv::developer(), &anchors, T0 + 90);
        let pointer = pointer_of(&bench).unwrap();
        assert_eq!(pointer.withdrawn.len(), 3);
        assert_eq!(pointer.withdrawn[0], *kept);
    }

    #[test]
    fn test_a_developers_withdrawals_reach_only_its_own_droplets() {
        let bench = Bench::new("admit-");
        let anchors = anchors(0);
        bench.stage(1, 10, OLD_THING);
        run(&bench, &FakeGpgv::official(), &anchors, T0 + 70);
        let dev_list = "- name: dev-thing\n  reason: other\n- name: old-thing\n  reason: other\n";
        bench.stage(2, 20, dev_list);
        run_local(&bench, &FakeGpgv::developer(), &anchors, T0 + 80);
        let pointer = pointer_of(&bench).unwrap();
        let hits = |droplet: &str, origin: &Origin| {
            let droplet = name(droplet);
            pointer
                .withdrawn
                .iter()
                .any(|kept| kept.applies_to(&droplet, 1, origin))
        };
        let package = Origin::Package;
        let official = Origin::Catalog(Signer::Hyprnux);
        let developer = Origin::Catalog(dev());
        // The official withdrawal reaches every origin.
        for origin in [&package, &official, &developer] {
            assert!(hits("old-thing", origin));
        }
        // The developer's own reaches its own droplets, and only them.
        assert!(hits("dev-thing", &developer));
        assert!(!hits("dev-thing", &package));
        assert!(!hits("dev-thing", &official));
        assert!(!hits(
            "dev-thing",
            &Origin::Catalog(Signer::parse("local:other").unwrap())
        ));
    }

    #[test]
    fn test_merge_never_lifts_a_withdrawal() {
        let all = |droplet: &str| withdrawal(droplet, None);
        let old = [
            Retained::from_index(&Signer::Hyprnux, &all("a")),
            Retained::from_index(&Signer::Hyprnux, &withdrawal("b", Some(3))),
            Retained::from_index(&dev(), &all("a")),
        ];
        let listed = [
            // Weaker than what is kept: the kept one stays.
            withdrawal("a", Some(2)),
            // Stronger: replaces.
            withdrawal("b", Some(5)),
            // Equal: the new entry, with its new text.
            Withdrawal {
                note: Some("New text.".to_string()),
                ..withdrawal("c", None)
            },
        ];
        let merged = merge_withdrawals(&old, &Signer::Hyprnux, &listed);
        let shown: Vec<(String, String, Option<u32>)> = merged
            .iter()
            .map(|kept| (kept.signer.to_string(), kept.name.to_string(), kept.below))
            .collect();
        let row = |signer: &str, droplet: &str, below: Option<u32>| {
            (signer.to_string(), droplet.to_string(), below)
        };
        assert_eq!(
            shown,
            [
                row("hyprnux", "a", None),
                row("hyprnux", "b", Some(5)),
                row("hyprnux", "c", None),
                row("local:dev", "a", None)
            ]
        );
        let again = merge_withdrawals(&merged, &Signer::Hyprnux, &listed);
        assert_eq!(again, merged);
        // Equal reach and a new text: the new text.
        let same = [withdrawal("c", None)];
        let merged = merge_withdrawals(
            &merged,
            &Signer::Hyprnux,
            &[Withdrawal {
                note: Some("Newer.".to_string()),
                ..same[0].clone()
            }],
        );
        let c = merged.iter().find(|kept| kept.name == name("c")).unwrap();
        assert_eq!(c.note.as_deref(), Some("Newer."));
    }

    #[test]
    fn test_floors_and_withdrawals_are_bounded() {
        let signed = |signer: Signer| SignedIndex {
            signer,
            key: hyprnux_settings_attest::documents::AnchorKey {
                signing: hyprnux_settings_attest::ids::Fingerprint::parse(&"A".repeat(40)).unwrap(),
                primary: hyprnux_settings_attest::ids::Fingerprint::parse(&"B".repeat(40)).unwrap(),
            },
            index: crate::catalog::index::parse_index(&stub_index()).unwrap(),
        };
        let mut floors = BTreeMap::new();
        for n in 0..MAX_FLOORS {
            floors.insert(format!("local:dev-{n}"), 5);
        }
        let full = Pointer {
            anchor: Signer::parse("local:dev-0").unwrap(),
            serial: 5,
            sha256: Digest::of(b"x"),
            withdrawn: Vec::new(),
            floors,
        };
        let refused = next_pointer(Some(&full), &signed(Signer::Hyprnux), Digest::of(b"y"));
        assert!(matches!(
            refused,
            Err(Ended {
                outcome: Outcome::StoreFull,
                ..
            })
        ));
        let known = next_pointer(
            Some(&full),
            &signed(Signer::parse("local:dev-3").unwrap()),
            Digest::of(b"y"),
        );
        assert!(known.is_ok());
    }

    /// The smallest index there is, canonical.
    fn stub_index() -> Vec<u8> {
        let issued = Timestamp::from_unix_seconds(T0 + 100).unwrap().to_string();
        let expires = Timestamp::from_unix_seconds(T0 + 200).unwrap().to_string();
        let value = serde_json::json!({
            "type": crate::catalog::index::INDEX_TYPE,
            "serial": T0 + 100,
            "issued": issued,
            "expires": expires,
            "droplets": [],
            "withdrawn": [],
        });
        hyprnux_settings_attest::to_canonical(&value).unwrap()
    }

    /// The object files of the staged droplet, in the fetch folder.
    fn fetch_objects(bench: &Bench, staged: &Staged) -> Vec<PathBuf> {
        staged
            .objects
            .iter()
            .map(|digest| bench.fetch_path(&format!("objects/{digest}")))
            .collect()
    }

    #[test]
    fn test_an_object_that_is_not_what_the_index_says_admits_nothing() {
        let bench = Bench::new("admit-");
        let staged = bench.stage(1, 10, "");
        let anchors = anchors(0);
        let files = fetch_objects(&bench, &staged);
        assert_eq!(files.len(), 2);
        for path in &files {
            let original = fs::read(path).unwrap();
            // Other bytes under the right name.
            let mut forged = original.clone();
            forged.push(b' ');
            fs::write(path, &forged).unwrap();
            let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 70);
            assert_eq!(report.outcome, Outcome::BadFiles, "forged: {report:?}");
            // Same size, other bytes.
            let mut flipped = original.clone();
            flipped[0] ^= 1;
            fs::write(path, &flipped).unwrap();
            let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 70);
            assert_eq!(report.outcome, Outcome::BadFiles, "flipped: {report:?}");
            // Missing.
            fs::remove_file(path).unwrap();
            let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 70);
            assert_eq!(report.outcome, Outcome::BadFiles, "missing: {report:?}");
            // A link, even to the right bytes.
            let target = bench.tmp.path().join("target");
            fs::write(&target, &original).unwrap();
            symlink(&target, path).unwrap();
            let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 70);
            assert_eq!(report.outcome, Outcome::BadFiles, "link: {report:?}");
            fs::remove_file(path).unwrap();
            fs::write(path, &original).unwrap();
            fs::set_permissions(path, Permissions::from_mode(0o644)).unwrap();
        }
        // Nothing of those passes is left: no pointer, no series, no work.
        assert_eq!(pointer_of(&bench), None);
        let names = Bench::names(bench.store.root());
        assert!(!names.iter().any(|n| n.starts_with(".new-")), "{names:?}");
        assert!(Bench::names(&bench.store_path("series")).is_empty());
        assert!(Bench::names(&bench.store_path("objects")).is_empty());
        // And with the right bytes back, it goes in.
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 70);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
    }

    #[test]
    fn test_only_the_versions_of_the_edition_need_their_objects() {
        let bench = Bench::new("admit-");
        bench.stage(1, 10, "");
        let anchors = anchors(0);
        fs::remove_dir_all(bench.fetch_path(FETCH_OBJECTS_DIR)).unwrap();
        let runner = FakeGpgv::official();
        let community = bench.request(&runner, &anchors, T0 + 70, &[]);
        let report = admit(&community).unwrap();
        assert_eq!(report.outcome, Outcome::BadFiles, "{report:?}");
        // The version is published for the community only: a pro machine
        // takes the index without its objects.
        let pro = AdmitRequest {
            edition: Edition::Pro,
            ..community
        };
        let report = admit(&pro).unwrap();
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        assert!(Bench::names(&bench.store_path("objects")).is_empty());
        // The cleanup copes with a series whose manifests were never there.
        assert_eq!(report.cleaned, Cleaned::default());
    }

    #[test]
    fn test_names_found_in_the_fetch_folder_are_never_used() {
        let bench = Bench::new("admit-");
        let staged = bench.stage(1, 10, "");
        let fetch = bench.fetch.root();
        put(fetch, "objects/not-a-digest", b"x");
        put(fetch, "extra.json", b"x");
        let unlisted = Digest::of(b"unlisted");
        put(fetch, &format!("objects/{unlisted}"), b"unlisted");
        let anchors = anchors(0);
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 70);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        let mut wanted: Vec<String> = staged.objects.iter().map(Digest::to_string).collect();
        wanted.sort();
        assert_eq!(Bench::names(&bench.store_path("objects")), wanted);
        assert_eq!(
            Bench::names(bench.store.root()),
            [".lock", "objects", "pointer.json", "series", "status.json"]
        );
    }

    #[test]
    fn test_a_store_that_is_full_keeps_the_old_series() {
        let bench = Bench::new("admit-");
        let first = admitted(&bench, 1, 10, &[]);
        let before = pointer_of(&bench).unwrap();
        let root = bench.store.open().unwrap().unwrap();
        let used = bench.store.size(&root).unwrap();
        let small = bench.store.clone().with_max_bytes(used + 10);
        bench.stage(2, 20, "");
        let anchors = anchors(0);
        let runner = FakeGpgv::official();
        let request = AdmitRequest {
            store: &small,
            ..bench.request(&runner, &anchors, T0 + 80, &[])
        };
        let report = admit(&request).unwrap();
        assert_eq!(report.outcome, Outcome::StoreFull, "{report:?}");
        assert_eq!(pointer_of(&bench).unwrap(), before);
        let status = status_of(&bench);
        assert_eq!(status.outcome, Outcome::StoreFull);
        assert_eq!(status.serial, Some(first.serial));
        let names = Bench::names(bench.store.root());
        assert!(!names.iter().any(|n| n.starts_with(".new-")), "{names:?}");
        assert_eq!(
            Bench::names(&bench.store_path("series")),
            [format!("official-{}", first.serial)]
        );
        // With room, the same index goes in.
        let report = run(&bench, &runner, &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
    }

    #[test]
    fn test_a_cut_admission_is_cleaned_at_the_next_pass() {
        let bench = Bench::new("admit-");
        admitted(&bench, 1, 10, &[]);
        let work = format!(".new-{}", "a".repeat(32));
        fs::create_dir(bench.store_path(&work)).unwrap();
        fs::write(bench.store_path(&format!("{work}/half")), b"half").unwrap();
        let orphan = bench.store_path("series/official-1790009999");
        fs::create_dir(&orphan).unwrap();
        fs::write(orphan.join("index.json"), b"half").unwrap();
        let second = bench.stage(2, 20, "");
        let anchors = anchors(0);
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        assert_eq!(report.cleaned.work, 1);
        assert_eq!(report.cleaned.series, 1);
        assert!(!bench.store_path(&work).exists());
        assert!(!orphan.exists());
        assert_eq!(
            Bench::names(&bench.store_path("series")),
            [
                format!("official-{}", second.serial - 10),
                format!("official-{}", second.serial)
            ]
        );
    }

    #[test]
    fn test_a_pointer_that_is_broken_stops_the_pass_and_is_not_overwritten() {
        let bench = Bench::new("admit-");
        admitted(&bench, 1, 10, &[]);
        bench.stage(2, 20, "");
        let pointer = bench.store_path(POINTER_FILE);
        fs::write(&pointer, b"broken").unwrap();
        let anchors = anchors(0);
        let report = run(&bench, &FakeGpgv::official(), &anchors, T0 + 80);
        assert_eq!(report.outcome, Outcome::StoreError, "{report:?}");
        assert_eq!(fs::read(&pointer).unwrap(), b"broken");
        assert_eq!(status_of(&bench).outcome, Outcome::StoreError);
        assert_eq!(status_of(&bench).serial, None);
        assert!(report.notes.iter().any(|n| n.starts_with("cleanup")));
        assert_eq!(Bench::names(&bench.store_path("series")).len(), 1);
    }

    #[test]
    fn test_a_copy_of_the_status_that_fails_is_a_note_not_an_error() {
        let bench = Bench::new("admit-");
        bench.stage(1, 10, "");
        let anchors = anchors(0);
        let runner = FakeGpgv::official();
        let stranger = OperationWriter::new(bench.tmp.path().join("run"), bench.uid + 1);
        let request = AdmitRequest {
            status_copy: Some(&stranger),
            ..bench.request(&runner, &anchors, T0 + 70, &[])
        };
        let report = admit(&request).unwrap();
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        assert_eq!(report.notes.len(), 1);
        assert!(
            report.notes[0].starts_with("catalog.json"),
            "{:?}",
            report.notes
        );
        assert_eq!(status_of(&bench).outcome, Outcome::Admitted);
        assert!(!bench.tmp.path().join("run/catalog.json").exists());
        // No copy asked for: none made, no note.
        bench.stage(2, 20, "");
        let request = AdmitRequest {
            status_copy: None,
            ..bench.request(&runner, &anchors, T0 + 80, &[])
        };
        let report = admit(&request).unwrap();
        assert!(report.notes.is_empty(), "{:?}", report.notes);
    }

    // Once the pointer is replaced the series is admitted, whatever happens
    // to the note about it: a status that cannot be written is a note of the
    // report, as the failed copy is, and the cleanup still runs. A pass that
    // admitted nothing and cannot note why still fails as a whole.
    #[test]
    fn test_a_status_that_cannot_be_written_after_publication_is_a_note() {
        let bench = Bench::new("admit-");
        let staged = bench.stage(1, 10, "");
        bench.store.ensure().unwrap();
        // A folder in the place of `status.json`: the file cannot replace it.
        fs::create_dir(bench.store_path(STATUS_FILE)).unwrap();
        let work = format!(".new-{}", "a".repeat(32));
        fs::create_dir(bench.store_path(&work)).unwrap();
        fs::write(bench.store_path(&format!("{work}/half")), b"half").unwrap();
        let anchors = anchors(0);
        let runner = FakeGpgv::official();
        let report = run(&bench, &runner, &anchors, T0 + 70);
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        assert_eq!(report.serial, Some(staged.serial));
        assert_eq!(report.anchor.as_deref(), Some("hyprnux"));
        assert_eq!(report.notes.len(), 1, "{:?}", report.notes);
        let note = &report.notes[0];
        assert!(note.starts_with("status.json"), "{note}");
        assert_eq!(pointer_of(&bench).unwrap().serial, staged.serial);
        // The cleanup ran: the leftover is gone, and so is the temporary
        // file of the failed write.
        assert_eq!(report.cleaned.work, 1);
        assert!(!bench.store_path(&work).exists());
        assert!(bench.store_path(STATUS_FILE).is_dir());
        assert_eq!(
            Bench::names(bench.store.root()),
            [".lock", "objects", "pointer.json", "series", "status.json"]
        );
        // The copy of the status is still made, and says admitted.
        let copy = fs::read_to_string(bench.tmp.path().join("run/catalog.json")).unwrap();
        assert!(copy.contains("\"outcome\":\"admitted\""), "{copy}");
        // A pass that admitted nothing, and cannot note why, is an error.
        fs::write(bench.fetch_path(RESULT_FILE), "off\n").unwrap();
        let again = admit(&bench.request(&runner, &anchors, T0 + 90, &[]));
        assert!(matches!(again, Err(AdmitError::Store(_))), "{again:?}");
    }

    #[test]
    fn test_the_copy_of_the_status_is_written_under_the_folder_lock() {
        let bench = Bench::new("admit-");
        admitted(&bench, 1, 10, &[]);
        let copy = bench.tmp.path().join("run/catalog.json");
        let first = fs::read(&copy).unwrap();
        // Another process holds the lock of the folder: the write waits the
        // bound, gives up with a note, and the old copy stays whole.
        let holder = fs::File::open(bench.tmp.path().join("run/.lock")).unwrap();
        holder.lock().unwrap();
        let quick = bench.run.clone().with_lock_wait(Duration::from_millis(50));
        bench.stage(2, 20, "");
        let anchors = anchors(0);
        let runner = FakeGpgv::official();
        let request = AdmitRequest {
            status_copy: Some(&quick),
            ..bench.request(&runner, &anchors, T0 + 80, &[])
        };
        let report = admit(&request).unwrap();
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
        assert_eq!(report.notes.len(), 1, "{:?}", report.notes);
        assert!(
            report.notes[0].contains("the write is skipped"),
            "{:?}",
            report.notes
        );
        assert_eq!(fs::read(&copy).unwrap(), first);
        // The status of the store is its own, and is current.
        assert_eq!(status_of(&bench).serial, Some(T0 as u64 + 20));
        drop(holder);
        bench.stage(3, 30, "");
        let report = run(&bench, &runner, &anchors, T0 + 90);
        assert!(report.notes.is_empty(), "{:?}", report.notes);
        assert_eq!(
            fs::read(&copy).unwrap(),
            fs::read(bench.store_path(STATUS_FILE)).unwrap()
        );
    }

    #[test]
    fn test_pinned_digests_survive_the_cleanup_of_the_pass() {
        let bench = Bench::new("admit-");
        let first = admitted(&bench, 1, 10, &[]);
        let anchors = anchors(0);
        let runner = FakeGpgv::official();
        for (version, at) in [(2, 20), (3, 30)] {
            bench.stage(version, at, "");
            let request = bench.request(&runner, &anchors, T0 + at + 60, &first.objects);
            assert_eq!(admit(&request).unwrap().outcome, Outcome::Admitted);
        }
        let objects = Bench::names(&bench.store_path("objects"));
        for digest in &first.objects {
            assert!(objects.contains(&digest.to_string()), "{digest}");
        }
        assert_eq!(objects.len(), 6);
    }

    // When the caller cannot say which digests are needed, the old series go
    // but every object stays, and the report says why.
    #[test]
    fn test_unknown_pins_keep_every_object_and_say_so() {
        let bench = Bench::new("admit-");
        admitted(&bench, 1, 10, &[]);
        let anchors = anchors(0);
        let runner = FakeGpgv::official();
        for (version, at) in [(2, 20), (3, 30)] {
            bench.stage(version, at, "");
            let request = AdmitRequest {
                pinned: None,
                ..bench.request(&runner, &anchors, T0 + at + 60, &[])
            };
            let report = admit(&request).unwrap();
            assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
            assert_eq!(report.cleaned.objects, 0);
            assert_eq!(report.notes, [KEPT_EVERY_OBJECT.to_string()]);
        }
        assert_eq!(Bench::names(&bench.store_path("series")).len(), 2);
        assert_eq!(Bench::names(&bench.store_path("objects")).len(), 6);
    }

    #[test]
    fn test_admit_source_reaches_nothing_but_the_store_and_the_status_copy() {
        // The pass never starts a program but the runner it is given, never
        // opens the network and never writes outside the two folders: the
        // source of this module names none of them.
        let source = include_str!("admit.rs");
        let code = source.split("\n#[cfg(test)]").next().unwrap();
        for word in [
            "Command",
            "TcpStream",
            "UdpSocket",
            "curl",
            "std::net",
            "std::process",
        ] {
            assert!(!code.contains(&format!("{word}::")), "{word}");
            assert!(!code.contains(&format!("use {word}")), "{word}");
        }
    }
}

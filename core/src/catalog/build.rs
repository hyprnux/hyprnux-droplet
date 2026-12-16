//! Building a publication: the unsigned index and the objects of a new
//! series of the catalogue.
//!
//! The inputs are the shipped droplets folder, the committed list of
//! withdrawals, the previous publication when there is one, the time now and
//! the promotions the publisher asks for. The output goes to an empty folder
//! laid out like the catalogue branch (see [`super::layout`]): the objects
//! that the previous publication does not hold yet, the unsigned index in
//! canonical form, and `latest`. Nothing here signs, asks, commits or
//! pushes: the signature and the commit belong to the tool that calls this
//! code.
//!
//! The droplets are read by the same discovery and the same payload reader
//! as `hyprnux-droplet validate`, so a version that the engine would refuse
//! is never published. Every refusal is decided before the first byte is
//! written; and every document written is parsed again by the rules of
//! [`super::index`] before it is written.
//!
//! The rules of a series:
//!
//! - a version published for the first time starts in the community edition
//!   only; a version already published keeps its editions and its date;
//! - a promotion widens the editions of one published version, up to the
//!   edition named and every edition before it in the order of the index;
//! - the versions the previous index lists are kept, four at most for each
//!   droplet: the oldest go when a fifth comes;
//! - `issued` is the time now, the series is its UNIX time and must go past
//!   the previous series, and `expires` is the longest life an index may
//!   have.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

pub use hyprnux_settings_attest::ids::UnixTime;
use hyprnux_settings_attest::{to_canonical, Digest, Timestamp};
use serde::Deserialize;
use serde_json::{json, Value};
use thiserror::Error;

use super::index::{
    edition_rank, parse_index, parse_manifest, Index, IndexDroplet, IndexError, VersionEntry,
    Withdrawal, INDEX_TYPE, MANIFEST_TYPE, MAX_INDEX_BYTES, MAX_LIFETIME_SECONDS, MAX_VERSIONS,
};
use super::layout::{
    index_path, latest_line, object_path, parse_latest, read_file, read_path, FileError,
    LATEST_PATH, MAX_LATEST_BYTES,
};
use super::select::{select_version, Skip};
use crate::core::discovery::{self, SourceSpec, Trust, DROPLET_FILE_NAME, MAX_DROPLET_FILE_BYTES};
use crate::core::droplet::DROPLET_FORMAT;
use crate::core::edition::Edition;
use crate::core::types::DropletName;
use crate::core::yaml_bounds::expands_past;

/// The file of the committed withdrawals, in the droplets folder.
pub const WITHDRAWN_FILE_NAME: &str = "withdrawn.yaml";
/// A list of withdrawals larger than this is refused unread: 256 entries of
/// the longest kind fit well below it.
pub const MAX_WITHDRAWN_FILE_BYTES: u64 = 128 * 1024;
/// What a list of withdrawals may expand to once its YAML aliases are
/// replayed: twice the file cap (see the `yaml_bounds` module).
const MAX_WITHDRAWN_EXPANDED: usize = 2 * MAX_WITHDRAWN_FILE_BYTES as usize;
/// The largest object read back from a previous publication: the largest
/// file a manifest can list.
const MAX_OBJECT_BYTES: u64 = MAX_DROPLET_FILE_BYTES;
/// What an old `droplet.yaml` may expand to once its YAML aliases are
/// replayed: twice the cap on the object.
const MAX_OBJECT_EXPANDED: usize = 2 * MAX_OBJECT_BYTES as usize;

/// Why a publication was not built. Every refusal is decided before
/// anything is written to the output folder.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BuildError {
    /// A droplet the engine would refuse, or one whose payload cannot be
    /// read.
    #[error("the droplets do not validate: {0}")]
    Invalid(String),
    /// A folder or a file of the output that could not be written.
    #[error("{path}: {why}")]
    Io { path: String, why: String },
    /// The list of withdrawals is not of its grammar.
    #[error("the list of withdrawals is refused: {0}")]
    Withdrawn(String),
    /// The previous publication cannot be used.
    #[error("the previous publication cannot be used: {0}")]
    Previous(String),
    /// The time now cannot be a series.
    #[error("the time cannot be a series: {0}")]
    Clock(String),
    /// A series does not go past the previous one.
    #[error("series {serial} does not go past the previous series {previous}")]
    SerialNotIncreasing { serial: u64, previous: u64 },
    /// A published version has other bytes than the ones published.
    #[error(
        "{name} {version} is already published with other bytes (manifest {published}, \
         now {built}): raise its version"
    )]
    BytesChanged {
        name: String,
        version: u32,
        published: String,
        built: String,
    },
    /// A withdrawal of the previous index is gone from the list, or no
    /// longer reaches as far.
    #[error("the previous index withdraws {0}, and the list no longer does, or not as far")]
    WithdrawalLost(String),
    /// A withdrawal leaves a droplet that is not withdrawn without one of
    /// its prerequisites.
    #[error(
        "withdrawing {withdrawn} leaves {droplet}, which is not withdrawn, \
         without a prerequisite in {edition}"
    )]
    PrerequisiteWithdrawn {
        droplet: String,
        withdrawn: String,
        edition: Edition,
    },
    /// The versions published for an edition are not closed by `requires`.
    #[error(
        "{edition} is not closed by requires: {droplet} requires {required}, \
         which is not published for it"
    )]
    EditionNotClosed {
        edition: Edition,
        droplet: String,
        required: String,
    },
    /// A promotion that is not written as `NAME@VERSION=EDITION`.
    #[error("promotion refused: {0}")]
    Promotion(String),
    /// A promotion of a version the index does not list.
    #[error("cannot promote {name} {version}: no such version is published")]
    UnknownPromotion { name: String, version: u32 },
    /// The output folder holds something already.
    #[error("the output folder {0} is not empty")]
    OutNotEmpty(String),
    /// The index built does not pass the parse of [`super::index`].
    #[error("the index built does not pass its own parse: {0}")]
    SelfCheck(IndexError),
    /// A document has no canonical form.
    #[error("a document cannot be written in canonical form: {0}")]
    Encode(String),
}

/// One edition added to one published version: `NAME@VERSION=EDITION`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Promotion {
    pub name: DropletName,
    pub version: u32,
    /// Pro or enterprise: every version starts in community.
    pub edition: Edition,
}

impl FromStr for Promotion {
    type Err = BuildError;

    fn from_str(text: &str) -> Result<Self, BuildError> {
        let refuse = BuildError::Promotion;
        let shape = || refuse(format!("{text:?} is not NAME@VERSION=EDITION"));
        let (target, edition) = text.split_once('=').ok_or_else(shape)?;
        let (name, version) = target.split_once('@').ok_or_else(shape)?;
        let name = DropletName::new(name.to_string()).map_err(|e| refuse(e.to_string()))?;
        let version = version
            .parse::<u32>()
            .map_err(|_| refuse(format!("{version:?} is not a version number")))?;
        let edition = Edition::from_str(edition).map_err(|e| refuse(e.to_string()))?;
        if edition == Edition::Community {
            return Err(refuse(
                "every version starts in community: promote to pro or enterprise".to_string(),
            ));
        }
        Ok(Self {
            name,
            version,
            edition,
        })
    }
}

/// `droplets/withdrawn.yaml`: a YAML list with the grammar of the entries of
/// `withdrawn` in the index. Each entry is a [`Withdrawal`], which refuses an
/// unknown key, so a typo can never leave a withdrawal off. The engine reads
/// the same file through this type. A missing file, an empty one and one
/// that holds only comments all mean that nothing is withdrawn.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct WithdrawnFile(Vec<Withdrawal>);

impl WithdrawnFile {
    /// Reads the list from its text.
    pub fn parse(text: &str) -> Result<Self, BuildError> {
        let blank = |line: &str| line.trim().is_empty() || line.trim_start().starts_with('#');
        if text.lines().all(blank) {
            return Ok(Self(Vec::new()));
        }
        // Aliases must not get around the cap on the file.
        if expands_past(text, MAX_WITHDRAWN_EXPANDED) {
            return Err(BuildError::Withdrawn(format!(
                "larger than {MAX_WITHDRAWN_FILE_BYTES} bytes"
            )));
        }
        serde_yaml::from_str(text).map_err(|e| BuildError::Withdrawn(flat(&e.to_string())))
    }

    /// Reads the file at `path`; a file that is not there is an empty list.
    pub fn read(path: &Path) -> Result<Self, BuildError> {
        match read_path(path, MAX_WITHDRAWN_FILE_BYTES) {
            Ok(bytes) => {
                let text = String::from_utf8(bytes)
                    .map_err(|_| BuildError::Withdrawn("not UTF-8".to_string()))?;
                Self::parse(&text)
            }
            Err(FileError::Missing) => Ok(Self(Vec::new())),
            Err(other) => Err(BuildError::Withdrawn(format!(
                "{}: {other}",
                path.display()
            ))),
        }
    }

    /// The entries, in the order of the file.
    pub fn entries(&self) -> &[Withdrawal] {
        &self.0
    }

    /// The entries sorted by name, as the index lists them. A name listed
    /// twice is refused: the index has one withdrawal for each droplet.
    pub fn into_sorted(self) -> Result<Vec<Withdrawal>, BuildError> {
        let mut entries = self.0;
        entries.sort_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
        match entries.windows(2).find(|pair| pair[0].name == pair[1].name) {
            Some(pair) => Err(BuildError::Withdrawn(format!(
                "{} is listed twice",
                pair[0].name
            ))),
            None => Ok(entries),
        }
    }
}

/// What a build is asked to do.
#[derive(Debug, Clone, Copy)]
pub struct BuildRequest<'a> {
    /// The shipped droplets folder: `<name>/droplet.yaml` and its payload.
    pub droplets: &'a Path,
    /// The list of withdrawals; a file that is not there means none.
    pub withdrawn: &'a Path,
    /// The previous publication, laid out like the catalogue branch.
    pub previous: Option<&'a Path>,
    /// The folder to write: empty, or not there yet.
    pub out: &'a Path,
    /// The time now: the series is its UNIX time.
    pub now: UnixTime,
    pub promotions: &'a [Promotion],
}

/// What a build wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Built {
    pub serial: u64,
    /// Objects written to the output folder.
    pub written: usize,
    /// Objects the previous publication holds already, not written again.
    pub reused: usize,
}

/// The series of a publication: its number and its dates.
struct Series {
    serial: u64,
    issued: Timestamp,
    expires: Timestamp,
}

impl Series {
    /// The series at `now`, which must go past the previous series.
    fn at(now: UnixTime, previous: Option<&Previous>) -> Result<Self, BuildError> {
        let clock = |why: &str| BuildError::Clock(format!("{}: {why}", now.0));
        let serial = u64::try_from(now.0).map_err(|_| clock("before 1970"))?;
        parse_latest(latest_line(serial).as_bytes()).map_err(clock)?;
        match previous {
            Some(before) if serial <= before.index.serial => {
                return Err(BuildError::SerialNotIncreasing {
                    serial,
                    previous: before.index.serial,
                });
            }
            _ => {}
        }
        let date =
            |seconds: i64| Timestamp::from_unix_seconds(seconds).ok_or_else(|| clock("not a date"));
        Ok(Self {
            serial,
            issued: date(now.0)?,
            expires: date(now.0 + MAX_LIFETIME_SECONDS)?,
        })
    }
}

/// The previous publication: its folder and its current index.
struct Previous {
    dir: PathBuf,
    index: Index,
}

/// One droplet read from the shipped folder, with everything a manifest and
/// the objects need.
struct Shipped {
    name: DropletName,
    version: u32,
    requires: Vec<DropletName>,
    /// The canonical bytes of the manifest, and their digest.
    manifest: Vec<u8>,
    digest: Digest,
    /// Every file of the manifest with the digest of its bytes.
    files: Vec<(Digest, Vec<u8>)>,
}

/// Builds the publication of a new series into `request.out`.
pub fn build(request: &BuildRequest<'_>) -> Result<Built, BuildError> {
    check_out(request.out)?;
    let previous = request.previous.map(read_previous).transpose()?;
    let series = Series::at(request.now, previous.as_ref())?;
    let shipped = read_shipped(request.droplets)?;
    let withdrawn = WithdrawnFile::read(request.withdrawn)?.into_sorted()?;
    if let Some(before) = &previous {
        check_withdrawals_kept(before, &withdrawn)?;
    }
    let mut droplets = assemble(previous.as_ref(), &shipped, &series.issued)?;
    promote(&mut droplets, request.promotions)?;
    let needs = Requirements {
        shipped: &shipped,
        previous: previous.as_ref(),
    };
    check_closed(&droplets, &withdrawn, &needs)?;
    let objects = live_objects(&shipped, &droplets);
    emit(
        request.out,
        &series,
        &droplets,
        &withdrawn,
        &objects,
        previous.as_ref(),
    )
}

/// Issues the previous index again, unchanged in content, with a new
/// `issued`, a new series and a new `expires`: the gesture that keeps a
/// catalogue fresh before its index expires. No object is written.
pub fn refresh(previous: &Path, out: &Path, now: UnixTime) -> Result<Built, BuildError> {
    check_out(out)?;
    let before = read_previous(previous)?;
    let series = Series::at(now, Some(&before))?;
    emit(
        out,
        &series,
        &before.index.droplets,
        &before.index.withdrawn,
        &BTreeMap::new(),
        Some(&before),
    )
}

/// The output folder must be empty, or not there yet.
fn check_out(out: &Path) -> Result<(), BuildError> {
    match fs::read_dir(out) {
        Ok(mut entries) => match entries.next() {
            None => Ok(()),
            Some(_) => Err(BuildError::OutNotEmpty(out.display().to_string())),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(BuildError::Io {
            path: out.display().to_string(),
            why: error.to_string(),
        }),
    }
}

/// One text on one line, so that a refusal fits one line of an error stream.
fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn previous_file(rel: &str, error: FileError) -> BuildError {
    BuildError::Previous(format!("{rel}: {error}"))
}

/// Reads `latest` of the previous publication and the index it names.
fn read_previous(dir: &Path) -> Result<Previous, BuildError> {
    let latest =
        read_file(dir, LATEST_PATH, MAX_LATEST_BYTES).map_err(|e| previous_file(LATEST_PATH, e))?;
    let serial = parse_latest(&latest)
        .map_err(|why| BuildError::Previous(format!("{LATEST_PATH}: {why}")))?;
    let rel = index_path(serial);
    let bytes = read_file(dir, &rel, MAX_INDEX_BYTES as u64).map_err(|e| previous_file(&rel, e))?;
    let index = parse_index(&bytes).map_err(|e| BuildError::Previous(format!("{rel}: {e}")))?;
    if index.serial != serial {
        return Err(BuildError::Previous(format!(
            "{rel} carries serial {}",
            index.serial
        )));
    }
    Ok(Previous {
        dir: dir.to_path_buf(),
        index,
    })
}

/// The object of the previous publication named `digest`, when it holds
/// one. An object whose bytes do not hash to its name is an error: it
/// must never stand in for the real one.
fn read_object(dir: &Path, digest: &Digest) -> Result<Option<Vec<u8>>, BuildError> {
    let rel = object_path(digest);
    match read_file(dir, &rel, MAX_OBJECT_BYTES) {
        Ok(bytes) if Digest::of(&bytes) == *digest => Ok(Some(bytes)),
        Ok(_) => Err(BuildError::Previous(format!(
            "{rel} does not hash to its name"
        ))),
        Err(FileError::Missing) => Ok(None),
        Err(other) => Err(previous_file(&rel, other)),
    }
}

/// The one field of an old `droplet.yaml` that the closure of the editions
/// needs. Other keys are not read: a version published by an older engine
/// must stay readable.
#[derive(Deserialize)]
struct KeptRequirements {
    #[serde(default)]
    requires: Vec<DropletName>,
}

/// The prerequisites of a version that only the previous publication holds,
/// read from its objects.
fn kept_requires(
    previous: &Previous,
    name: &DropletName,
    entry: &VersionEntry,
) -> Result<Vec<DropletName>, BuildError> {
    let version = entry.version;
    let lacks = |what: &str| BuildError::Previous(format!("{name} {version} lacks its {what}"));
    let manifest = read_object(&previous.dir, &entry.manifest)?.ok_or_else(|| lacks("manifest"))?;
    let manifest = parse_manifest(&manifest)
        .map_err(|e| BuildError::Previous(format!("the manifest of {name} {version}: {e}")))?;
    let yaml = manifest
        .files
        .iter()
        .find(|file| file.path.as_str() == DROPLET_FILE_NAME)
        .ok_or_else(|| lacks(DROPLET_FILE_NAME))?;
    let bytes =
        read_object(&previous.dir, &yaml.sha256)?.ok_or_else(|| lacks(DROPLET_FILE_NAME))?;
    // Aliases must not get around the cap on the object.
    let text = std::str::from_utf8(&bytes).unwrap_or("");
    if expands_past(text, MAX_OBJECT_EXPANDED) {
        return Err(BuildError::Previous(format!(
            "{DROPLET_FILE_NAME} of {name} {version}: larger than {MAX_OBJECT_BYTES} bytes"
        )));
    }
    let kept: KeptRequirements = serde_yaml::from_slice(&bytes).map_err(|e| {
        BuildError::Previous(format!(
            "{DROPLET_FILE_NAME} of {name} {version}: {}",
            flat(&e.to_string())
        ))
    })?;
    Ok(kept.requires)
}

/// Where the prerequisites of a published version come from: the shipped
/// folder when the version is there, else the previous publication.
struct Requirements<'a> {
    shipped: &'a [Shipped],
    previous: Option<&'a Previous>,
}

impl Requirements<'_> {
    fn of(&self, name: &DropletName, entry: &VersionEntry) -> Result<Vec<DropletName>, BuildError> {
        let shipped = self.shipped.iter().find(|built| {
            built.name == *name && built.version == entry.version && built.digest == entry.manifest
        });
        if let Some(built) = shipped {
            return Ok(built.requires.clone());
        }
        match self.previous {
            Some(previous) => kept_requires(previous, name, entry),
            None => Err(BuildError::Previous(format!(
                "no publication holds {name} {}",
                entry.version
            ))),
        }
    }
}

/// Reads every droplet of the shipped folder by the discovery and the
/// payload reader that `hyprnux-droplet validate` uses. Any issue refuses
/// the whole folder: a link that was not followed or a droplet that was set
/// aside is a droplet nobody would find in the publication.
fn read_shipped(folder: &Path) -> Result<Vec<Shipped>, BuildError> {
    let spec = SourceSpec::dir(folder.to_path_buf(), Trust::root_and_euid()).applied();
    let found = discovery::discover(&[spec]);
    if !found.issues.is_empty() {
        let issues: Vec<String> = found
            .issues
            .iter()
            .map(|issue| flat(&issue.to_string()))
            .collect();
        return Err(BuildError::Invalid(issues.join("; ")));
    }
    found.droplets.iter().map(shipped_of).collect()
}

/// The manifest and the objects of one droplet that discovery kept.
fn shipped_of(found: &discovery::DiscoveredDroplet) -> Result<Shipped, BuildError> {
    let droplet = &found.droplet;
    let name = &droplet.name;
    let invalid = |why: String| BuildError::Invalid(format!("{name}: {}", flat(&why)));
    let access = found
        .access
        .as_ref()
        .ok_or_else(|| invalid("its folder was not kept open".to_string()))?;
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let yaml = access.yaml_bytes().map_err(|e| invalid(e.to_string()))?;
    files.insert(DROPLET_FILE_NAME.to_string(), yaml);
    let patches = droplet.patches.values().map(|patch| &patch.file);
    let copied = droplet.files.iter().map(|file| &file.source);
    for rel in patches.chain(copied) {
        if files.contains_key(rel.as_str()) {
            continue;
        }
        let payload = access.read(rel).map_err(|e| invalid(e.to_string()))?;
        files.insert(rel.as_str().to_string(), payload.bytes);
    }
    let listed: Vec<Value> = files
        .iter()
        .map(|(path, bytes)| file_value(path, bytes))
        .collect();
    let value = json!({
        "type": MANIFEST_TYPE,
        "name": name.as_str(),
        "version": droplet.version.as_u32(),
        "files": listed,
    });
    let manifest = to_canonical(&value).map_err(|e| invalid(e.to_string()))?;
    parse_manifest(&manifest).map_err(|e| invalid(e.to_string()))?;
    Ok(Shipped {
        name: name.clone(),
        version: droplet.version.as_u32(),
        requires: droplet.requires.clone(),
        digest: Digest::of(&manifest),
        manifest,
        files: files
            .into_values()
            .map(|bytes| (Digest::of(&bytes), bytes))
            .collect(),
    })
}

/// One entry of the `files` of a manifest.
fn file_value(path: &str, bytes: &[u8]) -> Value {
    let digest = Digest::of(bytes);
    json!({
        "path": path,
        "size": bytes.len(),
        "sha256": digest.as_str(),
    })
}

/// A withdrawal of the previous index must still be in the list, and must
/// still reach every version it reached: in version 1 a withdrawal is never
/// forgotten.
fn check_withdrawals_kept(previous: &Previous, list: &[Withdrawal]) -> Result<(), BuildError> {
    for old in &previous.index.withdrawn {
        let kept = list
            .iter()
            .any(|new| new.name == old.name && reaches_as_far(new, old));
        if !kept {
            return Err(BuildError::WithdrawalLost(old.name.to_string()));
        }
    }
    Ok(())
}

/// Whether `new` hits every version that `old` hits: no `below` hits all of
/// them, and a higher `below` hits more.
fn reaches_as_far(new: &Withdrawal, old: &Withdrawal) -> bool {
    match (new.below, old.below) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(new_below), Some(old_below)) => new_below >= old_below,
    }
}

/// The droplets of the new index: what the previous index lists, plus the
/// shipped versions that it does not list yet, four versions at most for
/// each droplet.
fn assemble(
    previous: Option<&Previous>,
    shipped: &[Shipped],
    issued: &Timestamp,
) -> Result<Vec<IndexDroplet>, BuildError> {
    let mut table: BTreeMap<String, IndexDroplet> = BTreeMap::new();
    if let Some(before) = previous {
        for droplet in &before.index.droplets {
            table.insert(droplet.name.to_string(), droplet.clone());
        }
    }
    for built in shipped {
        let droplet = table
            .entry(built.name.to_string())
            .or_insert_with(|| IndexDroplet {
                name: built.name.clone(),
                versions: Vec::new(),
            });
        match droplet.versions.iter().find(|v| v.version == built.version) {
            Some(published) if published.manifest != built.digest => {
                return Err(BuildError::BytesChanged {
                    name: built.name.to_string(),
                    version: built.version,
                    published: published.manifest.to_string(),
                    built: built.digest.to_string(),
                });
            }
            Some(_) => {}
            None => droplet.versions.push(VersionEntry {
                version: built.version,
                format: DROPLET_FORMAT,
                editions: vec![Edition::Community],
                published: issued.clone(),
                manifest: built.digest.clone(),
            }),
        }
    }
    let mut droplets: Vec<IndexDroplet> = table.into_values().collect();
    for droplet in &mut droplets {
        droplet.versions.sort_by_key(|entry| entry.version);
        let surplus = droplet.versions.len().saturating_sub(MAX_VERSIONS);
        droplet.versions.drain(..surplus);
    }
    Ok(droplets)
}

/// Widens the editions of the versions the promotions name. An edition is
/// never taken away, and a promotion to an edition also gives every edition
/// before it in the order of the index, so that a version is never offered
/// to the slower editions without the faster ones.
fn promote(droplets: &mut [IndexDroplet], promotions: &[Promotion]) -> Result<(), BuildError> {
    for promotion in promotions {
        let entry = droplets
            .iter_mut()
            .find(|droplet| droplet.name == promotion.name)
            .and_then(|droplet| {
                droplet
                    .versions
                    .iter_mut()
                    .find(|entry| entry.version == promotion.version)
            })
            .ok_or_else(|| BuildError::UnknownPromotion {
                name: promotion.name.to_string(),
                version: promotion.version,
            })?;
        for edition in Edition::ALL {
            let wanted = edition_rank(edition) <= edition_rank(promotion.edition);
            if wanted && !entry.editions.contains(&edition) {
                entry.editions.push(edition);
            }
        }
        entry.editions.sort_by_key(|edition| edition_rank(*edition));
    }
    Ok(())
}

/// For each edition, the version a machine takes of each droplet (the
/// selection of [`super::select`]) must have every prerequisite published
/// for the same edition and not withdrawn. A prerequisite that a withdrawal
/// took away is told apart from one that was never published for the
/// edition.
fn check_closed(
    droplets: &[IndexDroplet],
    withdrawals: &[Withdrawal],
    needs: &Requirements<'_>,
) -> Result<(), BuildError> {
    for edition in Edition::ALL {
        for droplet in droplets {
            let Some(chosen) = select_version(droplet, edition, withdrawals).chosen else {
                continue;
            };
            for required in needs.of(&droplet.name, chosen)? {
                let provider = droplets.iter().find(|other| other.name == required);
                let Some(provider) = provider else {
                    return Err(BuildError::EditionNotClosed {
                        edition,
                        droplet: droplet.name.to_string(),
                        required: required.to_string(),
                    });
                };
                let selection = select_version(provider, edition, withdrawals);
                if selection.chosen.is_some() {
                    continue;
                }
                let taken_away = selection
                    .skipped
                    .iter()
                    .any(|skipped| matches!(skipped.why, Skip::Withdrawn(_)));
                return Err(if taken_away {
                    BuildError::PrerequisiteWithdrawn {
                        droplet: droplet.name.to_string(),
                        withdrawn: required.to_string(),
                        edition,
                    }
                } else {
                    BuildError::EditionNotClosed {
                        edition,
                        droplet: droplet.name.to_string(),
                        required: required.to_string(),
                    }
                });
            }
        }
    }
    Ok(())
}

/// The manifests and the files of the shipped versions that the new index
/// lists, each once, by digest.
fn live_objects<'a>(
    shipped: &'a [Shipped],
    droplets: &[IndexDroplet],
) -> BTreeMap<Digest, &'a [u8]> {
    let mut objects: BTreeMap<Digest, &[u8]> = BTreeMap::new();
    for built in shipped {
        let listed = droplets.iter().any(|droplet| {
            droplet.name == built.name
                && droplet.versions.iter().any(|v| v.version == built.version)
        });
        if !listed {
            continue;
        }
        objects.insert(built.digest.clone(), built.manifest.as_slice());
        for (digest, bytes) in &built.files {
            objects.insert(digest.clone(), bytes.as_slice());
        }
    }
    objects
}

fn withdrawal_value(withdrawal: &Withdrawal) -> Value {
    let mut entry = json!({
        "name": withdrawal.name.as_str(),
        "reason": withdrawal.reason.as_str(),
    });
    if let Some(below) = withdrawal.below {
        entry["below"] = json!(below);
    }
    if let Some(note) = &withdrawal.note {
        entry["note"] = json!(note);
    }
    if let Some(better) = &withdrawal.replaced_by {
        entry["replacedBy"] = json!(better.as_str());
    }
    entry
}

fn version_value(entry: &VersionEntry) -> Value {
    let editions: Vec<&str> = entry.editions.iter().map(|e| e.as_str()).collect();
    json!({
        "version": entry.version,
        "format": entry.format,
        "editions": editions,
        "published": entry.published.as_str(),
        "manifest": entry.manifest.as_str(),
    })
}

fn droplet_value(droplet: &IndexDroplet) -> Value {
    let versions: Vec<Value> = droplet.versions.iter().map(version_value).collect();
    json!({
        "name": droplet.name.as_str(),
        "versions": versions,
    })
}

/// The canonical bytes of the index, parsed again by the rules of
/// [`super::index`] before they leave this function.
fn index_bytes(
    series: &Series,
    droplets: &[IndexDroplet],
    withdrawn: &[Withdrawal],
) -> Result<Vec<u8>, BuildError> {
    let droplets: Vec<Value> = droplets.iter().map(droplet_value).collect();
    let withdrawn: Vec<Value> = withdrawn.iter().map(withdrawal_value).collect();
    let value = json!({
        "type": INDEX_TYPE,
        "serial": series.serial,
        "issued": series.issued.as_str(),
        "expires": series.expires.as_str(),
        "droplets": droplets,
        "withdrawn": withdrawn,
    });
    let bytes = to_canonical(&value).map_err(|e| BuildError::Encode(e.to_string()))?;
    parse_index(&bytes).map_err(BuildError::SelfCheck)?;
    Ok(bytes)
}

/// Writes the publication: the objects that the previous publication does
/// not hold, then the index, then `latest`. Every file is made new, never
/// written over.
fn emit(
    out: &Path,
    series: &Series,
    droplets: &[IndexDroplet],
    withdrawn: &[Withdrawal],
    objects: &BTreeMap<Digest, &[u8]>,
    previous: Option<&Previous>,
) -> Result<Built, BuildError> {
    let index = index_bytes(series, droplets, withdrawn)?;
    let mut fresh: Vec<(&Digest, &[u8])> = Vec::new();
    for (digest, body) in objects {
        let held = match previous {
            Some(before) => read_object(&before.dir, digest)?.is_some(),
            None => false,
        };
        if !held {
            fresh.push((digest, *body));
        }
    }
    for &(digest, body) in &fresh {
        write_new(out, &object_path(digest), body)?;
    }
    write_new(out, &index_path(series.serial), &index)?;
    write_new(out, LATEST_PATH, latest_line(series.serial).as_bytes())?;
    Ok(Built {
        serial: series.serial,
        written: fresh.len(),
        reused: objects.len() - fresh.len(),
    })
}

fn write_new(root: &Path, rel: &str, bytes: &[u8]) -> Result<(), BuildError> {
    let path = root.join(rel);
    let failed = |error: io::Error| BuildError::Io {
        path: path.display().to_string(),
        why: error.to_string(),
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(failed)?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&path)
        .map_err(failed)?;
    file.write_all(bytes).map_err(failed)?;
    file.sync_all().map_err(failed)
}

/// Folders and droplets that the tests of this module and of
/// [`super::check`] build in a scratch folder.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The first time of the tests, in seconds.
    pub const T0: i64 = 1_790_000_000;

    /// Creates `rel` under `root`, every new folder with mode 0755, as the
    /// discovery asks of a source.
    pub fn mkdirs(root: &Path, rel: &str) -> PathBuf {
        let mut dir = root.to_path_buf();
        for part in rel.split('/') {
            dir.push(part);
            if !dir.exists() {
                fs::create_dir(&dir).unwrap();
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        dir
    }

    /// Writes `bytes` at `root/rel` with mode 0644.
    pub fn put(root: &Path, rel: &str, bytes: &[u8]) {
        if let Some((parent, _)) = rel.rsplit_once('/') {
            mkdirs(root, parent);
        }
        let path = root.join(rel);
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    /// The `droplet.yaml` of a droplet with one selector.
    pub fn yaml(name: &str, version: u32, requires: &[&str]) -> String {
        let requires = requires.join(", ");
        format!(
            "name: {name}\nversion: {version}\ndescription: \"test\"\n\
             selectors:\n  - type: pci\n    vendor: \"8086\"\nrequires: [{requires}]\n"
        )
    }

    /// Ships the droplet `name` at `version` in `root/droplets`.
    pub fn ship(root: &Path, name: &str, version: u32, requires: &[&str]) {
        let text = yaml(name, version, requires);
        put(
            root,
            &format!("droplets/{name}/droplet.yaml"),
            text.as_bytes(),
        );
    }

    /// Builds `root/droplets` into `root/<out>` at `now`, after the
    /// publication in `root/<previous>`, with the promotions written as on
    /// the command line.
    pub fn build_in(
        root: &Path,
        previous: Option<&str>,
        out: &str,
        now: i64,
        promotions: &[&str],
    ) -> Result<Built, BuildError> {
        let droplets = root.join("droplets");
        let withdrawn = droplets.join(WITHDRAWN_FILE_NAME);
        let previous = previous.map(|dir| root.join(dir));
        let promotions: Vec<Promotion> = promotions
            .iter()
            .map(|text| text.parse().unwrap())
            .collect();
        build(&BuildRequest {
            droplets: &droplets,
            withdrawn: &withdrawn,
            previous: previous.as_deref(),
            out: &root.join(out),
            now: UnixTime(now),
            promotions: &promotions,
        })
    }

    /// The current index of the publication in `dir`.
    pub fn read_index(dir: &Path) -> Index {
        let latest = fs::read(dir.join(LATEST_PATH)).unwrap();
        let serial = parse_latest(&latest).unwrap();
        parse_index(&fs::read(dir.join(index_path(serial))).unwrap()).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use hyprnux_settings_attest::ids::DAY_SECONDS;
    use tempfile::TempDir;

    fn scratch() -> TempDir {
        crate::test_dirs::scratch("catalog-build-")
    }

    fn serial_of(now: i64) -> u64 {
        u64::try_from(now).unwrap()
    }

    /// The versions of `name` in the index of the publication in `dir`.
    fn versions_of(dir: &Path, name: &str) -> Vec<VersionEntry> {
        let index = read_index(dir);
        let name = DropletName::new(name.to_string()).unwrap();
        index.droplet(&name).unwrap().versions.clone()
    }

    fn nothing_written(root: &Path, out: &str) {
        let out = root.join(out);
        assert!(!out.exists() || fs::read_dir(&out).unwrap().next().is_none());
    }

    // The droplets this package ships pass the builder, and every version in
    // the index carries the format of this engine: the fingerprint droplet
    // uses the `family` selector, which an engine of format 1 cannot read.
    #[test]
    fn test_the_shipped_droplets_build_at_the_format_of_the_engine() {
        let tmp = scratch();
        let droplets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../droplets");
        let out = tmp.path().join("out");
        build(&BuildRequest {
            droplets: &droplets,
            withdrawn: &droplets.join(WITHDRAWN_FILE_NAME),
            previous: None,
            out: &out,
            now: UnixTime(T0),
            promotions: &[],
        })
        .unwrap();

        let versions = versions_of(&out, "fingerprint-reader");
        let [entry] = versions.as_slice() else {
            panic!("{versions:?}");
        };
        assert_eq!(entry.version, 1);
        assert_eq!(entry.format, DROPLET_FORMAT);
    }

    #[test]
    fn test_build_of_two_droplets_is_a_publication_l1_parses() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "base", 1, &[]);
        ship(root, "app", 2, &["base"]);
        let built = build_in(root, None, "out", T0, &[]).unwrap();
        assert_eq!(built.serial, serial_of(T0));
        assert_eq!((built.written, built.reused), (4, 0));
        let out = root.join("out");
        let latest = fs::read_to_string(out.join(LATEST_PATH)).unwrap();
        assert_eq!(latest, format!("{T0}\n"));
        let bytes = fs::read(out.join(index_path(serial_of(T0)))).unwrap();
        assert_ne!(bytes.last(), Some(&b'\n'));
        let index = parse_index(&bytes).unwrap();
        assert_eq!(index.kind, INDEX_TYPE);
        assert_eq!(index.serial, serial_of(T0));
        assert_eq!(index.issued.seconds(), T0);
        assert_eq!(index.expires.seconds(), T0 + 45 * DAY_SECONDS);
        assert!(index.withdrawn.is_empty());
        let names: Vec<&str> = index.droplets.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["app", "base"]);
        for droplet in &index.droplets {
            let [entry] = droplet.versions.as_slice() else {
                panic!("{droplet:?}");
            };
            assert_eq!(entry.editions, [Edition::Community]);
            assert_eq!(entry.format, DROPLET_FORMAT);
            assert_eq!(entry.published, index.issued);
            let manifest = fs::read(out.join(object_path(&entry.manifest))).unwrap();
            assert_eq!(Digest::of(&manifest), entry.manifest);
            let manifest = parse_manifest(&manifest).unwrap();
            assert_eq!(manifest.name, droplet.name);
            assert_eq!(manifest.version, entry.version);
            let [file] = manifest.files.as_slice() else {
                panic!("{manifest:?}");
            };
            assert_eq!(file.path.as_str(), DROPLET_FILE_NAME);
            let object = fs::read(out.join(object_path(&file.sha256))).unwrap();
            assert_eq!(object.len() as u64, file.size);
            assert_eq!(Digest::of(&object), file.sha256);
        }
    }

    #[test]
    fn test_patch_and_files_are_listed_in_the_manifest() {
        let tmp = scratch();
        let root = tmp.path();
        let text = format!(
            "{}patches:\n  /etc/hyprnux/hyprland.d/40-droplet-cam.lua:\n    mode: append\n    \
             file: patch.lua\nfiles:\n  - source: files/tuning.yaml\n    \
             target: /etc/libcamera/ipa/tuning.yaml\n",
            yaml("cam", 1, &[])
        );
        put(root, "droplets/cam/droplet.yaml", text.as_bytes());
        put(root, "droplets/cam/patch.lua", b"-- patch\n");
        put(root, "droplets/cam/files/tuning.yaml", b"a: 1\n");
        let built = build_in(root, None, "out", T0, &[]).unwrap();
        assert_eq!(built.written, 4);
        let out = root.join("out");
        let versions = versions_of(&out, "cam");
        let entry = &versions[0];
        let manifest = fs::read(out.join(object_path(&entry.manifest))).unwrap();
        let manifest = parse_manifest(&manifest).unwrap();
        let paths: Vec<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["droplet.yaml", "files/tuning.yaml", "patch.lua"]);
        let patch = &manifest.files[2];
        assert_eq!(patch.sha256, Digest::of(b"-- patch\n"));
        assert_eq!(patch.size, 9);
        let tuning = fs::read(out.join(object_path(&manifest.files[1].sha256))).unwrap();
        assert_eq!(tuning, b"a: 1\n");
    }

    #[test]
    fn test_edition_not_closed_by_requires_is_refused() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "base", 1, &[]);
        ship(root, "app", 2, &["base"]);
        let error = build_in(root, None, "out", T0, &["app@2=pro"]).unwrap_err();
        let BuildError::EditionNotClosed {
            edition,
            droplet,
            required,
        } = &error
        else {
            panic!("{error:?}");
        };
        assert_eq!(*edition, Edition::Pro);
        assert_eq!((droplet.as_str(), required.as_str()), ("app", "base"));
        nothing_written(root, "out");
        // The same promotion with its prerequisite is closed.
        build_in(root, None, "out", T0, &["app@2=pro", "base@1=pro"]).unwrap();
    }

    #[test]
    fn test_requirement_missing_from_the_index_is_not_closed() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "app", 2, &["ghost"]);
        let error = build_in(root, None, "out", T0, &[]).unwrap_err();
        assert!(
            matches!(&error, BuildError::EditionNotClosed { required, .. } if required == "ghost"),
            "{error:?}"
        );
        nothing_written(root, "out");
    }

    #[test]
    fn test_requirements_of_a_kept_version_come_from_the_previous_objects() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "base", 1, &[]);
        ship(root, "app", 2, &["base"]);
        build_in(root, None, "out1", T0, &[]).unwrap();
        // The folder no longer ships `app`: the index keeps its version.
        fs::remove_dir_all(root.join("droplets/app")).unwrap();
        let error = build_in(root, Some("out1"), "out2", T0 + 60, &["app@2=pro"]).unwrap_err();
        assert!(
            matches!(&error, BuildError::EditionNotClosed { droplet, required, .. }
                if droplet == "app" && required == "base"),
            "{error:?}"
        );
        nothing_written(root, "out2");
        build_in(root, Some("out1"), "out2", T0 + 60, &[]).unwrap();
        let kept = versions_of(&root.join("out2"), "app");
        assert_eq!(kept, versions_of(&root.join("out1"), "app"));
    }

    #[test]
    fn test_withdrawal_leaving_a_prerequisite_missing_is_refused() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "base", 1, &[]);
        ship(root, "app", 2, &["base"]);
        let list = "- name: base\n  reason: broken\n  note: \"Corrupts data.\"\n";
        put(root, "droplets/withdrawn.yaml", list.as_bytes());
        let error = build_in(root, None, "out", T0, &[]).unwrap_err();
        let BuildError::PrerequisiteWithdrawn {
            droplet,
            withdrawn,
            edition,
        } = &error
        else {
            panic!("{error:?}");
        };
        assert_eq!((droplet.as_str(), withdrawn.as_str()), ("app", "base"));
        assert_eq!(*edition, Edition::Community);
        nothing_written(root, "out");
        // Withdrawing both leaves nothing that is not withdrawn.
        let both = format!("{list}- name: app\n  reason: superseded\n");
        put(root, "droplets/withdrawn.yaml", both.as_bytes());
        build_in(root, None, "out", T0, &[]).unwrap();
        let index = read_index(&root.join("out"));
        let names: Vec<&str> = index.withdrawn.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["app", "base"]);
    }

    #[test]
    fn test_published_version_whose_bytes_changed_is_refused() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "base", 1, &[]);
        build_in(root, None, "out1", T0, &[]).unwrap();
        let changed = yaml("base", 1, &[]).replace("test", "other");
        put(root, "droplets/base/droplet.yaml", changed.as_bytes());
        let error = build_in(root, Some("out1"), "out2", T0 + 60, &[]).unwrap_err();
        assert!(
            matches!(&error, BuildError::BytesChanged { name, version: 1, .. } if name == "base"),
            "{error:?}"
        );
        nothing_written(root, "out2");
        // A new version of the same droplet is the way forward.
        let next = yaml("base", 2, &[]).replace("test", "other");
        put(root, "droplets/base/droplet.yaml", next.as_bytes());
        build_in(root, Some("out1"), "out2", T0 + 60, &[]).unwrap();
        let versions = versions_of(&root.join("out2"), "base");
        assert_eq!(
            versions.iter().map(|v| v.version).collect::<Vec<_>>(),
            [1, 2]
        );
    }

    #[test]
    fn test_version_that_fails_validation_is_refused() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "base", 1, &[]);
        let no_selector = "name: bad\nversion: 1\ndescription: \"x\"\nselectors: []\n";
        put(root, "droplets/bad/droplet.yaml", no_selector.as_bytes());
        let error = build_in(root, None, "out", T0, &[]).unwrap_err();
        assert!(
            matches!(&error, BuildError::Invalid(why) if why.contains("bad")),
            "{error:?}"
        );
        assert!(!error.to_string().contains('\n'));
        nothing_written(root, "out");
        // A patch that names a file the folder does not hold is refused too.
        fs::remove_dir_all(root.join("droplets/bad")).unwrap();
        let text = format!(
            "{}patches:\n  /etc/hyprnux/hyprland.d/40-droplet-base.lua:\n    mode: append\n    \
             file: patch.lua\n",
            yaml("base", 1, &[])
        );
        put(root, "droplets/base/droplet.yaml", text.as_bytes());
        let error = build_in(root, None, "out", T0, &[]).unwrap_err();
        assert!(
            matches!(&error, BuildError::Invalid(why) if why.contains("patch.lua")),
            "{error:?}"
        );
        nothing_written(root, "out");
    }

    #[test]
    fn test_withdrawal_of_the_previous_index_cannot_disappear() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "base", 1, &[]);
        let list = "- name: old-thing\n  below: 3\n  reason: broken\n";
        put(root, "droplets/withdrawn.yaml", list.as_bytes());
        build_in(root, None, "out1", T0, &[]).unwrap();
        // Gone.
        fs::remove_file(root.join("droplets/withdrawn.yaml")).unwrap();
        let error = build_in(root, Some("out1"), "out2", T0 + 60, &[]).unwrap_err();
        assert_eq!(error, BuildError::WithdrawalLost("old-thing".to_string()));
        // Weaker: it no longer reaches version 2.
        let weaker = "- name: old-thing\n  below: 2\n  reason: broken\n";
        put(root, "droplets/withdrawn.yaml", weaker.as_bytes());
        let error = build_in(root, Some("out1"), "out2", T0 + 60, &[]).unwrap_err();
        assert!(matches!(error, BuildError::WithdrawalLost(_)), "{error:?}");
        nothing_written(root, "out2");
        // Stronger, or with another note, is fine.
        let stronger = "- name: old-thing\n  reason: malicious\n";
        put(root, "droplets/withdrawn.yaml", stronger.as_bytes());
        build_in(root, Some("out1"), "out2", T0 + 60, &[]).unwrap();
        let index = read_index(&root.join("out2"));
        assert_eq!(index.withdrawn[0].below, None);
    }

    #[test]
    fn test_promotion_of_an_unknown_name_or_version_is_refused() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "base", 1, &[]);
        for (text, name, version) in [("ghost@1=pro", "ghost", 1), ("base@9=pro", "base", 9)] {
            let error = build_in(root, None, "out", T0, &[text]).unwrap_err();
            let wanted = BuildError::UnknownPromotion {
                name: name.to_string(),
                version,
            };
            assert_eq!(error, wanted);
            nothing_written(root, "out");
        }
    }

    #[test]
    fn test_series_must_go_past_the_previous_one() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "base", 1, &[]);
        build_in(root, None, "out1", T0, &[]).unwrap();
        for now in [T0, T0 - 1] {
            let error = build_in(root, Some("out1"), "out2", now, &[]).unwrap_err();
            let wanted = BuildError::SerialNotIncreasing {
                serial: serial_of(now),
                previous: serial_of(T0),
            };
            assert_eq!(error, wanted);
        }
        for now in [-1, 999_999_999, 10_000_000_000] {
            let error = build_in(root, None, "out3", now, &[]).unwrap_err();
            assert!(matches!(error, BuildError::Clock(_)), "{now}: {error:?}");
        }
        nothing_written(root, "out2");
        nothing_written(root, "out3");
    }

    #[test]
    fn test_output_folder_must_be_empty() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "base", 1, &[]);
        put(root, "out/stray", b"x");
        let error = build_in(root, None, "out", T0, &[]).unwrap_err();
        assert!(matches!(error, BuildError::OutNotEmpty(_)), "{error:?}");
        fs::remove_file(root.join("out/stray")).unwrap();
        build_in(root, None, "out", T0, &[]).unwrap();
    }

    #[test]
    fn test_promotions_widen_editions_in_the_order_of_the_index() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "base", 1, &[]);
        ship(root, "app", 1, &["base"]);
        build_in(root, None, "out1", T0, &[]).unwrap();
        let first = read_index(&root.join("out1")).issued;
        build_in(root, Some("out1"), "out2", T0 + 100, &["base@1=pro"]).unwrap();
        let out2 = root.join("out2");
        let base = versions_of(&out2, "base");
        assert_eq!(base[0].editions, [Edition::Community, Edition::Pro]);
        let app = versions_of(&out2, "app");
        assert_eq!(app[0].editions, [Edition::Community]);
        // The date of the first publication is kept, and the objects of the
        // previous publication are not written again.
        assert_eq!(base[0].published, first);
        assert!(!out2.join("v1/objects").exists());
        // Enterprise also gives pro, and a later promotion never narrows.
        let all = ["base@1=enterprise", "app@1=enterprise"];
        build_in(root, Some("out2"), "out3", T0 + 200, &all).unwrap();
        let out3 = root.join("out3");
        assert_eq!(versions_of(&out3, "base")[0].editions, Edition::ALL);
        assert_eq!(versions_of(&out3, "app")[0].editions, Edition::ALL);
        build_in(root, Some("out3"), "out4", T0 + 300, &["base@1=pro"]).unwrap();
        assert_eq!(
            versions_of(&root.join("out4"), "base")[0].editions,
            Edition::ALL
        );
        assert_eq!(versions_of(&root.join("out4"), "base")[0].published, first);
    }

    #[test]
    fn test_existing_object_is_not_rewritten() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "base", 1, &[]);
        build_in(root, None, "out1", T0, &[]).unwrap();
        ship(root, "extra", 1, &[]);
        let built = build_in(root, Some("out1"), "out2", T0 + 60, &[]).unwrap();
        assert_eq!((built.written, built.reused), (2, 2));
        let held = versions_of(&root.join("out1"), "base")[0].manifest.clone();
        let object = object_path(&held);
        assert!(root.join("out1").join(&object).is_file());
        assert!(!root.join("out2").join(&object).exists());
        let extra = versions_of(&root.join("out2"), "extra")[0].manifest.clone();
        assert!(root.join("out2").join(object_path(&extra)).is_file());
        // A previous publication whose object is damaged is refused, never
        // taken for the real one.
        fs::write(root.join("out1").join(&object), b"damaged").unwrap();
        let error = build_in(root, Some("out1"), "out3", T0 + 120, &[]).unwrap_err();
        assert!(matches!(error, BuildError::Previous(_)), "{error:?}");
    }

    #[test]
    fn test_fifth_version_takes_the_place_of_the_oldest() {
        let tmp = scratch();
        let root = tmp.path();
        for number in 1..=5_u32 {
            ship(root, "base", number, &[]);
            let previous = (number > 1).then(|| format!("out{}", number - 1));
            let now = T0 + 60 * i64::from(number);
            let out = format!("out{number}");
            build_in(root, previous.as_deref(), &out, now, &[]).unwrap();
        }
        let versions = versions_of(&root.join("out5"), "base");
        let numbers: Vec<u32> = versions.iter().map(|v| v.version).collect();
        assert_eq!(numbers, [2, 3, 4, 5]);
        assert_eq!(versions[0].published.seconds(), T0 + 120);
    }

    #[test]
    fn test_droplet_that_left_the_folder_stays_published() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "base", 1, &[]);
        ship(root, "gone", 3, &[]);
        build_in(root, None, "out1", T0, &[]).unwrap();
        fs::remove_dir_all(root.join("droplets/gone")).unwrap();
        build_in(root, Some("out1"), "out2", T0 + 60, &[]).unwrap();
        let before = read_index(&root.join("out1"));
        let after = read_index(&root.join("out2"));
        assert_eq!(after.droplets, before.droplets);
    }

    #[test]
    fn test_refresh_reissues_the_previous_index() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "base", 1, &[]);
        ship(root, "app", 2, &["base"]);
        let list = "- name: old-thing\n  reason: malicious\n";
        put(root, "droplets/withdrawn.yaml", list.as_bytes());
        build_in(root, None, "out1", T0, &["base@1=pro", "app@2=pro"]).unwrap();
        let first = root.join("out1");
        let second = root.join("out2");
        let later = T0 + 3600;
        let built = refresh(&first, &second, UnixTime(later)).unwrap();
        assert_eq!(
            (built.serial, built.written, built.reused),
            (serial_of(later), 0, 0)
        );
        let before = read_index(&first);
        let after = read_index(&second);
        assert_eq!(after.droplets, before.droplets);
        assert_eq!(after.withdrawn, before.withdrawn);
        assert_eq!(after.serial, serial_of(later));
        assert_eq!(after.issued.seconds(), later);
        assert_eq!(after.expires.seconds(), later + 45 * DAY_SECONDS);
        assert!(!second.join("v1/objects").exists());
        let error = refresh(&first, &root.join("out3"), UnixTime(T0)).unwrap_err();
        assert!(
            matches!(error, BuildError::SerialNotIncreasing { .. }),
            "{error:?}"
        );
        let error = refresh(&second, &second, UnixTime(later + 1)).unwrap_err();
        assert!(matches!(error, BuildError::OutNotEmpty(_)), "{error:?}");
        let error = refresh(&root.join("none"), &root.join("out3"), UnixTime(later)).unwrap_err();
        assert!(matches!(error, BuildError::Previous(_)), "{error:?}");
    }

    #[test]
    fn test_withdrawn_file_grammar() {
        for blank in ["", "\n", "# only a comment\n\n  # another\n", "[]\n"] {
            assert!(
                WithdrawnFile::parse(blank).unwrap().entries().is_empty(),
                "{blank:?}"
            );
        }
        let text = "- name: b\n  reason: broken\n  below: 2\n  note: \"Fix.\"\n  replacedBy: a\n\
                    - name: a\n  reason: other\n";
        let file = WithdrawnFile::parse(text).unwrap();
        assert_eq!(file.entries().len(), 2);
        assert_eq!(
            file.entries()[0].replaced_by.as_ref().unwrap().as_str(),
            "a"
        );
        let sorted = file.into_sorted().unwrap();
        assert_eq!(sorted[0].name.as_str(), "a");
        assert_eq!(sorted[1].below, Some(2));
        for bad in [
            "- name: a\n  reason: other\n  why: x\n",
            "- name: a\n  reason: fun\n",
            "- name: A\n  reason: other\n",
            "- reason: other\n",
            "name: a\nreason: other\n",
            "- name: a\n  reason: other\n  below: -1\n",
        ] {
            let error = WithdrawnFile::parse(bad).unwrap_err();
            assert!(
                matches!(&error, BuildError::Withdrawn(_)),
                "{bad:?}: {error:?}"
            );
            assert!(!error.to_string().contains('\n'));
        }
        let twice =
            WithdrawnFile::parse("- name: a\n  reason: other\n- name: a\n  reason: broken\n");
        assert!(twice.unwrap().into_sorted().is_err());
        let tmp = scratch();
        assert!(WithdrawnFile::read(&tmp.path().join("none.yaml"))
            .unwrap()
            .entries()
            .is_empty());
        put(tmp.path(), "w.yaml", &[0xff, 0xfe]);
        assert!(WithdrawnFile::read(&tmp.path().join("w.yaml")).is_err());
    }

    // Aliases must not get around the cap on the file: a few kilobytes that
    // expand past twice the cap are refused like a file past the cap.
    #[test]
    fn test_withdrawn_aliases_past_the_bound_are_refused() {
        let rows = vec!["x"; 2000].join(", ");
        let refs = vec!["*rows"; 70].join(", ");
        let bomb = format!("rows: &rows [{rows}]\ncopies: [{refs}]\n");
        assert!((bomb.len() as u64) < MAX_WITHDRAWN_FILE_BYTES);
        let error = WithdrawnFile::parse(&bomb).unwrap_err();
        assert!(
            matches!(&error, BuildError::Withdrawn(why) if why.contains("larger than")),
            "{error:?}"
        );
    }

    #[test]
    fn test_withdrawal_that_the_index_cannot_hold_is_refused_before_writing() {
        let tmp = scratch();
        let root = tmp.path();
        ship(root, "base", 1, &[]);
        let long_note = "x".repeat(201);
        let list = format!("- name: old\n  reason: other\n  note: \"{long_note}\"\n");
        put(root, "droplets/withdrawn.yaml", list.as_bytes());
        let error = build_in(root, None, "out", T0, &[]).unwrap_err();
        assert!(matches!(error, BuildError::SelfCheck(_)), "{error:?}");
        nothing_written(root, "out");
    }

    #[test]
    fn test_promotion_grammar() {
        let ok: Promotion = "camera-ipu6@2=pro".parse().unwrap();
        assert_eq!(ok.name.as_str(), "camera-ipu6");
        assert_eq!((ok.version, ok.edition), (2, Edition::Pro));
        let ok: Promotion = "a@10=enterprise".parse().unwrap();
        assert_eq!((ok.version, ok.edition), (10, Edition::Enterprise));
        for bad in [
            "camera@2=community",
            "camera@2",
            "camera=pro",
            "Camera@2=pro",
            "camera@x=pro",
            "camera@-1=pro",
            "camera@2=gold",
            "camera@2=Pro",
            "@2=pro",
            "",
        ] {
            let error = bad.parse::<Promotion>().unwrap_err();
            assert!(
                matches!(error, BuildError::Promotion(_)),
                "{bad:?}: {error:?}"
            );
        }
    }

    // The publication tool never starts a process, reads no network and
    // asks for no root: its code names none of them.
    #[test]
    fn test_publication_code_starts_no_process() {
        let sources = [
            include_str!("build.rs"),
            include_str!("check.rs"),
            include_str!("layout.rs"),
        ];
        for source in sources {
            let code = source.split("\n#[cfg(test)]\n").next().unwrap();
            for forbidden in [
                "Command::new",
                "process::",
                "TcpStream",
                "UdpSocket",
                "geteuid",
            ] {
                assert!(!code.contains(forbidden), "{forbidden}");
            }
        }
    }
}

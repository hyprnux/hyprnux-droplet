//! Droplet discovery: one walk shared by every command that reads droplets.
//!
//! Rules:
//! - a file is a droplet only when it is named `droplet.yaml`; any other
//!   `.yaml` (a libcamera tuning file under `files/`, `*.droplet.yaml`) is
//!   ignored;
//! - `files/` folders and hidden folders (`.git`) are never walked;
//! - symbolic links are never followed (reported as a warning): every
//!   folder is opened from the one before it, by descriptor, without
//!   following a link, and `droplet.yaml` is read from its folder's
//!   descriptor;
//! - every source has owners it trusts: each folder and file must be owned
//!   by one of them and not be writable by group or others. In the system
//!   source (`/usr/share/hyprnux/droplets`, shipped by a signed package) a
//!   failing entry is skipped with an issue; any other source failing once
//!   is refused whole. A chained source checks every folder from `/`
//!   too (what root reads);
//! - only the system source keeps its droplets' folders open, for the one
//!   payload reader ([`super::payload`]): no other droplet is ever
//!   applied, unless root sets `local_apply` in repos.yaml: then the
//!   `local_dirs` folders keep theirs too and come first;
//! - a droplet of the verified catalogue is never found by this walk: it is
//!   read from the store and joined to what this walk found by
//!   [`crate::catalog::merge`], which says which copy wins;
//! - an invalid droplet is reported, never dropped silently;
//! - the first source given wins (system, then local folders, then git
//!   caches; local folders first with `local_apply`): the same name in a later one is ignored with a warning; the
//!   same name twice in one source refuses every copy; a name held twice
//!   among the local folders is set aside there and never hides the system
//!   copy;
//! - a droplet file whose aliases expand it past twice the size cap is
//!   refused as too large;
//! - per source, at most 256 `droplet.yaml`, 4096 entries per folder and
//!   256 issues: past any of them the whole source is refused, with one
//!   issue, never read in part.
//!
//! Discovery only reads: it never writes, never runs a process.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};
use thiserror::Error;

use super::droplet::Droplet;
use super::payload::PayloadAccess;
use super::types::{DropletName, RepoName};
use super::yaml_bounds::expands_past;
use crate::catalog::anchors::Signer;
use crate::catalog::build::{
    BuildError, WithdrawnFile, MAX_WITHDRAWN_FILE_BYTES, WITHDRAWN_FILE_NAME,
};
use crate::catalog::store::Retained;
use crate::error::DropletError;
use crate::repo::config::LocalApply;

/// Where packages install droplets, relative to the system root.
pub const SYSTEM_DROPLETS_DIR: &str = "usr/share/hyprnux/droplets";
/// The list of withdrawals a package ships beside the droplets, relative to
/// the system root. The walk reads only files named `droplet.yaml`, so this
/// sibling is never taken for a droplet.
pub const SYSTEM_WITHDRAWN_FILE: &str = "usr/share/hyprnux/droplets/withdrawn.yaml";
/// The only file name read as a droplet.
pub const DROPLET_FILE_NAME: &str = "droplet.yaml";
/// A `droplet.yaml` larger than this is refused unread.
pub const MAX_DROPLET_FILE_BYTES: u64 = 256 * 1024;
/// What a droplet may expand to once its YAML aliases are replayed: nodes
/// plus bytes of text, twice the file cap. A file with no alias spends about
/// its own size, so only an alias can reach this (see the `yaml_bounds` module).
const MAX_DROPLET_EXPANDED: usize = 2 * MAX_DROPLET_FILE_BYTES as usize;
/// Folders deeper than this under a source root are not walked.
pub const MAX_WALK_DEPTH: usize = 6;
/// More `droplet.yaml` than this in one source refuse the whole source,
/// with one issue.
pub const MAX_DROPLETS_PER_SOURCE: usize = 256;
/// A folder holding more entries than this refuses the whole source.
pub const MAX_DIR_ENTRIES: usize = 4096;
/// More issues than this in one source refuse the whole source.
pub const MAX_ISSUES_PER_SOURCE: usize = 256;
/// Folder holding a droplet's payload; never walked for droplets.
const PAYLOAD_DIR_NAME: &str = "files";

/// Where a droplet was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropletSource {
    /// `/usr/share/hyprnux/droplets` (or the same path under `--sysroot`).
    System,
    /// A git cache of a configured repository.
    Git { repo: RepoName },
    /// A folder named on the command line (`--droplets-dir`), or a
    /// `local_dirs` entry of the repository config.
    Dir,
    /// A version of the verified catalogue, read from the store by the
    /// digests of its manifest. It is never found by the walk of a source:
    /// [`crate::catalog::load`] builds it and [`crate::catalog::merge`] joins
    /// it to the droplets found.
    Catalog,
}

impl DropletSource {
    /// Short label for output: `system`, the repository name, `local` or
    /// `catalog`.
    pub fn label(&self) -> String {
        match self {
            Self::System => "system".to_string(),
            Self::Git { repo } => repo.to_string(),
            Self::Dir => "local".to_string(),
            Self::Catalog => "catalog".to_string(),
        }
    }

    fn class(&self) -> SourceClass {
        match self {
            Self::System => SourceClass::System,
            Self::Git { .. } => SourceClass::Git,
            Self::Dir => SourceClass::Dir,
            Self::Catalog => SourceClass::Catalog,
        }
    }
}

/// Sources compared for name collisions: every git cache counts as one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SourceClass {
    System,
    Git,
    Dir,
    Catalog,
}

impl fmt::Display for SourceClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::System => "system",
            Self::Git => "git",
            Self::Dir => "local",
            Self::Catalog => "catalog",
        })
    }
}

/// Ownership rule for a trusted source: owner in `owners`, no group or
/// other write bit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trust {
    pub owners: Vec<u32>,
}

impl Trust {
    /// Only root may own the source.
    pub fn root_only() -> Self {
        Self { owners: vec![0] }
    }

    /// Root, plus the user running the command when it is not root: the
    /// owners a read-only command trusts for a tree that user built.
    pub fn root_and_euid() -> Self {
        let mut trust = Self::root_only();
        // SAFETY: geteuid has no precondition and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if !trust.owners.contains(&euid) {
            trust.owners.push(euid);
        }
        trust
    }

    /// Owner in `owners`, and no group or other write bit.
    pub(crate) fn check(&self, meta: &Metadata) -> Result<(), IssueKind> {
        if !self.owners.contains(&meta.uid()) {
            return Err(IssueKind::UntrustedOwner { uid: meta.uid() });
        }
        let mode = meta.mode() & 0o7777;
        if mode & 0o022 != 0 {
            return Err(IssueKind::WritableByOthers { mode });
        }
        Ok(())
    }
}

/// One place to look for droplets. Every source has a trust: no folder or
/// file of it is read unchecked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSpec {
    pub source: DropletSource,
    pub root: PathBuf,
    /// Owners every folder and file of the source must have, without a
    /// group or other write bit.
    pub trust: Trust,
    /// Every folder from `/` to `root` is opened without following a link
    /// and checked with `trust` too (what root reads).
    pub chain: bool,
    /// Its droplets keep their folder open for the payload reader, so they
    /// can be applied: the system source, and the `local_dirs` when
    /// `local_apply` is set. Never a git cache.
    pub applies: bool,
}

impl SourceSpec {
    /// The system source under `sysroot` (`/` on a running system).
    pub fn system(sysroot: &Path, trust: Trust) -> Self {
        Self {
            source: DropletSource::System,
            root: sysroot.join(SYSTEM_DROPLETS_DIR),
            trust,
            chain: false,
            applies: true,
        }
    }

    /// The git cache of `repo`, already cloned at `path`. One entry that
    /// fails `trust` refuses the whole cache.
    pub fn git(repo: RepoName, path: PathBuf, trust: Trust) -> Self {
        Self {
            source: DropletSource::Git { repo },
            root: path,
            trust,
            chain: false,
            applies: false,
        }
    }

    /// A local folder: named on the command line (the only source), or
    /// listed in `local_dirs` (read with the others). One entry that fails
    /// `trust` refuses the whole folder.
    pub fn dir(path: PathBuf, trust: Trust) -> Self {
        Self {
            source: DropletSource::Dir,
            root: path,
            trust,
            chain: false,
            applies: false,
        }
    }

    /// The same local folder, its droplets applied like the system ones
    /// (`local_apply`). A git cache is never applied.
    pub fn applied(mut self) -> Self {
        self.applies = !matches!(self.source, DropletSource::Git { .. });
        self
    }

    /// The same source, with every folder from `/` checked too.
    pub fn chained(mut self) -> Self {
        self.chain = true;
        self
    }

    /// Whether one entry failing the trust refuses the whole source.
    fn refused_whole(&self) -> bool {
        self.source != DropletSource::System
    }
}

/// The only source the real install reads by default: the
/// system folder at `/`, owned by root, every folder from `/` checked. No
/// git cache, no folder named on the command line.
pub fn install_sources() -> Vec<SourceSpec> {
    install_sources_for(None)
}

/// The sources of the real install. With `local` (`local_apply` set by
/// root in repos.yaml): its folders first, so a local droplet
/// wins over the system copy of the same name, owned by root or an owner
/// of `local_owners`, chained from `/`; then the system folder.
pub fn install_sources_for(local: Option<&LocalApply>) -> Vec<SourceSpec> {
    let mut specs = Vec::new();
    if let Some(local) = local {
        let mut trust = Trust::root_only();
        for uid in &local.owners {
            if !trust.owners.contains(uid) {
                trust.owners.push(*uid);
            }
        }
        for dir in &local.dirs {
            specs.push(
                SourceSpec::dir(dir.clone(), trust.clone())
                    .applied()
                    .chained(),
            );
        }
    }
    specs.push(SourceSpec::system(Path::new("/"), Trust::root_only()).chained());
    specs
}

/// Whether the process runs as root: what root reads is checked from `/`.
pub fn running_as_root() -> bool {
    // SAFETY: geteuid has no precondition and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// The sources of the read-only views (`list`, `plan`, `validate`, the
/// GUI) in priority order: the system folder under `root`, the
/// `local_dirs` of `config`, then the git caches of its
/// repositories (`all_repos` also reads the disabled ones). With
/// `local_apply` the local folders come first and are applied
/// like the system one, so they win a name, as in the real install. A
/// local folder is owned by root, the user running the command or an
/// owner of `local_owners`, and read at its own path; the system folder
/// and the git caches are owned by `trust`. `chained` checks every folder
/// from `/` too. The notes name the repositories not cloned, only
/// with `all_repos`.
pub fn read_sources(
    config: &crate::repo::config::RepoConfig,
    root: &Path,
    trust: Trust,
    all_repos: bool,
    chained: bool,
) -> (Vec<SourceSpec>, Vec<String>) {
    let chain = |spec: SourceSpec| if chained { spec.chained() } else { spec };
    let mut local_trust = Trust::root_and_euid();
    for uid in &config.local_owners {
        if !local_trust.owners.contains(uid) {
            local_trust.owners.push(*uid);
        }
    }
    let locals = config.local_dirs.iter().map(|dir| {
        let spec = SourceSpec::dir(dir.clone(), local_trust.clone());
        chain(if config.local_apply {
            spec.applied()
        } else {
            spec
        })
    });
    let system = chain(SourceSpec::system(root, trust.clone()));
    let mut specs = Vec::new();
    if config.local_apply {
        specs.extend(locals);
        specs.push(system);
    } else {
        specs.push(system);
        specs.extend(locals);
    }
    let mut notes = Vec::new();
    for repo in config.repos.iter().filter(|r| all_repos || r.enabled) {
        let path = crate::repo::git::get_repo_path(&repo.name, &config.cache_dir);
        if !path.exists() {
            if all_repos {
                notes.push(format!("Repository '{}' not cloned", repo.name));
            }
            continue;
        }
        specs.push(chain(SourceSpec::git(
            repo.name.clone(),
            path,
            trust.clone(),
        )));
    }
    (specs, notes)
}

/// A droplet that passed every rule.
#[derive(Debug, Clone)]
pub struct DiscoveredDroplet {
    pub droplet: Droplet,
    /// Where it was read, for messages only: never opened again.
    pub path: PathBuf,
    pub source: DropletSource,
    /// The folder its `droplet.yaml` was read from, still open, for the
    /// payload reader: the system source, and a `local_dirs` folder with
    /// `local_apply`; or, for a droplet of the catalogue, the objects of the
    /// store its manifest lists. `None` for any other source: its
    /// payloads can never be read, so it is never applied.
    pub access: Option<PayloadAccess>,
}

impl DiscoveredDroplet {
    /// A droplet of a local folder that `install` applies.
    pub fn is_local_applied(&self) -> bool {
        self.source == DropletSource::Dir && self.access.is_some()
    }

    /// Whether `install` plans this droplet: one of the system source, a
    /// local one it applies, or one of the verified catalogue, which a
    /// loaded index only yields with the access to its payloads. A droplet of
    /// any other source is listed and never applied. It is the one place that
    /// says so: the resolver, the install and the inventory all ask it.
    pub fn applies(&self) -> bool {
        match self.source {
            DropletSource::System => true,
            DropletSource::Dir | DropletSource::Catalog => self.access.is_some(),
            DropletSource::Git { .. } => false,
        }
    }

    /// The sha256 of the catalogue manifest its payloads are read through,
    /// lower-case hex: the pin the state records for a droplet applied from
    /// the catalogue. `None` for a droplet of any other source.
    pub fn source_sha256(&self) -> Option<&str> {
        self.access
            .as_ref()
            .and_then(PayloadAccess::manifest_sha256)
    }

    /// Its source as `list` and the GUI show it: `local, applied` for a
    /// local droplet `install` applies, else the source label.
    pub fn list_label(&self) -> String {
        if self.is_local_applied() {
            "local, applied".to_string()
        } else {
            self.source.label()
        }
    }

    /// The folder holding its `droplet.yaml`.
    pub fn folder(&self) -> &Path {
        self.path.parent().unwrap_or(&self.path)
    }

    /// Where it came from, as recorded in the state: the source label, or
    /// `local:<folder>` for a local folder. The text of a droplet of the
    /// catalogue is `catalog`, which [`crate::engine::state::RecordOrigin`]
    /// reads back.
    pub fn origin(&self) -> String {
        match self.source {
            DropletSource::Dir => format!("local:{}", self.folder().display()),
            DropletSource::System | DropletSource::Git { .. } | DropletSource::Catalog => {
                self.source.label()
            }
        }
    }
}

/// What went wrong with one path.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IssueKind {
    #[error("symbolic link, not followed")]
    SymlinkSkipped,
    #[error("owned by uid {uid}, which is not trusted for this source")]
    UntrustedOwner { uid: u32 },
    #[error("writable by group or others (mode {mode:04o})")]
    WritableByOthers { mode: u32 },
    #[error("larger than {max} bytes, not read")]
    TooLarge { max: u64 },
    #[error("deeper than {max} folders, not walked")]
    TooDeep { max: usize },
    #[error("not a regular file")]
    NotRegularFile,
    #[error("unreadable: {0}")]
    Unreadable(String),
    #[error("invalid droplet: {0}")]
    Invalid(String),
    #[error(
        "droplet '{name}' is defined more than once in the {origin} source: every copy is refused"
    )]
    Duplicate { name: String, origin: String },
    #[error("droplet '{name}' ignored: the {winner} source provides it")]
    Shadowed { name: String, winner: String },
    #[error("more than {max} droplet.yaml files: the whole source is refused")]
    TooManyDroplets { max: usize },
    #[error("{dir} holds more than {max} entries: the whole source is refused")]
    TooManyEntries { dir: String, max: usize },
    #[error("more than {max} issues: the whole source is refused")]
    TooManyIssues { max: usize },
    #[error("{entry}: {reason}: the whole source is refused")]
    SourceRefused { entry: String, reason: String },
    /// The list of withdrawals a package ships beside its droplets. Only
    /// that list is left out: the droplets are read as always.
    #[error("{0}")]
    WithdrawalsRefused(String),
}

/// How serious an issue is: errors fail `validate`, warnings do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

/// An issue found on one path. Never silent: commands print it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub path: PathBuf,
    pub kind: IssueKind,
}

impl Issue {
    pub fn severity(&self) -> Severity {
        match self.kind {
            IssueKind::SymlinkSkipped | IssueKind::Shadowed { .. } => Severity::Warning,
            _ => Severity::Error,
        }
    }
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.kind)
    }
}

/// What the verified catalogue says about the droplets found, kept beside
/// them rather than on each one so that a droplet stays what its source gave.
/// Empty until a catalogue is read: with none, discovery and everything built
/// on it behave as if the layer did not exist.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogLayer {
    /// The withdrawals in force, from the package and from the verified
    /// indexes, each with the signer that published it.
    pub withdrawn: Vec<Retained>,
    /// The droplets whose catalogue copy may only repair what is applied
    /// (a stale index): it never installs or upgrades anything.
    pub repair_only: HashSet<DropletName>,
    /// Why a catalogue version of a droplet was set aside, as one of the
    /// closed words of the selection (`needs-newer-engine`, `withdrawn`...) or
    /// of the loader (`mismatch-files`, `malformed`).
    pub notes: HashMap<DropletName, &'static str>,
    /// The droplets whose catalogue copy and package copy are of the same
    /// version but not of the same `droplet.yaml`: the package copy is the
    /// one kept, and the difference is shown.
    pub differs: HashSet<DropletName>,
    /// The droplets whose catalogue copy is the very one their record was
    /// laid down from (same version and, when the record pins one, same
    /// manifest). The catalogue copy is the one kept for them whatever the
    /// package ships: it is what the machine runs, and a record laid down
    /// from the catalogue is only ever repaired from the catalogue.
    pub laid_down: HashSet<DropletName>,
    /// The signer of the series the store holds, when it holds one, whatever
    /// the state of that series is: the origin of the catalogue copies and of
    /// the records laid down from the catalogue, which decides the
    /// withdrawals of a local signer that reach them.
    pub signer: Option<Signer>,
}

/// Every droplet kept, and every issue met on the way.
#[derive(Debug, Clone, Default)]
pub struct Discovery {
    pub droplets: Vec<DiscoveredDroplet>,
    pub issues: Vec<Issue>,
    /// What the catalogue adds; empty by default.
    pub catalog: CatalogLayer,
    /// The copies of the package that a catalogue copy took the place of in
    /// `droplets`, kept so that the resolver can put one back when the
    /// catalogue copy cannot be resolved with the droplets that are kept.
    /// Empty without a catalogue.
    pub package_copies: Vec<DiscoveredDroplet>,
}

impl Discovery {
    pub fn errors(&self) -> impl Iterator<Item = &Issue> {
        self.issues
            .iter()
            .filter(|i| i.severity() == Severity::Error)
    }

    pub fn warnings(&self) -> impl Iterator<Item = &Issue> {
        self.issues
            .iter()
            .filter(|i| i.severity() == Severity::Warning)
    }

    /// The droplets alone, for the resolver.
    pub fn to_droplets(&self) -> Vec<Droplet> {
        self.droplets.iter().map(|d| d.droplet.clone()).collect()
    }
}

/// Reads every source, in priority order (system first).
pub fn discover(sources: &[SourceSpec]) -> Discovery {
    let mut found = Vec::new();
    let mut issues = Vec::new();
    for spec in sources {
        scan_source(spec, &mut found, &mut issues);
    }

    let mut rank: Vec<SourceClass> = Vec::new();
    for spec in sources {
        let class = spec.source.class();
        if !rank.contains(&class) {
            rank.push(class);
        }
    }
    let rank_of = |class: SourceClass| rank.iter().position(|c| *c == class).unwrap_or(usize::MAX);

    let mut counts: HashMap<(SourceClass, DropletName), usize> = HashMap::new();
    for d in &found {
        *counts
            .entry((d.source.class(), d.droplet.name.clone()))
            .or_default() += 1;
    }
    let duplicated: HashSet<(SourceClass, DropletName)> = counts
        .into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(key, _)| key)
        .collect();
    // A name repeated among the local folders never claims the name: its
    // copies are set aside below, so the copy of a lower source (the system
    // one) serves as if no local copy existed. Computing the winner from the
    // repeated copies would hide that copy for nothing.
    let repeated_local = |class: SourceClass, name: &DropletName| {
        class == SourceClass::Dir && duplicated.contains(&(class, name.clone()))
    };
    let mut winner: HashMap<DropletName, SourceClass> = HashMap::new();
    for d in &found {
        let class = d.source.class();
        if repeated_local(class, &d.droplet.name) {
            continue;
        }
        winner
            .entry(d.droplet.name.clone())
            .and_modify(|w| {
                if rank_of(class) < rank_of(*w) {
                    *w = class;
                }
            })
            .or_insert(class);
    }

    let mut droplets = Vec::new();
    for d in found {
        let class = d.source.class();
        let name = d.droplet.name.clone();
        let best = winner.get(&name).copied().unwrap_or(class);
        let local_repeat = repeated_local(class, &name);
        if class != best && !local_repeat {
            issues.push(Issue {
                path: d.path,
                kind: IssueKind::Shadowed {
                    name: name.to_string(),
                    winner: best.to_string(),
                },
            });
        } else if duplicated.contains(&(class, name.clone())) {
            issues.push(Issue {
                path: d.path,
                kind: IssueKind::Duplicate {
                    name: name.to_string(),
                    origin: class.to_string(),
                },
            });
        } else {
            droplets.push(d);
        }
    }

    Discovery {
        droplets,
        issues,
        ..Default::default()
    }
}

/// The withdrawals a package ships beside its droplets, read from
/// `withdrawn.yaml` in the folder of the system source among `sources`, as
/// withdrawals of the official signer: they reach every droplet, the
/// package's own included. The file is read with the rules of the droplets
/// beside it: the root and the trust of that source, then the file held and
/// checked before it is opened.
///
/// This never fails the engine. No system source, no folder and no file all
/// mean an empty list. A file that is refused (a link, an owner that is not
/// trusted, too large) or that is not a list of withdrawals gives an empty
/// list and one issue, so that the droplets still work and the mistake is
/// shown. A refused folder is not reported again: reading the droplets
/// already did.
///
/// An empty list with an issue is not the same as an empty list without one:
/// the list is the channel a compromised catalogue cannot empty, so while it
/// is refused the catalogue is held back to repairs
/// ([`crate::catalog::overlay::lay_over_system`]). Only what the catalogue
/// would add is held; nothing the package ships or the machine applied is.
pub fn read_shipped_withdrawals(sources: &[SourceSpec]) -> (Vec<Retained>, Option<Issue>) {
    let Some(spec) = sources
        .iter()
        .find(|spec| spec.source == DropletSource::System)
    else {
        return (Vec::new(), None);
    };
    let Ok(root) = open_root(spec) else {
        return (Vec::new(), None);
    };
    let name = OsStr::new(WITHDRAWN_FILE_NAME);
    if let Err(e) = fs::symlink_metadata(at_os(&root, name)) {
        if e.kind() == io::ErrorKind::NotFound {
            return (Vec::new(), None);
        }
    }
    let refused = |why: String| {
        let issue = Issue {
            path: spec.root.join(WITHDRAWN_FILE_NAME),
            kind: IssueKind::WithdrawalsRefused(format!(
                "the list of withdrawals is refused: {why}: the package withdraws nothing"
            )),
        };
        (Vec::new(), Some(issue))
    };
    let bytes = match read_held(&root, name, &spec.trust, MAX_WITHDRAWN_FILE_BYTES) {
        Ok(bytes) => bytes,
        Err(kind) => return refused(kind.to_string()),
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return refused("not UTF-8".to_string());
    };
    match WithdrawnFile::parse(&text) {
        Ok(list) => {
            let official = Signer::Hyprnux;
            let kept = list
                .entries()
                .iter()
                .map(|withdrawal| Retained::from_index(&official, withdrawal))
                .collect();
            (kept, None)
        }
        Err(BuildError::Withdrawn(why)) => refused(why),
        Err(other) => refused(other.to_string()),
    }
}

/// Why a source root was not opened.
enum RootError {
    /// Not there: normal for the system source and a git cache.
    Missing(io::Error),
    Refused(IssueKind),
}

fn scan_source(spec: &SourceSpec, found: &mut Vec<DiscoveredDroplet>, issues: &mut Vec<Issue>) {
    let root = match open_root(spec) {
        Ok(root) => root,
        Err(RootError::Missing(e)) => {
            // No package ships droplets yet, or the repo is not cloned:
            // normal. A folder named on the command line must exist.
            if spec.source == DropletSource::Dir {
                issues.push(Issue {
                    path: spec.root.clone(),
                    kind: IssueKind::Unreadable(e.to_string()),
                });
            }
            return;
        }
        Err(RootError::Refused(kind)) => {
            issues.push(Issue {
                path: spec.root.clone(),
                kind,
            });
            return;
        }
    };

    match scan_tree(spec, &root) {
        Ok((droplets, tree_issues)) => {
            found.extend(droplets);
            issues.extend(tree_issues);
        }
        Err(kind) => issues.push(Issue {
            path: spec.root.clone(),
            kind,
        }),
    }
}

/// Walks one source and reads its droplets. A per-source cap passed
/// refuses the whole source: nothing found in it is kept, and the
/// error is its one issue.
fn scan_tree(
    spec: &SourceSpec,
    root: &File,
) -> Result<(Vec<DiscoveredDroplet>, Vec<Issue>), IssueKind> {
    let mut scan = Scan {
        spec,
        candidates: Vec::new(),
        issues: Vec::new(),
    };
    scan.walk(root, &spec.root, 0)?;

    let mut droplets = Vec::new();
    for (folder, path) in std::mem::take(&mut scan.candidates) {
        match read_droplet(&folder, &path, &spec.trust) {
            Ok((droplet, sha256)) => {
                let access = spec.applies.then(|| {
                    PayloadAccess::new(folder, spec.trust.clone(), sha256, droplet.name.clone())
                });
                droplets.push(DiscoveredDroplet {
                    droplet,
                    path,
                    source: spec.source.clone(),
                    access,
                });
            }
            Err(kind) => scan.issue(path, kind)?,
        }
    }
    Ok((droplets, scan.issues))
}

/// Opens the source root as a folder, never through a link at its last
/// part; with `chain`, never through a link at any part, and every folder
/// from `/` checked with the trust. The root itself is checked with the
/// trust in both cases.
fn open_root(spec: &SourceSpec) -> Result<File, RootError> {
    let opened = |e: io::Error| match e.kind() {
        io::ErrorKind::NotFound => RootError::Missing(e),
        _ => RootError::Refused(open_issue(&e, &spec.root)),
    };
    let root = if spec.chain {
        let mut dir = open_dir(Path::new("/")).map_err(opened)?;
        let mut walked = PathBuf::from("/");
        for component in spec.root.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(part) => {
                    check_chain(&dir, &walked, &spec.trust)?;
                    walked.push(part);
                    let next = at_os(&dir, part);
                    dir = open_dir(&next).map_err(|e| match e.kind() {
                        io::ErrorKind::NotFound => RootError::Missing(e),
                        _ => RootError::Refused(IssueKind::SourceRefused {
                            entry: walked.display().to_string(),
                            reason: open_issue(&e, &next).to_string(),
                        }),
                    })?;
                }
                _ => {
                    return Err(RootError::Refused(IssueKind::Unreadable(
                        "a chained source must be an absolute path without '.' or '..'".to_string(),
                    )))
                }
            }
        }
        dir
    } else {
        open_dir(&spec.root).map_err(opened)?
    };
    let meta = root
        .metadata()
        .map_err(|e| RootError::Refused(IssueKind::Unreadable(e.to_string())))?;
    spec.trust.check(&meta).map_err(RootError::Refused)?;
    Ok(root)
}

/// A folder on the way from `/` to a chained source root: refused with the
/// whole source when it fails the trust.
fn check_chain(dir: &File, walked: &Path, trust: &Trust) -> Result<(), RootError> {
    let meta = dir
        .metadata()
        .map_err(|e| RootError::Refused(IssueKind::Unreadable(e.to_string())))?;
    trust.check(&meta).map_err(|kind| {
        RootError::Refused(IssueKind::SourceRefused {
            entry: walked.display().to_string(),
            reason: kind.to_string(),
        })
    })
}

/// Opens `path` as a folder, never through a link at its last part.
pub(crate) fn open_dir(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

/// `name` inside the open folder `dir`, resolved from its descriptor.
pub(crate) fn at_os(dir: &File, name: &OsStr) -> PathBuf {
    let mut path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    path.push(name);
    path
}

/// The issue of a failed folder open: a link at the last part is never
/// followed (`ELOOP`), a file is not a folder (`ENOTDIR`).
/// `O_DIRECTORY | O_NOFOLLOW` on a link gives `ENOTDIR`: the part is then
/// looked at, never followed, to tell a link from a file.
pub(crate) fn open_issue(e: &io::Error, path: &Path) -> IssueKind {
    match e.raw_os_error() {
        Some(libc::ELOOP) => IssueKind::SymlinkSkipped,
        Some(libc::ENOTDIR) if is_link(path) => IssueKind::SymlinkSkipped,
        Some(libc::ENOTDIR) => IssueKind::Unreadable("not a folder".to_string()),
        _ => IssueKind::Unreadable(e.to_string()),
    }
}

/// Whether the last part of `path` is a link; its target is never read.
pub(crate) fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// What the walk of one source keeps, within its caps: each candidate
/// `droplet.yaml` with its folder, still open.
struct Scan<'a> {
    spec: &'a SourceSpec,
    candidates: Vec<(File, PathBuf)>,
    issues: Vec<Issue>,
}

impl Scan<'_> {
    /// Keeps one issue; past [`MAX_ISSUES_PER_SOURCE`], the source is
    /// refused. In a source other than the system one, an entry that fails
    /// the trust refuses the whole source.
    fn issue(&mut self, path: PathBuf, kind: IssueKind) -> Result<(), IssueKind> {
        if self.spec.refused_whole()
            && matches!(
                kind,
                IssueKind::UntrustedOwner { .. } | IssueKind::WritableByOthers { .. }
            )
        {
            return Err(IssueKind::SourceRefused {
                entry: path.display().to_string(),
                reason: kind.to_string(),
            });
        }
        if self.issues.len() >= MAX_ISSUES_PER_SOURCE {
            return Err(IssueKind::TooManyIssues {
                max: MAX_ISSUES_PER_SOURCE,
            });
        }
        self.issues.push(Issue { path, kind });
        Ok(())
    }

    /// Keeps one `droplet.yaml`; past [`MAX_DROPLETS_PER_SOURCE`], the
    /// source is refused.
    fn candidate(&mut self, folder: &File, path: PathBuf) -> Result<(), IssueKind> {
        if self.candidates.len() >= MAX_DROPLETS_PER_SOURCE {
            return Err(IssueKind::TooManyDroplets {
                max: MAX_DROPLETS_PER_SOURCE,
            });
        }
        let folder = folder
            .try_clone()
            .map_err(|e| IssueKind::Unreadable(e.to_string()))?;
        self.candidates.push((folder, path));
        Ok(())
    }

    /// Walks the open folder `dir`, shown as `shown` in issues. Each entry
    /// is looked at from `dir`'s descriptor; each sub-folder is opened from
    /// it without following a link, then checked on its own descriptor.
    fn walk(&mut self, dir: &File, shown: &Path, depth: usize) -> Result<(), IssueKind> {
        let read = match fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())) {
            Ok(read) => read,
            Err(e) => return self.issue(shown.to_path_buf(), IssueKind::Unreadable(e.to_string())),
        };
        let mut names = Vec::new();
        for (seen, entry) in read.enumerate() {
            if seen >= MAX_DIR_ENTRIES {
                return Err(IssueKind::TooManyEntries {
                    dir: shown.display().to_string(),
                    max: MAX_DIR_ENTRIES,
                });
            }
            if let Ok(entry) = entry {
                names.push(entry.file_name());
            }
        }
        names.sort();

        for name in names {
            let path = shown.join(&name);
            let held = at_os(dir, &name);
            let meta = match fs::symlink_metadata(&held) {
                Ok(meta) => meta,
                Err(e) => {
                    self.issue(path, IssueKind::Unreadable(e.to_string()))?;
                    continue;
                }
            };
            let file_type = meta.file_type();

            if file_type.is_symlink() {
                self.issue(path, IssueKind::SymlinkSkipped)?;
            } else if file_type.is_dir() {
                let hidden = name.to_string_lossy().starts_with('.');
                if hidden || name == PAYLOAD_DIR_NAME {
                    continue;
                }
                if depth + 1 > MAX_WALK_DEPTH {
                    self.issue(
                        path,
                        IssueKind::TooDeep {
                            max: MAX_WALK_DEPTH,
                        },
                    )?;
                    continue;
                }
                let child = match open_dir(&held) {
                    Ok(child) => child,
                    Err(e) => {
                        self.issue(path, open_issue(&e, &held))?;
                        continue;
                    }
                };
                let checked = child
                    .metadata()
                    .map_err(|e| IssueKind::Unreadable(e.to_string()))
                    .and_then(|meta| self.spec.trust.check(&meta));
                if let Err(kind) = checked {
                    self.issue(path, kind)?;
                    continue;
                }
                self.walk(&child, &path, depth + 1)?;
            } else if name == DROPLET_FILE_NAME {
                if file_type.is_file() {
                    self.candidate(dir, path)?;
                } else {
                    self.issue(path, IssueKind::NotRegularFile)?;
                }
            }
        }
        Ok(())
    }
}

/// Reads the `droplet.yaml` of the open folder `folder`, then parses and
/// validates it. Returns the droplet and the sha256 of the bytes read.
fn read_droplet(folder: &File, path: &Path, trust: &Trust) -> Result<(Droplet, String), IssueKind> {
    parse_droplet(read_yaml(folder, trust)?, path)
}

/// Parses and validates the bytes of a `droplet.yaml` read from `path`.
/// Returns the droplet and the sha256 of the bytes. A droplet of the
/// catalogue is read from the store, and comes through here too, so that
/// every source parses a droplet by the same rules.
pub(crate) fn parse_droplet(bytes: Vec<u8>, path: &Path) -> Result<(Droplet, String), IssueKind> {
    let sha256 = hex::encode(Sha256::digest(&bytes));
    let content =
        String::from_utf8(bytes).map_err(|_| IssueKind::Invalid("not UTF-8".to_string()))?;
    // Aliases must not get around the cap on the file: a document that
    // expands past twice that cap is refused before it is built.
    if expands_past(&content, MAX_DROPLET_EXPANDED) {
        return Err(IssueKind::TooLarge {
            max: MAX_DROPLET_FILE_BYTES,
        });
    }

    let droplet = Droplet::from_yaml_str(&content, path).map_err(|e| match e {
        DropletError::YamlParse { source, .. } => IssueKind::Invalid(source.to_string()),
        other => IssueKind::Invalid(other.to_string()),
    })?;
    Ok((droplet, sha256))
}

/// The bytes of `droplet.yaml` in the open folder `folder`. It is held
/// first without being opened (`O_PATH | O_NOFOLLOW`) and checked on that
/// descriptor: a link, a special file, a file failing `trust` or larger
/// than [`MAX_DROPLET_FILE_BYTES`] is refused before any open that could
/// reach a driver or wait on a FIFO. It is then opened from `folder`
/// without following a link, non-blocking, checked to be the same file,
/// and read up to the bound.
pub(crate) fn read_yaml(folder: &File, trust: &Trust) -> Result<Vec<u8>, IssueKind> {
    read_held(
        folder,
        OsStr::new(DROPLET_FILE_NAME),
        trust,
        MAX_DROPLET_FILE_BYTES,
    )
}

/// The bytes of the file `name` in the open folder `folder`, by the rules
/// of [`read_yaml`], up to `max` bytes: held and checked before any open,
/// then opened without following a link, non-blocking, the same file.
pub(crate) fn read_held(
    folder: &File,
    name: &OsStr,
    trust: &Trust,
    max: u64,
) -> Result<Vec<u8>, IssueKind> {
    let unreadable = |e: io::Error| IssueKind::Unreadable(e.to_string());
    let target = at_os(folder, name);
    let held = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&target)
        .map_err(unreadable)?;
    let meta = held.metadata().map_err(unreadable)?;
    if meta.file_type().is_symlink() {
        return Err(IssueKind::SymlinkSkipped);
    }
    if !meta.is_file() {
        return Err(IssueKind::NotRegularFile);
    }
    trust.check(&meta)?;
    if meta.len() > max {
        return Err(IssueKind::TooLarge { max });
    }

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(&target)
        .map_err(unreadable)?;
    let seen = file.metadata().map_err(unreadable)?;
    if !seen.is_file() || (seen.dev(), seen.ino()) != (meta.dev(), meta.ino()) {
        return Err(IssueKind::Unreadable(
            "changed while being opened".to_string(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    if bytes.len() as u64 > max {
        return Err(IssueKind::TooLarge { max });
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::hardware::Hardware;
    use crate::core::resolver;
    use crate::core::system::SystemFacts;
    use std::ffi::CString;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use tempfile::TempDir;

    /// Test folders live under the build's target folder, never in /tmp
    /// nor in the source tree.
    fn scratch() -> TempDir {
        crate::test_dirs::scratch("discovery-")
    }

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/fixtures")
            .join(name)
    }

    fn droplet_yaml(name: &str) -> String {
        format!(
            "name: {name}\nversion: 1\ndescription: \"test\"\n\
             selectors:\n  - type: pci\n    vendor: \"8086\"\n"
        )
    }

    /// Creates `rel` under `root` with mode 0755 for every new folder.
    fn mkdirs(root: &Path, rel: &str) -> PathBuf {
        let mut dir = root.to_path_buf();
        for part in Path::new(rel).components() {
            dir.push(part);
            if !dir.exists() {
                fs::create_dir(&dir).unwrap();
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        dir
    }

    /// Writes `content` at `root/rel` with mode 0644.
    fn put(root: &Path, rel: &str, content: &str) -> PathBuf {
        let path = root.join(rel);
        if let Some(parent) = Path::new(rel).parent() {
            mkdirs(root, &parent.to_string_lossy());
        }
        fs::write(&path, content).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        path
    }

    /// A safe source root (0755) inside the scratch folder.
    fn source_root(tmp: &TempDir, rel: &str) -> PathBuf {
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        mkdirs(tmp.path(), rel)
    }

    fn my_trust(path: &Path) -> Trust {
        Trust {
            owners: vec![fs::metadata(path).unwrap().uid()],
        }
    }

    /// A `--droplets-dir` folder, trusting root and the user running the
    /// tests, as the CLI does.
    fn dir_spec(path: PathBuf) -> SourceSpec {
        SourceSpec::dir(path, Trust::root_and_euid())
    }

    /// A git cache, trusting root and the user running the tests.
    fn git_spec(repo: RepoName, path: PathBuf) -> SourceSpec {
        SourceSpec::git(repo, path, Trust::root_and_euid())
    }

    fn names(discovery: &Discovery) -> Vec<String> {
        discovery
            .droplets
            .iter()
            .map(|d| d.droplet.name.to_string())
            .collect()
    }

    fn kinds(discovery: &Discovery) -> Vec<IssueKind> {
        discovery.issues.iter().map(|i| i.kind.clone()).collect()
    }

    // The catalogue layer is empty unless something fills it, and discovery
    // never does: a machine with no catalogue sees none of it.
    #[test]
    fn test_catalog_layer_is_empty_by_default() {
        let found = discover(&[]);
        assert_eq!(found.catalog, CatalogLayer::default());
        assert!(found.catalog.withdrawn.is_empty());
        assert!(found.catalog.repair_only.is_empty());
        assert!(found.catalog.notes.is_empty());
        assert!(found.catalog.differs.is_empty());

        let named = DropletName::new("cam".to_string()).unwrap();
        let mut layer = CatalogLayer::default();
        layer.repair_only.insert(named.clone());
        layer.notes.insert(named.clone(), "needs-newer-engine");
        assert_ne!(layer, CatalogLayer::default());
        let mut differing = CatalogLayer::default();
        differing.differs.insert(named);
        assert_ne!(differing, CatalogLayer::default());
    }

    // The catalogue is a source like the others for the words it gives: its
    // label, the text the state records and the class it is compared as.
    #[test]
    fn test_the_catalog_source_has_its_label_and_origin() {
        assert_eq!(DropletSource::Catalog.label(), "catalog");
        assert_eq!(DropletSource::Catalog.class(), SourceClass::Catalog);
        assert_eq!(SourceClass::Catalog.to_string(), "catalog");
        let found = DiscoveredDroplet {
            droplet: Droplet::from_yaml_str(&droplet_yaml("cam"), Path::new("cam.yaml")).unwrap(),
            path: PathBuf::from("/store/objects/x"),
            source: DropletSource::Catalog,
            access: None,
        };
        assert_eq!(found.origin(), "catalog");
        assert_eq!(found.list_label(), "catalog");
        assert_eq!(
            crate::engine::state::RecordOrigin::parse(&found.origin()),
            crate::engine::state::RecordOrigin::Catalog
        );
        assert_eq!(found.source_sha256(), None);
    }

    // One predicate says which droplets `install` plans: the system source,
    // a local folder it applies, and a catalogue copy with its access. A
    // folder read without `local_apply`, a git cache and a catalogue copy
    // with no access are listed only.
    #[test]
    fn test_applies_is_the_one_rule_for_what_install_plans() {
        let tmp = scratch();
        let root = source_root(&tmp, SYSTEM_DROPLETS_DIR);
        put(&root, "sys/droplet.yaml", &droplet_yaml("sys"));
        let dir = mkdirs(tmp.path(), "local");
        put(&dir, "l/droplet.yaml", &droplet_yaml("l"));
        let git = mkdirs(tmp.path(), "cache/official");
        put(&git, "g/droplet.yaml", &droplet_yaml("g"));
        let found = discover(&[
            SourceSpec::system(tmp.path(), my_trust(&root)),
            dir_spec(dir.clone()).applied(),
            git_spec(repo("official"), git),
        ]);
        let applies: Vec<(String, bool)> = found
            .droplets
            .iter()
            .map(|d| (d.droplet.name.to_string(), d.applies()))
            .collect();
        assert_eq!(
            applies,
            vec![
                ("sys".to_string(), true),
                ("l".to_string(), true),
                ("g".to_string(), false)
            ]
        );
        let preview = discover(&[dir_spec(dir)]);
        assert!(!preview.droplets[0].applies());
        let mut catalog = found.droplets[0].clone();
        catalog.source = DropletSource::Catalog;
        assert!(catalog.applies());
        catalog.access = None;
        assert!(!catalog.applies());
    }

    // The package puts its list of withdrawals beside the droplets, where
    // the walk never takes it for one.
    #[test]
    fn test_the_shipped_withdrawals_sit_beside_the_droplets() {
        assert_eq!(
            Path::new(SYSTEM_WITHDRAWN_FILE),
            Path::new(SYSTEM_DROPLETS_DIR).join(crate::catalog::build::WITHDRAWN_FILE_NAME)
        );
        let tmp = scratch();
        let root = source_root(&tmp, SYSTEM_DROPLETS_DIR);
        put(&root, "sys/droplet.yaml", &droplet_yaml("sys"));
        put(&root, "withdrawn.yaml", "- name: old\n  reason: broken\n");
        let found = discover(&[SourceSpec::system(tmp.path(), my_trust(&root))]);
        assert_eq!(names(&found), vec!["sys"]);
        assert!(found.issues.is_empty(), "{:?}", found.issues);
    }

    /// The withdrawals the package ships, read from the system source under
    /// `tmp`, whose droplets folder is `root`.
    fn shipped(tmp: &TempDir, root: &Path) -> (Vec<Retained>, Option<Issue>) {
        read_shipped_withdrawals(&[SourceSpec::system(tmp.path(), my_trust(root))])
    }

    // The list is read as the official signer's: every entry reaches the
    // droplets of the package too, whatever the origin of a droplet.
    #[test]
    fn test_shipped_withdrawals_are_the_official_signers() {
        use crate::catalog::index::WithdrawalReason;
        use crate::catalog::store::Origin;

        let tmp = scratch();
        let root = source_root(&tmp, SYSTEM_DROPLETS_DIR);
        put(
            &root,
            "withdrawn.yaml",
            "- name: old\n  reason: broken\n  note: It corrupts the file.\n\
             - name: older\n  below: 3\n  reason: vulnerable\n",
        );
        let (kept, issue) = shipped(&tmp, &root);
        assert_eq!(issue, None);
        let seen: Vec<(String, Option<u32>, WithdrawalReason)> = kept
            .iter()
            .map(|r| (r.name.to_string(), r.below, r.reason))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("old".to_string(), None, WithdrawalReason::Broken),
                ("older".to_string(), Some(3), WithdrawalReason::Vulnerable)
            ]
        );
        assert_eq!(kept[0].note.as_deref(), Some("It corrupts the file."));
        assert!(kept.iter().all(|r| r.signer == Signer::Hyprnux));
        assert!(kept.iter().all(|r| r.reaches(&Origin::Package)));
    }

    // Nothing to read is not a problem: no system source, no folder, no
    // file, a file with only comments. No issue is made for any of them.
    #[test]
    fn test_no_shipped_withdrawals_is_an_empty_list_without_an_issue() {
        let nothing = (Vec::new(), None);
        assert_eq!(read_shipped_withdrawals(&[]), nothing);

        let tmp = scratch();
        let absent = SourceSpec::system(tmp.path(), Trust::root_only());
        assert_eq!(read_shipped_withdrawals(&[absent]), nothing);

        let root = source_root(&tmp, SYSTEM_DROPLETS_DIR);
        assert_eq!(shipped(&tmp, &root), nothing);
        put(&root, "withdrawn.yaml", "# none yet\n");
        assert_eq!(shipped(&tmp, &root), nothing);

        // A list beside a folder that is not the system source is not read.
        let dir = mkdirs(tmp.path(), "local");
        put(&dir, "withdrawn.yaml", "- name: old\n  reason: broken\n");
        assert_eq!(read_shipped_withdrawals(&[dir_spec(dir)]), nothing);
    }

    // A list that cannot be used is one issue about its own file, and it
    // withdraws nothing: the droplets next to it are read as always.
    #[test]
    fn test_a_refused_list_of_withdrawals_is_one_issue_and_withdraws_nothing() {
        let tmp = scratch();
        let root = source_root(&tmp, SYSTEM_DROPLETS_DIR);
        put(&root, "sys/droplet.yaml", &droplet_yaml("sys"));
        let list = root.join("withdrawn.yaml");
        let refused = |why: &str| {
            let (kept, issue) = shipped(&tmp, &root);
            assert!(kept.is_empty());
            let issue = issue.unwrap();
            assert_eq!(issue.path, list);
            assert_eq!(issue.severity(), Severity::Error);
            let IssueKind::WithdrawalsRefused(text) = &issue.kind else {
                panic!("{issue:?}");
            };
            assert!(
                text.starts_with("the list of withdrawals is refused: ") && text.contains(why),
                "{text}"
            );
            assert!(text.ends_with("the package withdraws nothing"), "{text}");
            let found = discover(&[SourceSpec::system(tmp.path(), my_trust(&root))]);
            assert_eq!(names(&found), vec!["sys"]);
        };

        put(&root, "withdrawn.yaml", "- name: old\n  reson: broken\n");
        refused("reson");

        put(&root, "withdrawn.yaml", "- name: old\n  reason: broken\n");
        fs::set_permissions(&list, fs::Permissions::from_mode(0o666)).unwrap();
        refused("writable by group or others");

        fs::remove_file(&list).unwrap();
        put(tmp.path(), "real.yaml", "- name: old\n  reason: broken\n");
        symlink(tmp.path().join("real.yaml"), &list).unwrap();
        refused("symbolic link");

        fs::remove_file(&list).unwrap();
        let big = "#".repeat(MAX_WITHDRAWN_FILE_BYTES as usize + 1);
        put(&root, "withdrawn.yaml", &big);
        refused("larger than");
    }

    // A droplet is parsed the same way whoever read its bytes, and the digest
    // is that of the bytes.
    #[test]
    fn test_parse_droplet_gives_the_droplet_and_the_digest_of_its_bytes() {
        let text = droplet_yaml("cam");
        let path = Path::new("cam/droplet.yaml");
        let (droplet, sha256) = parse_droplet(text.clone().into_bytes(), path).unwrap();
        assert_eq!(droplet.name.as_str(), "cam");
        assert_eq!(sha256, hex::encode(Sha256::digest(text.as_bytes())));
        assert_eq!(
            parse_droplet(vec![0xff, 0xfe], path).unwrap_err(),
            IssueKind::Invalid("not UTF-8".to_string())
        );
        assert!(matches!(
            parse_droplet(b"name: cam\n".to_vec(), path),
            Err(IssueKind::Invalid(_))
        ));
    }

    #[test]
    fn test_only_droplet_yaml_is_a_droplet() {
        let tmp = scratch();
        let root = source_root(&tmp, "src");
        put(&root, "cam/droplet.yaml", &droplet_yaml("cam"));
        // A tuning file, even one shaped like a droplet, is never read.
        put(&root, "cam/files/ov08x40.yaml", &droplet_yaml("from-files"));
        put(&root, "cam/files/droplet.yaml", &droplet_yaml("in-files"));
        put(
            &root,
            "cam/files/sub/droplet.yaml",
            &droplet_yaml("deep-files"),
        );
        put(&root, "other.yaml", "not: [a, droplet");
        put(&root, "wifi.droplet.yaml", &droplet_yaml("suffix"));
        put(&root, ".git/droplet.yaml", &droplet_yaml("hidden"));

        let found = discover(&[dir_spec(root)]);
        assert_eq!(names(&found), vec!["cam"]);
        assert!(found.issues.is_empty(), "{:?}", found.issues);
        assert_eq!(found.droplets[0].source, DropletSource::Dir);
    }

    // The camera droplet folder validates, its tuning file is ignored.
    #[test]
    fn test_camera_fixture_folder_validates() {
        let found = discover(&[dir_spec(fixture("droplets-ipu6"))]);
        assert_eq!(names(&found), vec!["intel-ipu6-camera"]);
        assert!(found.issues.is_empty(), "{:?}", found.issues);
        assert!(found.droplets[0]
            .path
            .ends_with("intel-ipu6-camera/droplet.yaml"));
    }

    // Core side: the droplet read from a folder is planned on the
    // matching hardware fixture, once its kernel and package checks have
    // run on the same root; without them it is never planned.
    #[test]
    fn test_camera_fixture_is_planned_on_sysfs_fixture() {
        let found = discover(&[dir_spec(fixture("droplets-ipu6"))]);
        let hw = Hardware::detect_from(&fixture("sysfs-ipu6")).unwrap();
        let system = SystemFacts::read(&fixture("sysfs-ipu6"));
        let plan = resolver::resolve_with(
            &found.to_droplets(),
            &hw,
            Some(&system),
            crate::core::edition::Edition::Community,
        )
        .unwrap();
        let planned: Vec<_> = plan.to_apply.iter().map(|n| n.to_string()).collect();
        assert_eq!(planned, vec!["intel-ipu6-camera"]);
        assert!(plan.blocked.is_empty() && plan.excluded.is_empty());

        let unchecked = resolver::resolve(
            &found.to_droplets(),
            &hw,
            crate::core::edition::Edition::Community,
        )
        .unwrap();
        assert!(unchecked.to_apply.is_empty());
        assert_eq!(
            unchecked.excluded[0].reason,
            resolver::ExclusionReason::SystemNotChecked
        );
    }

    #[test]
    fn test_system_source_writable_by_group_or_others_is_refused() {
        let tmp = scratch();
        let sysroot = tmp.path();
        let root = source_root(&tmp, SYSTEM_DROPLETS_DIR);
        let trust = my_trust(&root);
        put(&root, "good/droplet.yaml", &droplet_yaml("good"));
        put(&root, "loose-dir/droplet.yaml", &droplet_yaml("loose-dir"));
        fs::set_permissions(root.join("loose-dir"), fs::Permissions::from_mode(0o757)).unwrap();
        let loose_file = put(
            &root,
            "loose-file/droplet.yaml",
            &droplet_yaml("loose-file"),
        );
        fs::set_permissions(&loose_file, fs::Permissions::from_mode(0o664)).unwrap();

        let found = discover(&[SourceSpec::system(sysroot, trust.clone())]);
        assert_eq!(names(&found), vec!["good"]);
        assert_eq!(
            kinds(&found),
            vec![
                IssueKind::WritableByOthers { mode: 0o757 },
                IssueKind::WritableByOthers { mode: 0o664 },
            ]
        );
        assert!(found.issues.iter().all(|i| i.severity() == Severity::Error));

        // The root itself writable by the group: the whole source is refused.
        fs::set_permissions(&root, fs::Permissions::from_mode(0o775)).unwrap();
        let found = discover(&[SourceSpec::system(sysroot, trust)]);
        assert!(found.droplets.is_empty());
        assert_eq!(
            kinds(&found),
            vec![IssueKind::WritableByOthers { mode: 0o775 }]
        );
    }

    #[test]
    fn test_system_source_with_untrusted_owner_is_refused() {
        let tmp = scratch();
        let root = source_root(&tmp, SYSTEM_DROPLETS_DIR);
        put(&root, "cam/droplet.yaml", &droplet_yaml("cam"));
        let me = fs::metadata(&root).unwrap().uid();
        let stranger = Trust {
            owners: vec![me.wrapping_add(1)],
        };

        let found = discover(&[SourceSpec::system(tmp.path(), stranger)]);
        assert!(found.droplets.is_empty());
        assert_eq!(kinds(&found), vec![IssueKind::UntrustedOwner { uid: me }]);
    }

    #[test]
    fn test_symlinks_are_not_followed() {
        let tmp = scratch();
        let root = source_root(&tmp, "src");
        let outside = put(tmp.path(), "outside/droplet.yaml", &droplet_yaml("outside"));
        symlink(outside.parent().unwrap(), root.join("linked-dir")).unwrap();
        mkdirs(&root, "linked-file");
        symlink(&outside, root.join("linked-file/droplet.yaml")).unwrap();

        let found = discover(&[dir_spec(root.clone())]);
        assert!(found.droplets.is_empty());
        assert_eq!(
            kinds(&found),
            vec![IssueKind::SymlinkSkipped, IssueKind::SymlinkSkipped]
        );
        assert!(found
            .issues
            .iter()
            .all(|i| i.severity() == Severity::Warning));

        // A source root that is a link is not followed either.
        let link_root = tmp.path().join("link-root");
        symlink(outside.parent().unwrap(), &link_root).unwrap();
        let found = discover(&[dir_spec(link_root)]);
        assert!(found.droplets.is_empty());
        assert_eq!(kinds(&found), vec![IssueKind::SymlinkSkipped]);
    }

    #[test]
    fn test_invalid_droplets_are_reported() {
        let tmp = scratch();
        let root = source_root(&tmp, "src");
        put(&root, "good/droplet.yaml", &droplet_yaml("good"));
        put(&root, "broken/droplet.yaml", "name: [unclosed\n");
        put(
            &root,
            "unknown-field/droplet.yaml",
            &format!("{}colour: blue\n", droplet_yaml("unknown-field")),
        );
        put(
            &root,
            "no-selector/droplet.yaml",
            "name: no-selector\nversion: 1\ndescription: x\nselectors: []\n",
        );
        let not_utf8 = root.join("not-utf8/droplet.yaml");
        mkdirs(&root, "not-utf8");
        fs::write(&not_utf8, [0xff_u8, 0xfe, b'\n']).unwrap();

        let found = discover(&[dir_spec(root.clone())]);
        assert_eq!(names(&found), vec!["good"]);
        assert_eq!(found.issues.len(), 4);
        assert!(found
            .issues
            .iter()
            .all(|i| matches!(i.kind, IssueKind::Invalid(_)) && i.severity() == Severity::Error));
        let paths: Vec<_> = found.issues.iter().map(|i| i.path.clone()).collect();
        assert_eq!(
            paths,
            vec![
                root.join("broken/droplet.yaml"),
                root.join("no-selector/droplet.yaml"),
                root.join("not-utf8/droplet.yaml"),
                root.join("unknown-field/droplet.yaml"),
            ]
        );
        // The message names the file, so the user can find it.
        assert!(found.issues[0]
            .to_string()
            .starts_with(&root.join("broken/droplet.yaml").display().to_string()));
    }

    #[test]
    fn test_too_large_droplet_is_refused() {
        let tmp = scratch();
        let root = source_root(&tmp, "src");
        let big = format!(
            "{}# {}\n",
            droplet_yaml("big"),
            "x".repeat(MAX_DROPLET_FILE_BYTES as usize)
        );
        put(&root, "big/droplet.yaml", &big);

        let found = discover(&[dir_spec(root)]);
        assert!(found.droplets.is_empty());
        assert_eq!(
            kinds(&found),
            vec![IssueKind::TooLarge {
                max: MAX_DROPLET_FILE_BYTES
            }]
        );
    }

    #[test]
    fn test_too_deep_folders_are_not_walked() {
        let tmp = scratch();
        let root = source_root(&tmp, "src");
        let mut rel = String::new();
        for i in 0..MAX_WALK_DEPTH {
            rel.push_str(&format!("d{i}/"));
        }
        put(
            &root,
            &format!("{rel}droplet.yaml"),
            &droplet_yaml("deepest"),
        );
        put(
            &root,
            &format!("{rel}d{MAX_WALK_DEPTH}/droplet.yaml"),
            &droplet_yaml("too-deep"),
        );

        let found = discover(&[dir_spec(root)]);
        assert_eq!(names(&found), vec!["deepest"]);
        assert_eq!(
            kinds(&found),
            vec![IssueKind::TooDeep {
                max: MAX_WALK_DEPTH
            }]
        );
    }

    #[test]
    fn test_droplet_yaml_that_is_not_a_file_is_refused() {
        let tmp = scratch();
        let root = source_root(&tmp, "src");
        let dir = mkdirs(&root, "fifo");
        let fifo = CString::new(dir.join(DROPLET_FILE_NAME).to_string_lossy().as_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path; creates a FIFO in the test folder.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);

        let found = discover(&[dir_spec(root)]);
        assert!(found.droplets.is_empty());
        assert_eq!(kinds(&found), vec![IssueKind::NotRegularFile]);
    }

    // A droplet with `scripts:` is refused in the system source,
    // in a git cache and in a folder, and the issue names the reason.
    #[test]
    fn test_scripts_refused_in_every_source() {
        let tmp = scratch();
        let scripted = |name: &str| {
            format!(
                "{}scripts:\n  post_apply: scripts/post-apply.sh\n",
                droplet_yaml(name)
            )
        };
        let sys = source_root(&tmp, SYSTEM_DROPLETS_DIR);
        let trust = my_trust(&sys);
        put(&sys, "sys-cam/droplet.yaml", &scripted("sys-cam"));
        let git = mkdirs(tmp.path(), "cache/official");
        put(&git, "git-cam/droplet.yaml", &scripted("git-cam"));
        let dir = mkdirs(tmp.path(), "local");
        put(&dir, "dir-cam/droplet.yaml", &scripted("dir-cam"));
        let repo = RepoName::new("official".to_string()).unwrap();

        for spec in [
            SourceSpec::system(tmp.path(), trust),
            git_spec(repo, git),
            dir_spec(dir),
        ] {
            let found = discover(std::slice::from_ref(&spec));
            assert!(
                found.droplets.is_empty(),
                "{:?}: {:?}",
                spec.source,
                names(&found)
            );
            assert_eq!(found.issues.len(), 1, "{:?}", found.issues);
            match &found.issues[0].kind {
                IssueKind::Invalid(reason) => {
                    assert!(reason.contains("scripts"), "{reason}")
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn test_system_source_wins_over_git() {
        let tmp = scratch();
        let sys = source_root(&tmp, SYSTEM_DROPLETS_DIR);
        let trust = my_trust(&sys);
        put(&sys, "cam/droplet.yaml", &droplet_yaml("cam"));
        let git = mkdirs(tmp.path(), "cache/official");
        let shadowed = put(&git, "cam/droplet.yaml", &droplet_yaml("cam"));
        put(&git, "wifi/droplet.yaml", &droplet_yaml("wifi"));
        let repo = RepoName::new("official".to_string()).unwrap();

        let found = discover(&[
            SourceSpec::system(tmp.path(), trust),
            git_spec(repo.clone(), git),
        ]);
        let kept: Vec<_> = found
            .droplets
            .iter()
            .map(|d| (d.droplet.name.to_string(), d.source.clone()))
            .collect();
        assert_eq!(
            kept,
            vec![
                ("cam".to_string(), DropletSource::System),
                ("wifi".to_string(), DropletSource::Git { repo }),
            ]
        );
        assert_eq!(
            found.issues,
            vec![Issue {
                path: shadowed,
                kind: IssueKind::Shadowed {
                    name: "cam".to_string(),
                    winner: "system".to_string(),
                },
            }]
        );
        assert_eq!(found.warnings().count(), 1);
        assert_eq!(found.errors().count(), 0);
    }

    #[test]
    fn test_same_name_twice_in_one_source_refuses_every_copy() {
        let tmp = scratch();
        let sys = source_root(&tmp, SYSTEM_DROPLETS_DIR);
        let trust = my_trust(&sys);
        put(&sys, "a/droplet.yaml", &droplet_yaml("cam"));
        put(&sys, "b/droplet.yaml", &droplet_yaml("cam"));
        put(&sys, "c/droplet.yaml", &droplet_yaml("other"));
        // The git copy stays ignored: the name belongs to the system source.
        let git = mkdirs(tmp.path(), "cache/official");
        put(&git, "cam/droplet.yaml", &droplet_yaml("cam"));
        let repo = RepoName::new("official".to_string()).unwrap();

        let found = discover(&[SourceSpec::system(tmp.path(), trust), git_spec(repo, git)]);
        assert_eq!(names(&found), vec!["other"]);
        let duplicate = IssueKind::Duplicate {
            name: "cam".to_string(),
            origin: "system".to_string(),
        };
        let shadowed = IssueKind::Shadowed {
            name: "cam".to_string(),
            winner: "system".to_string(),
        };
        assert_eq!(kinds(&found), vec![duplicate.clone(), duplicate, shadowed]);
        assert_eq!(found.errors().count(), 2);
    }

    // Every git cache counts as one source.
    #[test]
    fn test_same_name_in_two_git_repos_refuses_both() {
        let tmp = scratch();
        let one = mkdirs(tmp.path(), "cache/one");
        let two = mkdirs(tmp.path(), "cache/two");
        put(&one, "cam/droplet.yaml", &droplet_yaml("cam"));
        put(&two, "cam/droplet.yaml", &droplet_yaml("cam"));

        let found = discover(&[
            git_spec(RepoName::new("one".to_string()).unwrap(), one),
            git_spec(RepoName::new("two".to_string()).unwrap(), two),
        ]);
        assert!(found.droplets.is_empty());
        assert_eq!(found.errors().count(), 2);
        assert!(found.issues.iter().all(|i| i.kind
            == IssueKind::Duplicate {
                name: "cam".to_string(),
                origin: "git".to_string(),
            }));
    }

    #[test]
    fn test_missing_sources() {
        let tmp = scratch();
        let missing = tmp.path().join("absent");

        // No package ships droplets yet: nothing to say.
        let found = discover(&[
            SourceSpec::system(&missing, Trust::root_only()),
            git_spec(
                RepoName::new("official".to_string()).unwrap(),
                missing.clone(),
            ),
        ]);
        assert!(found.droplets.is_empty());
        assert!(found.issues.is_empty());

        // A folder named on the command line must exist.
        let found = discover(&[dir_spec(missing.clone())]);
        assert_eq!(found.errors().count(), 1);
        assert!(matches!(found.issues[0].kind, IssueKind::Unreadable(_)));

        // A file is not a source folder.
        let file = put(tmp.path(), "plain", "x");
        let found = discover(&[dir_spec(file)]);
        assert_eq!(
            kinds(&found),
            vec![IssueKind::Unreadable("not a folder".to_string())]
        );
    }

    /// The one issue of a refused source, as text, with no droplet kept.
    fn refused_whole(found: &Discovery) -> String {
        assert!(found.droplets.is_empty(), "{:?}", names(found));
        assert_eq!(found.issues.len(), 1, "{} issues", found.issues.len());
        assert_eq!(found.issues[0].severity(), Severity::Error);
        let text = found.issues[0].to_string();
        assert!(text.contains("the whole source is refused"), "{text}");
        text
    }

    // More than 256 droplet.yaml in one source refuse
    // the whole source, with one issue; other sources are still read.
    #[test]
    fn test_more_than_256_droplets_refuse_the_source() {
        let tmp = scratch();
        let root = source_root(&tmp, "src");
        for i in 0..256 {
            let name = format!("d{i:03}");
            put(&root, &format!("{name}/droplet.yaml"), &droplet_yaml(&name));
        }
        let found = discover(&[dir_spec(root.clone())]);
        assert_eq!(found.droplets.len(), 256);
        assert!(found.issues.is_empty(), "{:?}", found.issues);

        put(&root, "d256/droplet.yaml", &droplet_yaml("d256"));
        let found = discover(&[dir_spec(root.clone())]);
        let text = refused_whole(&found);
        assert!(text.contains("more than 256 droplet.yaml"), "{text}");
        assert_eq!(found.issues[0].path, root);

        let other = source_root(&tmp, "other");
        put(&other, "cam/droplet.yaml", &droplet_yaml("cam"));
        let repo = RepoName::new("official".to_string()).unwrap();
        let found = discover(&[dir_spec(root), git_spec(repo, other)]);
        assert_eq!(names(&found), vec!["cam"]);
        assert_eq!(found.issues.len(), 1);
    }

    // A folder with more than 4096 entries refuses the whole
    // source, with one issue.
    #[test]
    fn test_more_than_4096_entries_in_a_folder_refuse_the_source() {
        let tmp = scratch();
        let root = source_root(&tmp, "src");
        put(&root, "cam/droplet.yaml", &droplet_yaml("cam"));
        let crowded = mkdirs(&root, "crowded");
        for i in 0..4096 {
            fs::write(crowded.join(format!("f{i:04}")), "").unwrap();
        }
        let found = discover(&[dir_spec(root.clone())]);
        assert_eq!(names(&found), vec!["cam"]);

        fs::write(crowded.join("f4096"), "").unwrap();
        let found = discover(&[dir_spec(root)]);
        let text = refused_whole(&found);
        assert!(text.contains("more than 4096 entries"), "{text}");
    }

    // More than 256 issues in one source refuse the whole
    // source, with one issue.
    #[test]
    fn test_more_than_256_issues_refuse_the_source() {
        let tmp = scratch();
        let root = source_root(&tmp, "src");
        put(&root, "cam/droplet.yaml", &droplet_yaml("cam"));
        let links = mkdirs(&root, "links");
        for i in 0..256 {
            symlink("absent", links.join(format!("l{i:03}"))).unwrap();
        }
        let found = discover(&[dir_spec(root.clone())]);
        assert_eq!(names(&found), vec!["cam"]);
        assert_eq!(found.issues.len(), 256);

        symlink("absent", links.join("l256")).unwrap();
        let found = discover(&[dir_spec(root)]);
        let text = refused_whole(&found);
        assert!(text.contains("more than 256 issues"), "{text}");
    }

    #[test]
    fn test_system_source_path_is_under_sysroot() {
        let spec = SourceSpec::system(Path::new("/sysroot"), Trust::root_only());
        assert_eq!(spec.root, Path::new("/sysroot/usr/share/hyprnux/droplets"));
        assert_eq!(spec.trust, Trust { owners: vec![0] });
        assert!(!spec.chain);
    }

    fn repo(name: &str) -> RepoName {
        RepoName::new(name.to_string()).unwrap()
    }

    fn other_uid() -> u32 {
        // SAFETY: geteuid has no precondition and cannot fail.
        unsafe { libc::geteuid() }.wrapping_add(1)
    }

    /// One issue, `SourceRefused`, naming `entry`; nothing kept.
    fn assert_source_refused(found: &Discovery, entry: &Path) {
        assert!(found.droplets.is_empty(), "{:?}", names(found));
        assert_eq!(found.issues.len(), 1, "{:?}", found.issues);
        match &found.issues[0].kind {
            IssueKind::SourceRefused { entry: refused, .. } => {
                assert_eq!(refused, &entry.display().to_string())
            }
            other => panic!("expected SourceRefused, got {other:?}"),
        }
    }

    // One folder of a git cache writable by the group
    // refuses the whole cache, its other droplets too, with one issue.
    #[test]
    fn test_git_folder_writable_by_group_refuses_the_cache() {
        let tmp = scratch();
        let git = source_root(&tmp, "cache/official");
        put(&git, "a/droplet.yaml", &droplet_yaml("a"));
        put(&git, "b/droplet.yaml", &droplet_yaml("b"));
        fs::set_permissions(git.join("b"), fs::Permissions::from_mode(0o775)).unwrap();
        let found = discover(&[git_spec(repo("official"), git.clone())]);
        assert_source_refused(&found, &git.join("b"));
        assert!(found.issues[0].to_string().contains("writable by group"));
    }

    // A droplet.yaml that fails the cache's trust (here
    // writable by the group) refuses the whole cache; a cache of an owner
    // the policy does not hold (root only, as under euid 0) is refused at
    // its root. The tests cannot make a file of another owner: the trust is
    // another uid.
    #[test]
    fn test_git_yaml_of_untrusted_owner_refuses_the_cache() {
        let tmp = scratch();
        let git = source_root(&tmp, "cache/official");
        put(&git, "a/droplet.yaml", &droplet_yaml("a"));
        let mut spec = SourceSpec::git(repo("official"), git.clone(), my_trust(&git));
        let found = discover(std::slice::from_ref(&spec));
        assert_eq!(names(&found), vec!["a"]);
        // Only the yaml fails: the folders stay trusted.
        fs::set_permissions(
            git.join("a/droplet.yaml"),
            fs::Permissions::from_mode(0o664),
        )
        .unwrap();
        let found = discover(std::slice::from_ref(&spec));
        assert_source_refused(&found, &git.join("a/droplet.yaml"));
        // The root itself of another owner: refused at once.
        spec.trust = Trust {
            owners: vec![other_uid()],
        };
        let found = discover(&[spec]);
        assert!(found.droplets.is_empty());
        assert!(matches!(
            found.issues[0].kind,
            IssueKind::UntrustedOwner { .. }
        ));
    }

    // The system source keeps its per-entry rule: one bad folder is
    // skipped with an issue, the others are kept.
    #[test]
    fn test_system_source_skips_one_bad_folder_only() {
        let tmp = scratch();
        let root = source_root(&tmp, SYSTEM_DROPLETS_DIR);
        put(&root, "a/droplet.yaml", &droplet_yaml("a"));
        put(&root, "b/droplet.yaml", &droplet_yaml("b"));
        fs::set_permissions(root.join("b"), fs::Permissions::from_mode(0o775)).unwrap();
        let found = discover(&[SourceSpec::system(tmp.path(), my_trust(&root))]);
        assert_eq!(names(&found), vec!["a"]);
        assert!(matches!(
            found.issues[0].kind,
            IssueKind::WritableByOthers { mode: 0o775 }
        ));
    }

    // A chained source checks every folder from `/`: a folder on the
    // way writable by the group refuses the source, naming that folder.
    #[test]
    fn test_chain_checks_every_folder_from_the_root() {
        let tmp = scratch();
        let git = source_root(&tmp, "cache/official");
        put(&git, "a/droplet.yaml", &droplet_yaml("a"));
        let spec = git_spec(repo("official"), git.clone()).chained();
        assert_eq!(names(&discover(std::slice::from_ref(&spec))), vec!["a"]);

        fs::set_permissions(tmp.path().join("cache"), fs::Permissions::from_mode(0o775)).unwrap();
        let found = discover(std::slice::from_ref(&spec));
        assert_source_refused(&found, &tmp.path().join("cache"));
        // Without the chain, only the root and what is under it count.
        let unchained = SourceSpec {
            chain: false,
            ..spec
        };
        assert_eq!(names(&discover(&[unchained])), vec!["a"]);
    }

    // A chained source is never reached through a link,
    // at any part of its path.
    #[test]
    fn test_chain_refuses_a_link_on_the_way() {
        let tmp = scratch();
        let git = source_root(&tmp, "cache/official");
        put(&git, "a/droplet.yaml", &droplet_yaml("a"));
        symlink(tmp.path().join("cache"), tmp.path().join("via")).unwrap();
        let through = tmp.path().join("via/official");
        let spec = git_spec(repo("official"), through.clone()).chained();
        let found = discover(std::slice::from_ref(&spec));
        assert!(found.droplets.is_empty());
        assert!(
            found.issues[0].to_string().contains("symbolic link"),
            "{:?}",
            found.issues
        );
        // Unchained, a link before the last part is the caller's choice.
        let unchained = SourceSpec {
            chain: false,
            ..spec
        };
        assert_eq!(names(&discover(&[unchained])), vec!["a"]);
    }

    // The real install reads the system source alone, at
    // `/`, owned by root, chained.
    #[test]
    fn test_install_reads_the_system_source_only() {
        let sources = install_sources();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source, DropletSource::System);
        assert_eq!(sources[0].root, Path::new("/usr/share/hyprnux/droplets"));
        assert_eq!(sources[0].trust, Trust::root_only());
        assert!(sources[0].chain);
    }

    // Only a droplet of the system source keeps its folder open for
    // the payload reader; git and `--droplets-dir` droplets never do.
    #[test]
    fn test_only_system_droplets_get_payload_access() {
        let tmp = scratch();
        let root = source_root(&tmp, SYSTEM_DROPLETS_DIR);
        put(&root, "sys/droplet.yaml", &droplet_yaml("sys"));
        let git = mkdirs(tmp.path(), "cache/official");
        put(&git, "g/droplet.yaml", &droplet_yaml("g"));
        let dir = mkdirs(tmp.path(), "local");
        put(&dir, "l/droplet.yaml", &droplet_yaml("l"));
        let found = discover(&[
            SourceSpec::system(tmp.path(), my_trust(&root)),
            git_spec(repo("official"), git),
            dir_spec(dir),
        ]);
        assert_eq!(names(&found), vec!["sys", "g", "l"]);
        let access: Vec<bool> = found.droplets.iter().map(|d| d.access.is_some()).collect();
        assert_eq!(access, vec![true, false, false]);
        let sha = found.droplets[0].access.as_ref().unwrap().yaml_sha256();
        assert_eq!(sha, hex::encode(Sha256::digest(droplet_yaml("sys"))));
    }

    // Without `local_apply` the real install reads the system
    // source alone; with it, each local folder first, applied, chained,
    // owned by root or an accepted owner, then the system source.
    #[test]
    fn test_install_sources_with_local_apply() {
        assert_eq!(install_sources_for(None), install_sources());
        let local = LocalApply {
            dirs: vec![PathBuf::from("/srv/a"), PathBuf::from("/srv/b")],
            owners: vec![1000],
        };
        let sources = install_sources_for(Some(&local));
        assert_eq!(sources.len(), 3);
        for spec in &sources[..2] {
            assert_eq!(spec.source, DropletSource::Dir);
            assert!(spec.applies && spec.chain);
            assert_eq!(spec.trust.owners, vec![0, 1000]);
        }
        assert_eq!(sources[0].root, Path::new("/srv/a"));
        assert_eq!(sources[2], install_sources()[0]);
        // A git cache is never applied.
        let git = git_spec(repo("official"), PathBuf::from("/c")).applied();
        assert!(!git.applies);
    }

    // A local folder owned by a user is refused whole when root
    // reads it, unless that owner is accepted; accepted, its droplets keep
    // their folder open for the payload reader.
    #[test]
    fn test_user_owned_local_folder_needs_acceptance() {
        // SAFETY: geteuid has no precondition and cannot fail.
        let me = unsafe { libc::geteuid() };
        if me == 0 {
            return;
        }
        let tmp = scratch();
        let dir = source_root(&tmp, "local");
        put(&dir, "cam/droplet.yaml", &droplet_yaml("cam"));
        let dir = dir.canonicalize().unwrap();
        let mut local = LocalApply {
            dirs: vec![dir],
            owners: Vec::new(),
        };
        let refused = discover(&install_sources_for(Some(&local))[..1]);
        assert!(refused.droplets.is_empty());
        assert_eq!(refused.errors().count(), 1, "{:?}", refused.issues);

        local.owners.push(me);
        let accepted = discover(&install_sources_for(Some(&local))[..1]);
        assert!(accepted.issues.is_empty(), "{:?}", accepted.issues);
        assert_eq!(names(&accepted), vec!["cam"]);
        assert!(accepted.droplets[0].is_local_applied());
        assert!(accepted.droplets[0].origin().starts_with("local:/"));
    }

    // The same name in an applied local folder read first and
    // in the system source: the local copy wins, the system one is
    // ignored with a warning. Read after the system, the system wins.
    #[test]
    fn test_local_first_wins_over_system() {
        let tmp = scratch();
        let root = source_root(&tmp, SYSTEM_DROPLETS_DIR);
        put(&root, "cam/droplet.yaml", &droplet_yaml("cam"));
        let dir = mkdirs(tmp.path(), "local");
        put(&dir, "cam/droplet.yaml", &droplet_yaml("cam"));
        let system = SourceSpec::system(tmp.path(), my_trust(&root));
        let local = dir_spec(dir.clone()).applied();

        let found = discover(&[local.clone(), system.clone()]);
        assert_eq!(found.droplets.len(), 1);
        assert!(found.droplets[0].is_local_applied());
        assert_eq!(
            kinds(&found),
            vec![IssueKind::Shadowed {
                name: "cam".to_string(),
                winner: "local".to_string()
            }]
        );

        let found = discover(&[system, dir_spec(dir)]);
        assert_eq!(found.droplets[0].source, DropletSource::System);
        assert!(matches!(
            &found.issues[0].kind,
            IssueKind::Shadowed { winner, .. } if winner == "system"
        ));
    }

    // A name held by two local folders sets both copies aside with the
    // duplicate issue and never hides the system copy, whichever side of the
    // system source the local folders are read: the system copy serves as if
    // no local copy existed. A name held once keeps winning as before.
    #[test]
    fn test_same_name_in_two_local_folders_keeps_the_system_copy() {
        let tmp = scratch();
        let root = source_root(&tmp, SYSTEM_DROPLETS_DIR);
        put(&root, "cam/droplet.yaml", &droplet_yaml("cam"));
        let one = mkdirs(tmp.path(), "one");
        put(&one, "cam/droplet.yaml", &droplet_yaml("cam"));
        let two = mkdirs(tmp.path(), "two");
        put(&two, "cam/droplet.yaml", &droplet_yaml("cam"));
        put(&two, "mine/droplet.yaml", &droplet_yaml("mine"));
        let system = SourceSpec::system(tmp.path(), my_trust(&root));
        let duplicate = IssueKind::Duplicate {
            name: "cam".to_string(),
            origin: "local".to_string(),
        };

        for sources in [
            vec![
                dir_spec(one.clone()).applied(),
                dir_spec(two.clone()).applied(),
                system.clone(),
            ],
            vec![system, dir_spec(one), dir_spec(two)],
        ] {
            let found = discover(&sources);
            let kept: Vec<_> = found
                .droplets
                .iter()
                .map(|d| (d.droplet.name.to_string(), d.source.clone()))
                .collect();
            assert_eq!(
                kept.iter().filter(|(name, _)| name == "cam").count(),
                1,
                "{kept:?}"
            );
            assert!(kept.contains(&("cam".to_string(), DropletSource::System)));
            assert!(kept.contains(&("mine".to_string(), DropletSource::Dir)));
            assert_eq!(kinds(&found), vec![duplicate.clone(), duplicate.clone()]);
        }
    }

    // A few kilobytes of anchors and aliases that stand for far more than
    // the size cap are refused as too large, before anything is built; the
    // same droplet without the amplification is read, and a `*` in a comment
    // or a quoted string is not an alias.
    #[test]
    fn test_aliases_cannot_get_around_the_size_cap() {
        let items = vec!["x"; 1000].join(", ");
        let refs = vec!["*rows"; 600].join(", ");
        let bomb = format!(
            "{}rows: &rows [{items}]\ncopies: [{refs}]\n",
            droplet_yaml("cam")
        );
        assert!((bomb.len() as u64) < MAX_DROPLET_FILE_BYTES);
        assert_eq!(
            parse_droplet(bomb.into_bytes(), Path::new("cam.yaml")).unwrap_err(),
            IssueKind::TooLarge {
                max: MAX_DROPLET_FILE_BYTES,
            }
        );

        let starred = format!(
            "# acpi*:HIMX1092:* and /dev/video*\n{}",
            droplet_yaml("cam").replace("\"test\"", "\"binds *fast* &co\"")
        );
        let (droplet, _) = parse_droplet(starred.into_bytes(), Path::new("cam.yaml")).unwrap();
        assert_eq!(droplet.description, "binds *fast* &co");
    }
}

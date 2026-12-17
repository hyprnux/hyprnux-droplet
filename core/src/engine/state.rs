use chrono::{DateTime, Utc};
use serde::de::Error as _;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::core::types::{
    CreatableDir, DropletName, FileMode, PackageName, PatchTarget, SystemPath,
};
use crate::engine::atomic_write::{self, EngineFile, FileProof, Writer};
use crate::error::DropletError;

/// Where the applied droplets are recorded (read by `install --dry-run`
/// under `--sysroot` too). Read and written as [`EngineFile::State`] only:
/// `0644 root:root`, no link, at most 1 MiB, no backup copy.
pub const STATE_FILE: &str = "/etc/hyprnux/droplets/state.yaml";

/// The schema this version writes. Version 1 is still read.
pub const STATE_SCHEMA: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    pub last_updated: DateTime<Utc>,
    pub applied_droplets: Vec<AppliedDroplet>,
    #[serde(default)]
    pub history: Vec<StateSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppliedDroplet {
    pub name: DropletName,
    pub version: u32,
    pub applied_at: DateTime<Utc>,
    pub patches: Vec<AppliedPatch>,
    /// Packages the install of this droplet added: absent before it, then
    /// installed by it. The only packages a disable removes.
    #[serde(default)]
    pub packages_added: Vec<PackageName>,
    /// Packages listed without proof of being added: the whole `packages`
    /// list of a version-1 state, or names asked while nothing proves
    /// what pacman added. Never removed by the engine.
    #[serde(default, rename = "packages", skip_serializing_if = "Vec::is_empty")]
    pub packages_listed: Vec<PackageName>,
    pub repo: String,
    /// sha256 of the catalogue manifest of the version applied, 64
    /// lower-case hex digits. Only a droplet applied from the catalogue has
    /// one: it names the exact bytes this record was laid down from, so that
    /// a repair can insist on them. Absent for every other record, and in a
    /// record an older engine wrote or rewrote.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_pin"
    )]
    pub source_sha256: Option<String>,
    /// Whole files created for `files:`.
    #[serde(default)]
    pub files: Vec<AppliedFile>,
    /// Folders created for them, outermost first.
    #[serde(default)]
    pub dirs: Vec<AppliedDir>,
    /// `partial`: a run or a disable left some of it in place, and these
    /// records are only what is left.
    #[serde(default)]
    pub status: DropletStatus,
    /// The run that wrote this record, 32 lower-case hex digits (empty in
    /// older records). A resume knows by it that its run ended.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub run: String,
}

/// Where a record says its droplet was laid down from: the free text of
/// [`AppliedDroplet::repo`], read once here so that no caller matches on a
/// prefix of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordOrigin<'a> {
    /// The packaged droplets (`system`).
    System,
    /// A local folder (`local:<folder>`), with the folder as recorded.
    Local(&'a str),
    /// The verified catalogue (`catalog`).
    Catalog,
    /// Any other text: a record from an older engine, which named a
    /// repository, or one this version does not know.
    Other,
}

impl<'a> RecordOrigin<'a> {
    /// Reads the `repo` text of a record. It never fails: a text that is not
    /// one of the origins above is [`RecordOrigin::Other`].
    pub fn parse(repo: &'a str) -> Self {
        if let Some(folder) = repo.strip_prefix("local:") {
            return Self::Local(folder);
        }
        match repo {
            "system" => Self::System,
            "catalog" => Self::Catalog,
            _ => Self::Other,
        }
    }
}

/// Reads the optional `source_sha256` of a record, refusing a value that is
/// not 64 lower-case hex digits: a pin that cannot be compared with a digest
/// must fail the read rather than silently never match.
fn deserialize_pin<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let pin = Option::<String>::deserialize(deserializer)?;
    match pin {
        Some(text) if !is_sha256_hex(&text) => Err(D::Error::custom(format!(
            "source_sha256 '{text}' is not 64 lower-case hex digits"
        ))),
        other => Ok(other),
    }
}

impl AppliedDroplet {
    /// Where the record says the droplet came from.
    pub fn origin(&self) -> RecordOrigin<'_> {
        RecordOrigin::parse(&self.repo)
    }

    /// Whether this is the record a replacement leaves once the old version
    /// is taken out and the new one is not laid down yet: `partial`, with no
    /// patch and no file. It names the copy being laid down (its version, its
    /// `repo`, its manifest pin) with the run of the old version, and holds
    /// the packages and the folders the new version goes on with. The
    /// run that lays the new version down starts from it, and what a
    /// rollback or a resume keeps is merged into it; a disable removes the
    /// packages it holds.
    pub fn is_taken_out(&self) -> bool {
        self.status == DropletStatus::Partial && self.patches.is_empty() && self.files.is_empty()
    }
}

/// Whether a recorded droplet is whole.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DropletStatus {
    /// Everything the install wrote is recorded.
    #[default]
    Applied,
    /// Cut, rolled back or disabled with something kept: only what is left
    /// is recorded, packages kept included.
    Partial,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppliedPatch {
    pub target: PathBuf,
    /// sha256 of the file written (older records: of the block alone).
    pub checksum: String,
    /// True only for a file the patcher created: only such
    /// a file is ever removed, and only while it matches the proof below.
    /// A record from an older install loads as false.
    #[serde(default)]
    pub created: bool,
    #[serde(default)]
    pub mode: FileMode,
    #[serde(default)]
    pub uid: u32,
    #[serde(default)]
    pub gid: u32,
    /// sha256 of the file written, 64 lower-case hex digits.
    #[serde(default)]
    pub sha256: String,
}

impl AppliedPatch {
    /// The record of a patch file the patcher just created.
    pub fn created(target: &PatchTarget, proof: &FileProof) -> Self {
        Self {
            target: PathBuf::from(target.as_str()),
            checksum: proof.sha256.clone(),
            created: true,
            mode: proof.mode,
            uid: proof.uid,
            gid: proof.gid,
            sha256: proof.sha256.clone(),
        }
    }

    /// What the removal must find, if this record proves a creation.
    pub fn proof(&self) -> Option<FileProof> {
        (self.created && is_sha256_hex(&self.sha256)).then(|| FileProof {
            sha256: self.sha256.clone(),
            mode: self.mode,
            uid: self.uid,
            gid: self.gid,
        })
    }
}

/// A whole file created for a `files:` entry. Only created files are
/// recorded; one is removed only while it matches this proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedFile {
    pub target: PathBuf,
    #[serde(default)]
    pub mode: FileMode,
    #[serde(default)]
    pub uid: u32,
    #[serde(default)]
    pub gid: u32,
    /// sha256 of the file written, 64 lower-case hex digits.
    #[serde(default)]
    pub sha256: String,
}

impl AppliedFile {
    /// The record of a file just created at `target`.
    pub fn created(target: &SystemPath, proof: &FileProof) -> Self {
        Self {
            target: PathBuf::from(target.as_str()),
            mode: proof.mode,
            uid: proof.uid,
            gid: proof.gid,
            sha256: proof.sha256.clone(),
        }
    }

    /// What the removal must find; none for a sha256 that is not 64
    /// lower-case hex digits.
    pub fn proof(&self) -> Option<FileProof> {
        is_sha256_hex(&self.sha256).then(|| FileProof {
            sha256: self.sha256.clone(),
            mode: self.mode,
            uid: self.uid,
            gid: self.gid,
        })
    }
}

/// A folder created for a `files:` target; removed only while
/// it is empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedDir {
    pub path: PathBuf,
}

impl AppliedDir {
    /// The record of a folder just created.
    pub fn created(dir: &CreatableDir) -> Self {
        Self {
            path: PathBuf::from(dir.as_str()),
        }
    }
}

/// A record a disable keeps, and why: what is still in place and what to
/// do about it.
#[derive(Debug, Clone)]
pub struct Kept<T> {
    pub record: T,
    pub reason: String,
}

/// What a disable left in place. Empty: the droplet is gone.
#[derive(Debug, Clone, Default)]
pub struct DisableLeft {
    pub patches: Vec<Kept<AppliedPatch>>,
    pub files: Vec<Kept<AppliedFile>>,
    pub dirs: Vec<Kept<AppliedDir>>,
}

impl DisableLeft {
    /// One line per kept record: its path, then its reason.
    pub fn lines(&self) -> Vec<String> {
        let patches = self.patches.iter().map(|k| (&k.record.target, &k.reason));
        let files = self.files.iter().map(|k| (&k.record.target, &k.reason));
        let dirs = self.dirs.iter().map(|k| (&k.record.path, &k.reason));
        patches
            .chain(files)
            .chain(dirs)
            .map(|(path, reason)| format!("{} ({reason})", path.display()))
            .collect()
    }
}

fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The most history entries kept, oldest dropped first.
pub const HISTORY_MAX: usize = 10;

/// One entry of the history: what a command did, to which droplets.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub timestamp: DateTime<Utc>,
    /// `install`, `rollback`, `resume`, `disable` or `undo`.
    pub operation: String,
    pub droplets: Vec<String>,
    /// The command that wrote this entry, 32 lower-case hex digits: one
    /// `install` command writes one entry, plus one `rollback` entry if a
    /// droplet failed with something kept. Empty when the command is
    /// not one undo reverts, or by an older install.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
}

impl State {
    pub fn new() -> Self {
        Self {
            version: STATE_SCHEMA,
            last_updated: Utc::now(),
            applied_droplets: Vec::new(),
            history: Vec::new(),
        }
    }

    /// The state at `/`, owned by root. A missing file means nothing is
    /// applied; a file that is not what the engine writes is refused.
    pub fn load() -> Result<Self, DropletError> {
        Self::load_under(Path::new("/"), &[0])
    }

    /// The state under `root`, every folder and the file owned by one of
    /// `owners` (read-only commands under `--sysroot`).
    pub fn load_under(root: &Path, owners: &[u32]) -> Result<Self, DropletError> {
        match atomic_write::read_engine_file(root, owners, EngineFile::State)? {
            Some(bytes) => Self::parse(&bytes),
            None => Ok(Self::new()),
        }
    }

    /// Schema 1 or 2; a version-1 file loads in schema 2, its package names
    /// as listed, never as added. A package name that is not valid refuses
    /// the whole file.
    fn parse(bytes: &[u8]) -> Result<Self, DropletError> {
        let parse_error = |source| DropletError::StateParse {
            path: STATE_FILE.to_string(),
            source,
        };
        let mut state: State = serde_yaml::from_slice(bytes).map_err(parse_error)?;
        if !(1..=STATE_SCHEMA).contains(&state.version) {
            return Err(DropletError::EngineFileRefused {
                label: "state file",
                path: STATE_FILE.to_string(),
                reason: format!(
                    "has schema {}, this version reads 1 to {STATE_SCHEMA}",
                    state.version
                ),
            });
        }
        if state.version == 1 {
            // Version 1 proved no addition: whatever it lists stays listed.
            for droplet in &mut state.applied_droplets {
                let added = std::mem::take(&mut droplet.packages_added);
                droplet.packages_listed.extend(added);
            }
        }
        state.version = STATE_SCHEMA;
        Ok(state)
    }

    /// Writes the state at `/` (see [`State::save_with`]).
    pub fn save(&self) -> Result<(), DropletError> {
        self.save_with(&Writer::system()).map(drop)
    }

    /// Writes the state in schema 2 by `writer`: staged, synced, renamed
    /// over the previous file, `0644`, owned by the writer's owner. No
    /// backup copy is kept.
    pub fn save_with(&self, writer: &Writer) -> Result<FileProof, DropletError> {
        let current = Self {
            version: STATE_SCHEMA,
            ..self.clone()
        };
        let yaml = serde_yaml::to_string(&current).map_err(|source| DropletError::StateParse {
            path: STATE_FILE.to_string(),
            source,
        })?;
        writer.replace(EngineFile::State, yaml.as_bytes())
    }

    pub fn add_droplet(&mut self, droplet: AppliedDroplet) {
        self.applied_droplets.retain(|d| d.name != droplet.name);
        self.applied_droplets.push(droplet);
        self.last_updated = Utc::now();
    }

    pub fn remove_droplet(&mut self, name: &DropletName) -> Option<AppliedDroplet> {
        let pos = self.applied_droplets.iter().position(|d| &d.name == name)?;
        let removed = self.applied_droplets.remove(pos);
        self.last_updated = Utc::now();
        Some(removed)
    }

    /// Ends a disable of `name`, `left` holding what it left in place. With
    /// nothing left, the droplet leaves the state and is returned.
    /// Otherwise it stays `partial`, with only the kept records and its
    /// packages, and the error names each one with its reason.
    pub fn finish_disable(
        &mut self,
        name: &DropletName,
        left: DisableLeft,
    ) -> Result<AppliedDroplet, DropletError> {
        let pos = self
            .applied_droplets
            .iter()
            .position(|d| &d.name == name)
            .ok_or_else(|| DropletError::DropletNotFound(name.to_string()))?;
        self.last_updated = Utc::now();
        let lines = left.lines();
        if lines.is_empty() {
            return Ok(self.applied_droplets.remove(pos));
        }
        let entry = &mut self.applied_droplets[pos];
        entry.patches = left.patches.into_iter().map(|k| k.record).collect();
        entry.files = left.files.into_iter().map(|k| k.record).collect();
        entry.dirs = left.dirs.into_iter().map(|k| k.record).collect();
        entry.status = DropletStatus::Partial;
        Err(DropletError::DisableIncomplete {
            droplet: name.to_string(),
            left: lines.join("; "),
        })
    }

    pub fn get_droplet(&self, name: &DropletName) -> Option<&AppliedDroplet> {
        self.applied_droplets.iter().find(|d| &d.name == name)
    }

    pub fn is_applied(&self, name: &DropletName) -> bool {
        self.applied_droplets.iter().any(|d| &d.name == name)
    }

    pub fn add_snapshot(&mut self, operation: String, droplets: Vec<String>) {
        self.push_snapshot(StateSnapshot {
            timestamp: Utc::now(),
            operation,
            droplets,
            command: String::new(),
        });
    }

    /// Notes that `operation` of `command` was done to `droplet`. The
    /// droplets one command does in one operation share one entry, in the
    /// order they were done; an empty `command` always opens a new entry.
    pub fn record_run(&mut self, operation: &str, droplet: &DropletName, command: &str) {
        if let Some(last) = self.history.last_mut() {
            if !command.is_empty() && last.command == command && last.operation == operation {
                last.droplets.push(droplet.to_string());
                return;
            }
        }
        self.push_snapshot(StateSnapshot {
            timestamp: Utc::now(),
            operation: operation.to_string(),
            droplets: vec![droplet.to_string()],
            command: command.to_string(),
        });
    }

    fn push_snapshot(&mut self, snapshot: StateSnapshot) {
        self.history.push(snapshot);
        if self.history.len() > HISTORY_MAX {
            self.history.remove(0);
        }
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::atomic_write::{OwnerPolicy, STAGING_DIR};
    use crate::test_dirs::scratch;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    use tempfile::TempDir;

    fn create_test_droplet(name: &str) -> AppliedDroplet {
        AppliedDroplet {
            name: DropletName::new(name.to_string()).unwrap(),
            version: 1,
            applied_at: Utc::now(),
            patches: vec![],
            packages_added: vec![],
            packages_listed: vec![],
            repo: "test-repo".to_string(),
            source_sha256: None,
            files: vec![],
            dirs: vec![],
            status: DropletStatus::Applied,
            run: String::new(),
        }
    }

    fn package(name: &str) -> PackageName {
        PackageName::new(name.to_string()).unwrap()
    }

    /// A test root with `/etc/hyprnux/droplets`, all `0755`, owned by the
    /// user running the tests, who is the owner of the policy.
    struct Root {
        dir: TempDir,
        uid: u32,
    }

    impl Root {
        fn new() -> Self {
            let dir = scratch("state-");
            for part in ["etc", "etc/hyprnux", "etc/hyprnux/droplets"] {
                fs::create_dir(dir.path().join(part)).unwrap();
                fs::set_permissions(dir.path().join(part), Permissions::from_mode(0o755)).unwrap();
            }
            let uid = fs::metadata(dir.path()).unwrap().uid();
            Self { dir, uid }
        }

        fn writer(&self) -> Writer {
            Writer::with_root(self.dir.path(), OwnerPolicy::with_uid(self.uid))
        }

        fn load(&self) -> Result<State, DropletError> {
            State::load_under(self.dir.path(), &[self.uid])
        }

        fn file(&self) -> PathBuf {
            self.dir.path().join(STATE_FILE.trim_start_matches('/'))
        }

        /// Every name in the state folder and in the staging folder.
        fn names(&self) -> Vec<String> {
            let mut names = Vec::new();
            for dir in ["etc/hyprnux/droplets", STAGING_DIR.trim_start_matches('/')] {
                if let Ok(entries) = fs::read_dir(self.dir.path().join(dir)) {
                    for entry in entries {
                        names.push(entry.unwrap().file_name().to_string_lossy().into_owned());
                    }
                }
            }
            names.sort();
            names
        }
    }

    /// A file made by the test itself, outside the engine.
    fn put(path: &Path, bytes: &[u8]) {
        use std::io::Write;
        fs::File::create(path).unwrap().write_all(bytes).unwrap();
    }

    fn assert_refused(result: Result<impl std::fmt::Debug, DropletError>, what: &str) {
        match result {
            Err(DropletError::EngineFileRefused {
                label,
                path,
                reason,
            }) => {
                assert_eq!(label, "state file");
                assert_eq!(path, STATE_FILE);
                assert!(reason.contains(what), "{reason}");
            }
            other => panic!("expected a refused state file ({what}), got {other:?}"),
        }
    }

    #[test]
    fn test_new_state() {
        let state = State::new();
        assert_eq!(state.version, STATE_SCHEMA);
        assert_eq!(state.applied_droplets.len(), 0);
        assert_eq!(state.history.len(), 0);
    }

    // The state is written in schema 2, 0644, owned by the policy's
    // owner, through the staging folder; no backup copy, nothing left in
    // the staging folder. A second save replaces the first.
    #[test]
    fn test_state_written_0644_without_backup() {
        let root = Root::new();
        let mut state = State::new();
        let mut droplet = create_test_droplet("cam");
        droplet.packages_added = vec![package("x-tools")];
        droplet.packages_listed = vec![package("x-libs")];
        state.add_droplet(droplet);
        let proof = state.save_with(&root.writer()).unwrap();
        assert_eq!(proof.mode.as_u32(), 0o644);

        let meta = fs::symlink_metadata(root.file()).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.mode() & 0o7777, 0o644);
        assert_eq!(meta.uid(), root.uid);
        assert_eq!(root.names(), vec!["staging", "state.yaml"]);
        let text = fs::read_to_string(root.file()).unwrap();
        assert!(text.contains("version: 2"), "{text}");

        let loaded = root.load().unwrap();
        assert_eq!(loaded.version, STATE_SCHEMA);
        assert_eq!(
            loaded.applied_droplets[0].packages_added,
            vec![package("x-tools")]
        );
        assert_eq!(
            loaded.applied_droplets[0].packages_listed,
            vec![package("x-libs")]
        );

        let mut again = loaded.clone();
        again.applied_droplets.clear();
        again.save_with(&root.writer()).unwrap();
        assert!(root.load().unwrap().applied_droplets.is_empty());
        assert_eq!(root.names(), vec!["staging", "state.yaml"]);
    }

    // A failure before the rename leaves the previous state whole.
    #[test]
    fn test_failure_before_rename_keeps_previous_state() {
        let root = Root::new();
        let mut state = State::new();
        state.add_droplet(create_test_droplet("cam"));
        state.save_with(&root.writer()).unwrap();
        let before = fs::read(root.file()).unwrap();

        let mut writer = root.writer();
        writer.hooks.fail_before_rename = true;
        assert!(State::new().save_with(&writer).is_err());
        assert_eq!(fs::read(root.file()).unwrap(), before);
        assert_eq!(root.names(), vec!["staging", "state.yaml"]);
    }

    // State: a link is refused by the reader and by the writer, never
    // followed nor replaced; what it points to is left as it is.
    #[test]
    fn test_state_link_refused_nothing_written() {
        let root = Root::new();
        let other = root.dir.path().join("other.yaml");
        put(&other, b"version: 2\n");
        symlink(&other, root.file()).unwrap();

        assert_refused(root.load(), "is a link");
        assert_refused(State::new().save_with(&root.writer()), "is a link");
        assert!(fs::symlink_metadata(root.file())
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&other).unwrap(), "version: 2\n");
        assert_eq!(root.names(), vec!["state.yaml"]);
    }

    // State: writable by group or others, or larger than 1 MiB →
    // refused by the reader and the writer, the file left as it is.
    #[test]
    fn test_state_writable_or_too_large_refused_nothing_written() {
        for (mode, size, what) in [
            (0o664, 10, "writable by group or others"),
            (0o646, 10, "writable by group or others"),
            (0o644, 1024 * 1024 + 1, "larger than 1048576 bytes"),
        ] {
            let root = Root::new();
            put(&root.file(), &vec![b'#'; size]);
            fs::set_permissions(root.file(), Permissions::from_mode(mode)).unwrap();
            let before = fs::read(root.file()).unwrap();

            assert_refused(root.load(), what);
            assert_refused(State::new().save_with(&root.writer()), what);
            assert_eq!(fs::read(root.file()).unwrap(), before);
            assert_eq!(root.names(), vec!["state.yaml"]);
        }
    }

    // Aliases must not get around the cap on the file: a few kilobytes that
    // expand past twice the cap are refused like a file past the cap.
    #[test]
    fn test_state_aliases_past_the_bound_refused() {
        let root = Root::new();
        let rows = vec!["x"; 2000].join(", ");
        let refs = vec!["*rows"; 1100].join(", ");
        let bomb = format!("rows: &rows [{rows}]\ncopies: [{refs}]\n");
        assert!(bomb.len() < 1024 * 1024);
        put(&root.file(), bomb.as_bytes());
        fs::set_permissions(root.file(), Permissions::from_mode(0o644)).unwrap();

        assert_refused(root.load(), "larger than 1048576 bytes");
        assert_eq!(fs::read(root.file()).unwrap(), bomb.as_bytes());
    }

    // State: a state file of another owner is refused, and so is a
    // folder of another owner on the way (the policy names the owner).
    #[test]
    fn test_state_of_another_owner_refused() {
        let root = Root::new();
        State::new().save_with(&root.writer()).unwrap();
        let meta = fs::symlink_metadata(root.file()).unwrap();
        let other = root.uid.wrapping_add(1);
        assert_refused(
            check_engine_meta_for_test(&meta, &[other]),
            "is not owned by root",
        );
        assert_refused(
            State::load_under(root.dir.path(), &[other]),
            "belongs to uid",
        );
    }

    fn check_engine_meta_for_test(meta: &fs::Metadata, owners: &[u32]) -> Result<(), DropletError> {
        atomic_write::check_engine_meta(EngineFile::State, meta, owners)
    }

    // A state too large to write is refused before anything is staged.
    #[test]
    fn test_state_over_bound_never_written() {
        let root = Root::new();
        let mut state = State::new();
        state.add_snapshot("x".repeat(1024 * 1024 + 1), Vec::new());
        assert_refused(state.save_with(&root.writer()), "larger than 1048576 bytes");
        assert!(root.names().is_empty(), "{:?}", root.names());
    }

    // A version-1 state loads in schema 2; its package names are
    // listed, never added, so no disable passes them to pacman.
    #[test]
    fn test_version_1_packages_are_listed_never_added() {
        let yaml = "version: 1\nlast_updated: 2026-01-01T00:00:00Z\napplied_droplets:\n\
                    - name: cam\n  version: 1\n  applied_at: 2026-01-01T00:00:00Z\n  \
                    patches: []\n  packages: [libcamera-ipa]\n  \
                    packages_added: [x-tools]\n  repo: official\n";
        let mut state = State::parse(yaml.as_bytes()).unwrap();
        assert_eq!(state.version, STATE_SCHEMA);
        let cam = &state.applied_droplets[0];
        assert!(cam.packages_added.is_empty());
        assert_eq!(
            cam.packages_listed,
            vec![package("libcamera-ipa"), package("x-tools")]
        );
        let name = cam.name.clone();
        let removed = state.finish_disable(&name, DisableLeft::default()).unwrap();
        assert!(removed.packages_added.is_empty());
    }

    // A package name that is a pacman option refuses the whole
    // file, in either list; so does a schema this version does not know.
    #[test]
    fn test_invalid_package_name_or_schema_refuses_the_state() {
        let head = "last_updated: 2026-01-01T00:00:00Z\napplied_droplets:\n\
                    - name: cam\n  version: 1\n  applied_at: 2026-01-01T00:00:00Z\n  \
                    patches: []\n  repo: official\n";
        for (version, list) in [
            (1, "packages: [\"--cascade\"]"),
            (2, "packages_added: [\"-dd\"]"),
            (2, "packages: [\"Bad\"]"),
        ] {
            let yaml = format!("version: {version}\n{head}  {list}\n");
            let error = State::parse(yaml.as_bytes()).unwrap_err();
            assert!(matches!(error, DropletError::StateParse { .. }), "{error}");
        }
        let future = format!("version: 3\n{head}");
        assert_refused(State::parse(future.as_bytes()), "has schema 3");
    }

    // Nothing at the state path, or no state folder: nothing is applied.
    #[test]
    fn test_missing_state_or_folder_is_empty() {
        let root = Root::new();
        assert!(root.load().unwrap().applied_droplets.is_empty());
        let bare = scratch("state-bare-");
        let uid = fs::metadata(bare.path()).unwrap().uid();
        assert!(State::load_under(bare.path(), &[uid])
            .unwrap()
            .applied_droplets
            .is_empty());
    }

    #[test]
    fn test_add_droplet() {
        let mut state = State::new();
        let droplet = create_test_droplet("nvidia");

        state.add_droplet(droplet);
        assert_eq!(state.applied_droplets.len(), 1);
        assert!(state.is_applied(&DropletName::new("nvidia".to_string()).unwrap()));
    }

    #[test]
    fn test_remove_droplet() {
        let mut state = State::new();
        let droplet = create_test_droplet("nvidia");
        let name = droplet.name.clone();

        state.add_droplet(droplet);
        assert!(state.is_applied(&name));

        let removed = state.remove_droplet(&name);
        assert!(removed.is_some());
        assert!(!state.is_applied(&name));
        assert_eq!(state.applied_droplets.len(), 0);
    }

    #[test]
    fn test_get_droplet() {
        let mut state = State::new();
        let droplet = create_test_droplet("nvidia");
        let name = droplet.name.clone();

        state.add_droplet(droplet);

        let found = state.get_droplet(&name);
        assert!(found.is_some());
        assert_eq!(found.unwrap().name, name);
    }

    #[test]
    fn test_add_snapshot() {
        let mut state = State::new();

        state.add_snapshot("install".to_string(), vec!["nvidia".to_string()]);
        assert_eq!(state.history.len(), 1);
        assert_eq!(state.history[0].operation, "install");
    }

    #[test]
    fn test_snapshot_limit() {
        let mut state = State::new();

        for i in 0..15 {
            state.add_snapshot(format!("op{}", i), vec![]);
        }

        assert_eq!(state.history.len(), 10);
        assert_eq!(state.history[0].operation, "op5");
    }

    // One command writes one entry per operation, its droplets in the
    // order done; another command, another operation or no command opens
    // a new entry. The command survives a save and a load.
    #[test]
    fn test_record_run_groups_one_command() {
        let root = Root::new();
        let name = |n: &str| DropletName::new(n.to_string()).unwrap();
        let one = "a".repeat(32);
        let two = "b".repeat(32);
        let mut state = State::new();
        state.record_run("install", &name("x"), &one);
        state.record_run("install", &name("y"), &one);
        state.record_run("rollback", &name("z"), &one);
        state.record_run("install", &name("w"), &two);
        state.record_run("disable", &name("w"), "");
        state.record_run("disable", &name("x"), "");
        let entries: Vec<(&str, Vec<&str>, &str)> = state
            .history
            .iter()
            .map(|e| {
                let names = e.droplets.iter().map(String::as_str).collect();
                (e.operation.as_str(), names, e.command.as_str())
            })
            .collect();
        assert_eq!(
            entries,
            [
                ("install", vec!["x", "y"], one.as_str()),
                ("rollback", vec!["z"], one.as_str()),
                ("install", vec!["w"], two.as_str()),
                ("disable", vec!["w"], ""),
                ("disable", vec!["x"], ""),
            ]
        );
        state.save_with(&root.writer()).unwrap();
        let loaded = root.load().unwrap();
        assert_eq!(loaded.history[0].command, one);
        assert_eq!(loaded.history[3].command, "");
        let yaml = fs::read_to_string(root.file()).unwrap();
        assert_eq!(yaml.matches("command:").count(), 3, "{yaml}");
    }

    #[test]
    fn test_save_and_load() {
        let root = Root::new();
        let mut state = State::new();
        state.add_droplet(create_test_droplet("nvidia"));
        state.add_snapshot("install".to_string(), vec!["nvidia".to_string()]);

        state.save_with(&root.writer()).unwrap();

        let loaded = root.load().unwrap();
        assert_eq!(loaded.applied_droplets.len(), 1);
        assert_eq!(loaded.history.len(), 1);
        assert_eq!(loaded.applied_droplets[0].name.as_str(), "nvidia");
    }

    // A patch recorded by an older install (backup by base name, no proof) still
    // loads, as not created: its file is never removed.
    #[test]
    fn test_applied_patch_from_an_older_install_loads_without_proof() {
        let yaml = "target: /etc/hyprnux/hyprland.d/40-droplet-t.lua\nchecksum: abc\n\
                    backup_path: /var/lib/hyprnux/droplets/backups/40-droplet-t.lua\n";
        let old: AppliedPatch = serde_yaml::from_str(yaml).unwrap();
        assert!(!old.created);
        assert_eq!(old.proof(), None);
    }

    // A created patch keeps its proof through the state file; a sha256
    // that is not 64 lower-case hex digits gives no proof.
    #[test]
    fn test_applied_patch_keeps_its_creation_proof() {
        let target = PatchTarget::for_droplet(&DropletName::new("t".to_string()).unwrap());
        let proof = FileProof {
            sha256: "a".repeat(64),
            mode: FileMode::default(),
            uid: 0,
            gid: 0,
        };
        let applied = AppliedPatch::created(&target, &proof);
        let yaml = serde_yaml::to_string(&applied).unwrap();
        let back: AppliedPatch = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(back.proof(), Some(proof));
        assert_eq!(back.target, PathBuf::from(target.as_str()));

        let (upper, short) = ("A".repeat(64), "a".repeat(63));
        for bad in ["", "abc", upper.as_str(), short.as_str()] {
            let mut broken = back.clone();
            broken.sha256 = bad.to_string();
            assert_eq!(broken.proof(), None, "{bad:?}");
        }
    }

    // A droplet recorded by an older install (no `files` or `dirs`) still loads,
    // with nothing to remove.
    #[test]
    fn test_applied_droplet_from_an_older_install_loads_without_files() {
        let yaml = "name: t\nversion: 1\napplied_at: 2026-11-14T00:00:00Z\n\
                    patches: []\npackages: []\nrepo: official\n";
        let old: AppliedDroplet = serde_yaml::from_str(yaml).unwrap();
        assert!(old.files.is_empty());
        assert!(old.dirs.is_empty());
    }

    // The repo text of a record is read as one origin: the folder of a local
    // record is kept, and any text that names no origin is `Other`.
    #[test]
    fn test_record_origin_is_read_from_the_repo_text() {
        for (repo, origin) in [
            ("system", RecordOrigin::System),
            ("local:/srv/x", RecordOrigin::Local("/srv/x")),
            ("local:", RecordOrigin::Local("")),
            ("catalog", RecordOrigin::Catalog),
            ("official", RecordOrigin::Other),
            ("", RecordOrigin::Other),
            ("System", RecordOrigin::Other),
            ("catalog:x", RecordOrigin::Other),
            ("xlocal:/a", RecordOrigin::Other),
        ] {
            assert_eq!(RecordOrigin::parse(repo), origin, "{repo:?}");
        }
        let mut droplet = create_test_droplet("t");
        droplet.repo = "local:/srv/d".to_string();
        assert_eq!(droplet.origin(), RecordOrigin::Local("/srv/d"));
    }

    // The catalogue pin is written only when there is one, so a state that
    // holds none stays as it was; a record without the key loads with none.
    #[test]
    fn test_source_pin_is_written_only_when_present() {
        let mut droplet = create_test_droplet("t");
        let plain = serde_yaml::to_string(&droplet).unwrap();
        assert!(!plain.contains("source_sha256"), "{plain}");
        let old: AppliedDroplet = serde_yaml::from_str(&plain).unwrap();
        assert_eq!(old.source_sha256, None);

        let pin = "c".repeat(64);
        droplet.source_sha256 = Some(pin.clone());
        let pinned = serde_yaml::to_string(&droplet).unwrap();
        assert!(pinned.contains(&format!("source_sha256: {pin}")));
        let back: AppliedDroplet = serde_yaml::from_str(&pinned).unwrap();
        assert_eq!(back.source_sha256, droplet.source_sha256);
    }

    // A pin that is not 64 lower-case hex digits refuses the record, so the
    // whole state file, rather than a pin that can never match a digest.
    #[test]
    fn test_invalid_source_pin_refuses_the_state() {
        let head = "version: 2\nlast_updated: 2026-01-01T00:00:00Z\napplied_droplets:\n\
                    - name: cam\n  version: 1\n  applied_at: 2026-01-01T00:00:00Z\n  \
                    patches: []\n  repo: catalog\n";
        let (upper, short) = ("C".repeat(64), "c".repeat(63));
        for bad in ["abc", upper.as_str(), short.as_str(), "\"\""] {
            let yaml = format!("{head}  source_sha256: {bad}\n");
            let error = State::parse(yaml.as_bytes()).unwrap_err();
            assert!(matches!(error, DropletError::StateParse { .. }), "{bad}");
        }
        let good = format!("{head}  source_sha256: {}\n", "c".repeat(64));
        let state = State::parse(good.as_bytes()).unwrap();
        assert_eq!(
            state.applied_droplets[0].source_sha256,
            Some("c".repeat(64))
        );
    }

    // A created file and folder keep their record through the state file;
    // a sha256 that is not 64 lower-case hex digits gives no proof.
    #[test]
    fn test_applied_file_and_dir_keep_their_record() {
        let target = SystemPath::new("/etc/libcamera/ipa/simple/x.yaml".to_string()).unwrap();
        let proof = FileProof {
            sha256: "b".repeat(64),
            mode: FileMode::new("0640".to_string()).unwrap(),
            uid: 0,
            gid: 0,
        };
        let mut droplet = create_test_droplet("t");
        droplet.files.push(AppliedFile::created(&target, &proof));
        let dir = CreatableDir::new("/etc/libcamera/ipa/simple".to_string()).unwrap();
        droplet.dirs.push(AppliedDir::created(&dir));
        let yaml = serde_yaml::to_string(&droplet).unwrap();
        let back: AppliedDroplet = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(back.files[0].proof(), Some(proof));
        assert_eq!(back.files[0].target, PathBuf::from(target.as_str()));
        assert_eq!(back.dirs[0].path, PathBuf::from(dir.as_str()));

        let (upper, short) = ("B".repeat(64), "b".repeat(63));
        for bad in ["", "abc", upper.as_str(), short.as_str()] {
            let mut broken = back.files[0].clone();
            broken.sha256 = bad.to_string();
            assert_eq!(broken.proof(), None, "{bad:?}");
        }
    }

    // A droplet whose disable left recorded `files:` or
    // folders in place stays in the state, with only those, and the error
    // names each one with its reason. Nothing left: the droplet leaves the
    // state.
    #[test]
    fn test_finish_disable_keeps_droplet_with_recorded_files() {
        let target = SystemPath::new("/etc/libcamera/ipa/simple/x.yaml".to_string()).unwrap();
        let proof = FileProof {
            sha256: "b".repeat(64),
            mode: FileMode::default(),
            uid: 0,
            gid: 0,
        };
        let dir = CreatableDir::new("/etc/libcamera/ipa/simple".to_string()).unwrap();
        let gone = SystemPath::new("/etc/libcamera/ipa/simple/gone.yaml".to_string()).unwrap();
        let file = AppliedFile::created(&target, &proof);
        let folder = AppliedDir::created(&dir);
        let mut droplet = create_test_droplet("t");
        droplet.files.push(file.clone());
        droplet.files.push(AppliedFile::created(&gone, &proof));
        droplet.dirs.push(folder.clone());
        let name = droplet.name.clone();
        let mut state = State::new();
        state.add_droplet(droplet);
        let left = DisableLeft {
            patches: Vec::new(),
            files: vec![Kept {
                record: file,
                reason: "file by hand".to_string(),
            }],
            dirs: vec![Kept {
                record: folder,
                reason: "folder by hand".to_string(),
            }],
        };

        match state.finish_disable(&name, left) {
            Err(DropletError::DisableIncomplete { droplet, left }) => {
                assert_eq!(droplet, "t");
                assert!(left.contains(target.as_str()), "{left}");
                assert!(left.contains("file by hand"), "{left}");
                assert!(left.contains(dir.as_str()), "{left}");
                assert!(left.contains("folder by hand"), "{left}");
                assert!(!left.contains(gone.as_str()), "{left}");
            }
            other => panic!("expected DisableIncomplete, got {other:?}"),
        }
        let still = state
            .get_droplet(&name)
            .expect("the state no longer lists t");
        assert_eq!(still.files.len(), 1, "a file not left is still recorded");
        assert_eq!(still.files[0].proof(), Some(proof));
        assert_eq!(still.dirs[0].path, PathBuf::from(dir.as_str()));

        assert_eq!(
            state
                .finish_disable(&name, DisableLeft::default())
                .unwrap()
                .name,
            name
        );
        assert!(!state.is_applied(&name));
        assert!(matches!(
            state.finish_disable(&name, DisableLeft::default()),
            Err(DropletError::DropletNotFound(_))
        ));
    }

    // A record is the one a replacement leaves (taken out) only while it is
    // partial and holds no patch and no file: its packages and folders do not
    // matter, and a whole record, or one that still holds a file or a patch,
    // is never one.
    #[test]
    fn test_is_taken_out_reads_status_patches_and_files() {
        let target = SystemPath::new("/etc/libcamera/ipa/simple/x.yaml".to_string()).unwrap();
        let patch = PatchTarget::for_droplet(&DropletName::new("t".to_string()).unwrap());
        let proof = FileProof {
            sha256: "b".repeat(64),
            mode: FileMode::default(),
            uid: 0,
            gid: 0,
        };
        let mut record = create_test_droplet("t");
        assert!(!record.is_taken_out());

        record.status = DropletStatus::Partial;
        assert!(record.is_taken_out());
        record.packages_added = vec![package("x-tools")];
        record.dirs.push(AppliedDir::created(
            &CreatableDir::new("/etc/libcamera".to_string()).unwrap(),
        ));
        assert!(record.is_taken_out());

        let mut with_file = record.clone();
        with_file.files.push(AppliedFile::created(&target, &proof));
        assert!(!with_file.is_taken_out());

        let mut with_patch = record.clone();
        with_patch
            .patches
            .push(AppliedPatch::created(&patch, &proof));
        assert!(!with_patch.is_taken_out());

        record.status = DropletStatus::Applied;
        assert!(!record.is_taken_out());
    }

    #[test]
    fn test_replace_existing_droplet() {
        let mut state = State::new();
        let droplet1 = create_test_droplet("nvidia");
        let mut droplet2 = create_test_droplet("nvidia");
        droplet2.version = 2;

        state.add_droplet(droplet1);
        assert_eq!(state.applied_droplets.len(), 1);
        assert_eq!(state.applied_droplets[0].version, 1);

        state.add_droplet(droplet2);
        assert_eq!(state.applied_droplets.len(), 1);
        assert_eq!(state.applied_droplets[0].version, 2);
    }
}

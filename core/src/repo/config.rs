use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::core::discovery::{open_issue, IssueKind, Trust};
use crate::core::yaml_bounds::expands_past;
use crate::error::DropletError;

pub const CONFIG_FILE: &str = "/etc/hyprnux/droplets/repos.yaml";
/// Largest `repos.yaml`, in bytes.
pub const MAX_CONFIG_FILE_BYTES: u64 = 64 * 1024;
/// What `repos.yaml` may expand to once its YAML aliases are replayed: nodes
/// plus bytes of text, twice the file cap (see the `yaml_bounds` module).
const MAX_CONFIG_EXPANDED: usize = 2 * MAX_CONFIG_FILE_BYTES as usize;
/// The folder where older versions kept their git clones, which is also the
/// engine's state folder: a local folder never lies in it.
const LEGACY_CACHE_DIR: &str = "/var/lib/hyprnux/droplets";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoConfig {
    /// What an older `repos.yaml` listed under `repos` (git repositories).
    /// Kept as read, so that saving the file loses nothing, and never used
    /// to fetch or read anything: any value is accepted, so an old or odd
    /// entry never fails the load.
    #[serde(default, skip_serializing_if = "is_unset")]
    pub repos: serde_yaml::Value,
    /// Local droplet folders, read after the system source; listed and
    /// planned, never applied, unless `local_apply` is set. Empty unless the administrator lists one:
    /// absolute, without `.` or `..`, checked on load.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_dirs: Vec<PathBuf>,
    /// The commands that apply (`install`, `upgrade`)
    /// read `local_dirs` too, first: a local droplet wins over the system
    /// copy of the same name, for every command. False by default. Only
    /// believed from a repos.yaml owned by root, not writable by group or
    /// others ([`RepoConfig::load_trusted`]).
    #[serde(default, skip_serializing_if = "is_false")]
    pub local_apply: bool,
    /// Owners besides root accepted for a `local_dirs` folder (and the
    /// folders above it) when root reads it: a development checkout. Empty
    /// by default; same trust condition as `local_apply`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_owners: Vec<u32>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Whether a `repos` value holds nothing: absent, null, or an empty list,
/// map or text.
fn is_unset(value: &serde_yaml::Value) -> bool {
    use serde_yaml::Value;
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Sequence(items) => items.is_empty(),
        Value::Mapping(entries) => entries.is_empty(),
        _ => false,
    }
}

/// What the commands that apply read from `local_dirs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalApply {
    pub dirs: Vec<PathBuf>,
    /// Owners accepted besides root.
    pub owners: Vec<u32>,
}

/// Checks `path` and every folder from `top` down to it: no link, owner
/// in `trust`, no group or other write bit. `path` must be under `top`.
pub fn check_config_trust(path: &Path, top: &Path, trust: &Trust) -> Result<(), String> {
    let rest = path
        .strip_prefix(top)
        .map_err(|_| format!("{} is not under {}", path.display(), top.display()))?;
    let mut current = top.to_path_buf();
    let mut parts = vec![current.clone()];
    for part in rest.components() {
        current.push(part);
        parts.push(current.clone());
    }
    for part in &parts {
        let meta = fs::symlink_metadata(part).map_err(|e| format!("{}: {e}", part.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("{} is a link", part.display()));
        }
        trust
            .check(&meta)
            .map_err(|kind| format!("{}: {kind}", part.display()))?;
    }
    Ok(())
}

/// Whether opening a file failed because it, or a folder above it, is not
/// there: the same answer as the file not existing.
fn is_missing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ENOTDIR)
}

/// `path` with its links resolved. A folder that is not there yet is
/// resolved through its deepest existing ancestor, and the part that is
/// missing is appended: a link above a folder to come must count as much
/// as one on a folder that exists. `None` when it cannot be resolved: a
/// link that points nowhere, a loop of links, a folder that cannot be
/// searched, or a path that ends in `..`.
fn resolve_with_missing_tail(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut head = path;
    loop {
        match fs::canonicalize(head) {
            Ok(mut resolved) => {
                for part in missing.iter().rev() {
                    resolved.push(part);
                }
                return Some(resolved);
            }
            // A dangling link is missing for `canonicalize` too, but it is
            // an entry: stepping over it would hide where it points.
            Err(e) if is_missing(&e) && fs::symlink_metadata(head).is_err() => {
                missing.push(head.file_name()?);
                head = head.parent()?;
            }
            Err(_) => return None,
        }
    }
}

/// The bytes of the config file at `path`; `None` when there is no file
/// (or a folder above it is missing). The file is opened without following a
/// link and without waiting, then checked on the descriptor that is read: it
/// must be a regular file of at most [`MAX_CONFIG_FILE_BYTES`]. A link, a
/// FIFO, a device or a file past the bound is refused, never followed,
/// waited on or read whole: under `--sysroot` the file lies in a tree that
/// the person running the command chose, and root reads it at `/`.
fn read_config_file(path: &Path) -> Result<Option<Vec<u8>>, DropletError> {
    let refused =
        |kind: IssueKind| DropletError::RepoRefused(format!("{}: {kind}", path.display()));
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if is_missing(&e) => return Ok(None),
        Err(e) => {
            return Err(match open_issue(&e, path) {
                IssueKind::SymlinkSkipped => refused(IssueKind::SymlinkSkipped),
                _ => DropletError::Io(e),
            })
        }
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(refused(IssueKind::NotRegularFile));
    }
    let too_large = IssueKind::TooLarge {
        max: MAX_CONFIG_FILE_BYTES,
    };
    if meta.len() > MAX_CONFIG_FILE_BYTES {
        return Err(refused(too_large));
    }
    let mut bytes = Vec::new();
    (&file)
        .take(MAX_CONFIG_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CONFIG_FILE_BYTES {
        return Err(refused(too_large));
    }
    // Aliases must not get around the cap on the file.
    let text = std::str::from_utf8(&bytes).unwrap_or("");
    if expands_past(text, MAX_CONFIG_EXPANDED) {
        return Err(refused(too_large));
    }
    Ok(Some(bytes))
}

/// Refuses a local folder that holds a clone: one with a `.git` entry (never
/// followed), or one in the folder of the old clones ([`LEGACY_CACHE_DIR`]) or
/// below it. Both folders are resolved first, so a path below a link is seen
/// for what it is; the comparison is made component by component, so a
/// sibling sharing the prefix is not under it. A folder that cannot be
/// resolved is refused. Root must never apply what was downloaded.
pub fn check_local_dir_source(path: &Path) -> Result<(), DropletError> {
    let downloaded = match resolve_with_missing_tail(path) {
        None => true,
        Some(real) => {
            let cache = resolve_with_missing_tail(Path::new(LEGACY_CACHE_DIR))
                .unwrap_or_else(|| PathBuf::from(LEGACY_CACHE_DIR));
            path.starts_with(LEGACY_CACHE_DIR)
                || real.starts_with(&cache)
                || fs::symlink_metadata(real.join(".git")).is_ok()
        }
    };
    if downloaded {
        Err(DropletError::RepoRefused(format!(
            "Folder '{}' is refused: droplets downloaded from the network are never applied.",
            path.display()
        )))
    } else {
        Ok(())
    }
}

/// Refuses a local droplet folder that is relative, or holds `.` or `..`.
/// Read on the bytes: `Path::components` drops a `.` in the middle.
pub fn check_local_dir(path: &Path) -> Result<(), DropletError> {
    let plain = path.is_absolute()
        && path
            .as_os_str()
            .as_bytes()
            .split(|b| *b == b'/')
            .all(|part| part != b"." && part != b"..");
    if plain {
        Ok(())
    } else {
        Err(DropletError::RepoRefused(format!(
            "local_dirs entry '{}' must be absolute, without '.' or '..'",
            path.display()
        )))
    }
}

impl RepoConfig {
    /// Whether the file still lists repositories under `repos`: they are
    /// ignored, and `status` says so once.
    pub fn has_legacy_repos(&self) -> bool {
        !is_unset(&self.repos)
    }

    pub fn load() -> Result<Self, DropletError> {
        Self::load_from(CONFIG_FILE)
    }

    /// The config as the commands that apply believe it: `local_apply`
    /// and `local_owners` are kept only when the file and every folder from
    /// `top` to it pass `trust` (root, no group or other write bit, no
    /// link). Otherwise they are dropped, with a warning when they were
    /// set. A missing file is the default.
    pub fn load_trusted(
        path: &Path,
        top: &Path,
        trust: &Trust,
    ) -> Result<(Self, Option<String>), DropletError> {
        let text = path.to_str().ok_or_else(|| {
            DropletError::RepoRefused(format!("{} is not valid UTF-8", path.display()))
        })?;
        let config = Self::load_from(text)?;
        if !config.local_apply && config.local_owners.is_empty() {
            return Ok((config, None));
        }
        match check_config_trust(path, top, trust) {
            Ok(()) => Ok((config, None)),
            Err(why) => Ok((
                config.untrusted(),
                Some(format!(
                    "{}: local_apply and local_owners ignored ({why})",
                    path.display()
                )),
            )),
        }
    }

    /// For the real install: `/etc/hyprnux/droplets/repos.yaml` checked
    /// from `/` with root alone. `None` unless `local_apply` is set there
    /// with at least one folder; a file that cannot be read gives `None`
    /// and a warning, never an error (the default install never read it).
    pub fn for_real_install() -> (Option<LocalApply>, Option<String>) {
        match Self::load_trusted(Path::new(CONFIG_FILE), Path::new("/"), &Trust::root_only()) {
            Ok((config, warning)) => {
                let refused: Vec<String> = config
                    .local_dirs
                    .iter()
                    .filter_map(|dir| match check_local_dir_source(dir) {
                        Err(DropletError::RepoRefused(why)) => Some(why),
                        _ => None,
                    })
                    .collect();
                let warning = warning.into_iter().chain(refused).collect::<Vec<_>>();
                let warning = (!warning.is_empty()).then(|| warning.join("; "));
                (config.local_apply_dirs(), warning)
            }
            Err(e) => (
                None,
                Some(format!(
                    "{CONFIG_FILE} not read ({e}): local droplets are not applied"
                )),
            ),
        }
    }

    /// The folders the commands that apply read, when `local_apply` is set.
    /// A refused folder ([`check_local_dir_source`]) is set aside and
    /// the others are kept; no folder left gives `None`.
    pub fn local_apply_dirs(&self) -> Option<LocalApply> {
        let dirs: Vec<PathBuf> = self
            .local_dirs
            .iter()
            .filter(|dir| check_local_dir_source(dir).is_ok())
            .cloned()
            .collect();
        (self.local_apply && !dirs.is_empty()).then(|| LocalApply {
            dirs,
            owners: self.local_owners.clone(),
        })
    }

    /// The same config without the keys of `local_apply` and `local_owners`.
    pub fn untrusted(mut self) -> Self {
        self.local_apply = false;
        self.local_owners.clear();
        self
    }

    /// Adds `dir` to `local_dirs`; `apply` sets `local_apply`; `owner`
    /// is accepted in `local_owners`. Never unsets anything. Returns
    /// whether something changed: run twice, the second changes nothing.
    pub fn add_local_dir(&mut self, dir: &Path, apply: bool, owner: Option<u32>) -> bool {
        let mut changed = false;
        if !self.local_dirs.iter().any(|d| d == dir) {
            self.local_dirs.push(dir.to_path_buf());
            changed = true;
        }
        if apply && !self.local_apply {
            self.local_apply = true;
            changed = true;
        }
        if let Some(uid) = owner.filter(|uid| *uid != 0) {
            if !self.local_owners.contains(&uid) {
                self.local_owners.push(uid);
                changed = true;
            }
        }
        changed
    }

    /// Removes `dir` from `local_dirs`. A uid of `local_owners` that owns
    /// none of the folders left goes too (`owner_of` gives a folder's
    /// owner, `None` when it cannot be read: it then asks for no uid). The
    /// last folder gone, `local_apply` goes. Returns whether something
    /// changed.
    pub fn remove_local_dir(
        &mut self,
        dir: &Path,
        owner_of: impl Fn(&Path) -> Option<u32>,
    ) -> bool {
        let before = self.local_dirs.len();
        self.local_dirs.retain(|d| d != dir);
        let mut changed = self.local_dirs.len() != before;
        let asked: Vec<u32> = self.local_dirs.iter().filter_map(|d| owner_of(d)).collect();
        let owners = self.local_owners.len();
        self.local_owners.retain(|uid| asked.contains(uid));
        changed |= self.local_owners.len() != owners;
        if self.local_dirs.is_empty() && self.local_apply {
            self.local_apply = false;
            changed = true;
        }
        changed
    }

    pub fn load_from(path: &str) -> Result<Self, DropletError> {
        let path = Path::new(path);

        let Some(content) = read_config_file(path)? else {
            return Ok(Self::default());
        };
        let config: RepoConfig =
            serde_yaml::from_slice(&content).map_err(|e| DropletError::YamlParse {
                path: path.to_path_buf(),
                source: e,
            })?;
        for dir in &config.local_dirs {
            check_local_dir(dir)?;
        }

        Ok(config)
    }

    pub fn save(&self) -> Result<(), DropletError> {
        self.save_to(CONFIG_FILE)
    }

    pub fn save_to(&self, path: &str) -> Result<(), DropletError> {
        let path = Path::new(path);

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let yaml = serde_yaml::to_string(self).map_err(|e| DropletError::YamlParse {
            path: path.to_path_buf(),
            source: e,
        })?;

        // A new file 0644 beside it, then renamed over it: never half
        // written, never writable by group or others.
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let next = path.with_file_name(format!(".{name}.new-{}", std::process::id()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&next)?;
        file.write_all(yaml.as_bytes())?;
        file.sync_all()?;
        fs::rename(&next, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use tempfile::TempDir;

    // No repository by default, and none written.
    #[test]
    fn test_default_config() {
        let config = RepoConfig::default();
        assert!(!config.has_legacy_repos());
        let yaml = serde_yaml::to_string(&config).unwrap();
        assert!(!yaml.contains("repos"), "{yaml}");
    }

    #[test]
    fn test_save_and_load() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("repos.yaml");
        let config_path_str = config_path.to_str().unwrap();

        let config = RepoConfig::default();
        config.save_to(config_path_str).unwrap();

        let loaded = RepoConfig::load_from(config_path_str).unwrap();
        assert!(!loaded.has_legacy_repos());
        assert!(loaded.local_dirs.is_empty());
    }

    // No local folder unless the administrator lists one; a
    // saved config without one writes no `local_dirs` key.
    #[test]
    fn test_local_dirs_empty_by_default() {
        let config = RepoConfig::default();
        assert!(config.local_dirs.is_empty());
        let yaml = serde_yaml::to_string(&config).unwrap();
        assert!(!yaml.contains("local_dirs"), "{yaml}");
    }

    // An absolute local folder loads; a relative one, or one with
    // `.` or `..`, refuses the whole config.
    #[test]
    fn test_local_dirs_checked_on_load() {
        let temp_dir = crate::test_dirs::scratch("config-local-dirs-");
        let path = temp_dir.path().join("repos.yaml");
        let path_str = path.to_str().unwrap();

        fs::write(&path, "repos: []\nlocal_dirs:\n  - /srv/droplets\n").unwrap();
        let config = RepoConfig::load_from(path_str).unwrap();
        assert_eq!(config.local_dirs, vec![PathBuf::from("/srv/droplets")]);
        assert!(!config.has_legacy_repos());

        for bad in ["droplets", "/srv/../etc", "/srv/./droplets"] {
            fs::write(&path, format!("repos: []\nlocal_dirs:\n  - {bad}\n")).unwrap();
            let error = RepoConfig::load_from(path_str).unwrap_err().to_string();
            assert!(error.contains("local_dirs"), "{bad}: {error}");
        }
    }

    // No apply and no owner by default, none written.
    #[test]
    fn test_local_apply_off_by_default() {
        let config = RepoConfig::default();
        assert!(!config.local_apply && config.local_owners.is_empty());
        assert!(config.local_apply_dirs().is_none());
        let yaml = serde_yaml::to_string(&config).unwrap();
        assert!(!yaml.contains("local_apply") && !yaml.contains("local_owners"));
    }

    // The keys are believed from a file of a trusted owner
    // without a group or other write bit; otherwise dropped with a warning.
    #[test]
    fn test_local_apply_needs_a_trusted_file() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = crate::test_dirs::scratch("config-local-apply-");
        let top = scratch.path();
        fs::set_permissions(top, fs::Permissions::from_mode(0o755)).unwrap();
        let path = top.join("repos.yaml");
        fs::write(
            &path,
            "repos: []\nlocal_dirs: [/srv/d]\nlocal_apply: true\nlocal_owners: [1000]\n",
        )
        .unwrap();
        let mine = Trust {
            owners: vec![fs::metadata(&path).unwrap().uid()],
        };
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let (config, warning) = RepoConfig::load_trusted(&path, top, &mine).unwrap();
        assert!(warning.is_none());
        assert_eq!(
            config.local_apply_dirs(),
            Some(LocalApply {
                dirs: vec![PathBuf::from("/srv/d")],
                owners: vec![1000],
            })
        );

        fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
        let (config, warning) = RepoConfig::load_trusted(&path, top, &mine).unwrap();
        assert!(warning.unwrap().contains("ignored"));
        assert!(config.local_apply_dirs().is_none() && config.local_owners.is_empty());
        assert_eq!(config.local_dirs, vec![PathBuf::from("/srv/d")]);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let (config, warning) =
            RepoConfig::load_trusted(&path, top, &Trust { owners: vec![0] }).unwrap();
        if mine.owners != [0] {
            assert!(warning.is_some() && !config.local_apply);
        }
    }

    // Adding the same folder twice changes nothing the second
    // time, the saved file stays the same; removing the last folder drops
    // apply and owners; removing it again changes nothing.
    #[test]
    fn test_local_dir_add_remove_idempotent() {
        let scratch = crate::test_dirs::scratch("config-local-add-");
        let path = scratch.path().join("repos.yaml");
        let path_str = path.to_str().unwrap();
        let dir = Path::new("/srv/droplets");

        let mut config = RepoConfig::load_from(path_str).unwrap();
        assert!(config.add_local_dir(dir, true, Some(1000)));
        config.save_to(path_str).unwrap();
        let first = fs::read(&path).unwrap();
        let mut again = RepoConfig::load_from(path_str).unwrap();
        assert!(!again.add_local_dir(dir, true, Some(1000)));
        again.save_to(path_str).unwrap();
        assert_eq!(fs::read(&path).unwrap(), first);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o644);
        assert!(again.local_apply && again.local_owners == [1000]);
        // Root is never written in local_owners.
        assert!(!again.add_local_dir(dir, false, Some(0)));

        assert!(again.remove_local_dir(dir, |_| Some(1000)));
        assert!(!again.local_apply && again.local_owners.is_empty());
        assert!(!again.remove_local_dir(dir, |_| Some(1000)));
    }

    // A folder holding a `.git` entry is refused, a link included, and a
    // plain folder is accepted; so is a folder below a link to a clone, and
    // a link that points nowhere.
    #[test]
    fn test_local_dir_with_git_entry_refused() {
        let scratch = crate::test_dirs::scratch("config-local-git-");
        let plain = scratch.path().join("plain");
        let cloned = scratch.path().join("cloned");
        let linked = scratch.path().join("linked");
        for dir in [&plain, &cloned, &linked] {
            fs::create_dir(dir).unwrap();
        }
        fs::create_dir(cloned.join(".git")).unwrap();
        std::os::unix::fs::symlink("/nonexistent", linked.join(".git")).unwrap();
        assert!(check_local_dir_source(&plain).is_ok());
        let err = check_local_dir_source(&cloned).unwrap_err();
        assert!(err.to_string().contains("downloaded from the network"));
        assert!(check_local_dir_source(&linked).is_err());

        let to_clone = scratch.path().join("to-clone");
        std::os::unix::fs::symlink(&cloned, &to_clone).unwrap();
        assert!(check_local_dir_source(&to_clone).is_err());

        let dangling = scratch.path().join("dangling");
        std::os::unix::fs::symlink(scratch.path().join("absent"), &dangling).unwrap();
        assert!(check_local_dir_source(&dangling).is_err());
    }

    // The folder of the old clones, and what is below it, is refused whether or
    // not a `.git` entry is there; a sibling sharing its prefix is not.
    #[test]
    fn test_local_dir_in_the_old_clone_folder_refused() {
        let cache = Path::new(LEGACY_CACHE_DIR);
        assert!(check_local_dir_source(cache).is_err());
        let below = cache.join("official").join("droplets");
        let err = check_local_dir_source(&below).unwrap_err();
        assert!(err.to_string().contains(&format!(
            "Folder '{}' is refused: droplets downloaded from the network are never applied.",
            below.display()
        )));
        assert!(check_local_dir_source(Path::new("/var/lib/hyprnux/droplets-x")).is_ok());
    }

    // The install sources set a refused entry aside and keep the others.
    #[test]
    fn test_install_local_dirs_skip_refused_entry() {
        let scratch = crate::test_dirs::scratch("config-local-skip-");
        let cloned = scratch.path().join("cloned");
        fs::create_dir(&cloned).unwrap();
        fs::create_dir(cloned.join(".git")).unwrap();
        let mut config = RepoConfig::default();
        for dir in [cloned.as_path(), Path::new("/srv/droplets")] {
            config.add_local_dir(dir, true, None);
        }
        let local = config.local_apply_dirs().unwrap();
        assert_eq!(local.dirs, vec![PathBuf::from("/srv/droplets")]);
        let mut only_refused = RepoConfig::default();
        only_refused.add_local_dir(&cloned, true, None);
        assert!(only_refused.local_apply_dirs().is_none());
    }

    // A `repos` list left by an older version is read whatever it holds,
    // even an entry the old rules refused or a value that is no list, and
    // is reported by `has_legacy_repos` without being used: `local_dirs`
    // still loads, and the entries survive a save.
    #[test]
    fn test_legacy_repos_are_read_and_ignored() {
        let scratch = crate::test_dirs::scratch("config-legacy-repos-");
        let path = scratch.path().join("repos.yaml");
        let path_str = path.to_str().unwrap();

        let old = "repos:\n  - name: official\n    url: https://example.invalid/d.git\n    \
                   branch: main\n  - name: ../odd\n    url: http://example.invalid/x\n    \
                   branch: -b\ncache_dir: /var/lib/hyprnux/droplets\nlocal_dirs:\n  - /srv/d\n";
        fs::write(&path, old).unwrap();
        let config = RepoConfig::load_from(path_str).unwrap();
        assert!(config.has_legacy_repos());
        assert_eq!(config.local_dirs, vec![PathBuf::from("/srv/d")]);
        config.save_to(path_str).unwrap();
        let again = RepoConfig::load_from(path_str).unwrap();
        assert!(again.has_legacy_repos());
        assert_eq!(again.repos, config.repos);

        for odd in [
            "repos:\n",
            "repos: ~\n",
            "repos: []\n",
            "repos: {}\n",
            "repos: ''\n",
        ] {
            fs::write(&path, odd).unwrap();
            let config = RepoConfig::load_from(path_str).unwrap();
            assert!(!config.has_legacy_repos(), "{odd}");
        }
        for odd in ["repos: nonsense\n", "repos: 3\n", "repos:\n  one: two\n"] {
            fs::write(&path, odd).unwrap();
            let config = RepoConfig::load_from(path_str).unwrap();
            assert!(config.has_legacy_repos(), "{odd}");
        }
    }

    // Removing one folder of two drops the uid only the removed
    // folder asked for, keeps the one a folder left still asks for, and
    // keeps local_apply; the last folder gone, local_apply goes.
    #[test]
    fn test_remove_drops_unused_owner() {
        let (a, b) = (Path::new("/srv/a"), Path::new("/srv/b"));
        let owner = |d: &Path| Some(if d == Path::new("/srv/a") { 1000 } else { 1001 });
        let mut config = RepoConfig::default();
        config.add_local_dir(a, true, Some(1000));
        config.add_local_dir(b, true, Some(1001));
        assert_eq!(config.local_owners, [1000, 1001]);

        assert!(config.remove_local_dir(a, owner));
        assert_eq!(config.local_dirs, vec![b.to_path_buf()]);
        assert_eq!(config.local_owners, [1001]);
        assert!(config.local_apply);
        assert!(!config.remove_local_dir(a, owner));

        // A folder left that cannot be read asks for no uid.
        config.add_local_dir(a, true, Some(1000));
        assert!(config.remove_local_dir(b, |_| None));
        assert!(config.local_owners.is_empty() && config.local_apply);

        assert!(config.remove_local_dir(a, owner));
        assert!(config.local_dirs.is_empty() && !config.local_apply);
    }

    // The config is read the way the engine reads its other bounded files:
    // a link is not followed, a FIFO is refused without waiting for a
    // writer, a folder is not a file, and a file past the bound is not read.
    // A missing file or folder above it is still the default.
    #[test]
    fn test_config_file_is_read_bounded_and_without_links() {
        use std::ffi::CString;

        let scratch = crate::test_dirs::scratch("config-bounded-");
        let dir = scratch.path();
        let refused = |name: &str| {
            let path = dir.join(name);
            RepoConfig::load_from(path.to_str().unwrap())
                .unwrap_err()
                .to_string()
        };

        let real = dir.join("real.yaml");
        fs::write(&real, "repos: []\n").unwrap();
        std::os::unix::fs::symlink(&real, dir.join("link.yaml")).unwrap();
        assert!(refused("link.yaml").contains("symbolic link"));
        assert!(!RepoConfig::load_from(real.to_str().unwrap())
            .unwrap()
            .has_legacy_repos());

        let fifo = CString::new(dir.join("fifo.yaml").as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` is a valid NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(refused("fifo.yaml").contains("not a regular file"));

        fs::create_dir(dir.join("folder.yaml")).unwrap();
        assert!(refused("folder.yaml").contains("not a regular file"));

        let big = vec![b'#'; MAX_CONFIG_FILE_BYTES as usize + 1];
        fs::write(dir.join("big.yaml"), big).unwrap();
        assert!(refused("big.yaml").contains("larger than"));
        let mut limit = b"repos: []\n".to_vec();
        limit.resize(MAX_CONFIG_FILE_BYTES as usize, b'#');
        fs::write(dir.join("limit.yaml"), limit).unwrap();
        let at_limit = dir.join("limit.yaml");
        assert!(RepoConfig::load_from(at_limit.to_str().unwrap()).is_ok());

        // Aliases must not get around the cap: a few kilobytes that expand
        // past twice the cap are refused like a file past the cap.
        let rows = vec!["x"; 2000].join(", ");
        let refs = vec!["*rows"; 100].join(", ");
        let bomb = format!("rows: &rows [{rows}]\ncopies: [{refs}]\nrepos: []\n");
        assert!((bomb.len() as u64) < MAX_CONFIG_FILE_BYTES);
        fs::write(dir.join("bomb.yaml"), bomb).unwrap();
        assert!(refused("bomb.yaml").contains("larger than"));

        for missing in ["absent.yaml", "real.yaml/below.yaml"] {
            let path = dir.join(missing);
            let config = RepoConfig::load_from(path.to_str().unwrap()).unwrap();
            assert!(!config.has_legacy_repos());
        }
    }
}

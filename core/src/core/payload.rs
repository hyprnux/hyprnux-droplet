//! The one payload reader: the `file:` of a patch and
//! the `source` of `files:` are read here, and nowhere else, for the real
//! install.
//!
//! A payload is opened from the folder its `droplet.yaml` was read from,
//! still open since discovery: never by a path string reopened, so the
//! payload and the yaml come from one folder. Every folder on the way is
//! opened from the one before without following a link, and checked on its
//! own descriptor: owner trusted, no group or other write bit. The file is
//! first held without being opened (`O_PATH`) and checked: regular, one
//! hard link, owner trusted, no group or other write bit, 64 KiB at most.
//! Only then is it opened, with [`PAYLOAD_OPEN_FLAGS`], checked to be the
//! same file, and read once, up to the bound. The same buffer is hashed and
//! handed on to be written.
//!
//! Only the system source keeps its folders open: a droplet of a git
//! cache or of `--droplets-dir` has no [`PayloadAccess`], so its payloads
//! can never be read.
//!
//! A droplet of the verified catalogue has no folder: its access reads the
//! objects of the store by the digests its manifest lists. Nothing is handed
//! out that the manifest does not list, nor with another size or another
//! sha256 than the one it lists; a file that fails is an error of that
//! droplet only, never of its neighbours.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{File, Metadata, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::Arc;

use hyprnux_settings_attest::Digest as ObjectDigest;
use sha2::{Digest, Sha256};

use super::discovery::{
    at_os, is_link, open_dir, read_yaml, Trust, DROPLET_FILE_NAME, MAX_DROPLET_FILE_BYTES,
};
use super::types::{DropletName, RelPath};
use crate::catalog::index::Manifest;
use crate::catalog::store::Store;
use crate::error::DropletError;

/// Largest payload, in bytes.
pub const MAX_PAYLOAD_BYTES: u64 = 64 * 1024;
/// Flags of the one open that reads a payload: never through a link,
/// never waiting on a FIFO, never inherited by a program.
pub const PAYLOAD_OPEN_FLAGS: libc::c_int = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
/// Flags of the hold that checks a payload before it is opened: names the
/// file without opening it, so no driver and no FIFO is reached.
const HOLD_FLAGS: libc::c_int = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;

/// The bytes of one payload and their sha256, lower-case hex: the same
/// buffer is hashed and written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    pub bytes: Vec<u8>,
    pub sha256: String,
}

/// Where the payloads of a droplet are read from.
#[derive(Debug, Clone)]
enum Backing {
    /// The open folder of a system or local droplet, and the owners it
    /// trusts.
    Folder { folder: Arc<File>, trust: Trust },
    /// The objects of the store, by the digests of a verified manifest.
    Store(StoreFiles),
}

/// What a verified manifest lets be read from the store.
#[derive(Debug, Clone)]
struct StoreFiles {
    store: Store,
    /// The open root of the store, checked when it was opened.
    root: Arc<File>,
    /// The digest of the manifest: the pin a record of the state keeps.
    manifest: ObjectDigest,
    /// Each file the manifest lists, by path, with its size and digest.
    files: Arc<BTreeMap<String, (u64, ObjectDigest)>>,
}

impl StoreFiles {
    /// The bytes of the file `path` of the manifest: it must be listed, at
    /// most `cap` bytes long, and the object must have the size and the
    /// sha256 the manifest lists. Every refusal says which part failed.
    fn object(&self, path: &str, cap: u64) -> Result<Vec<u8>, String> {
        let (size, digest) = self
            .files
            .get(path)
            .ok_or_else(|| format!("{path} is not listed in the manifest: refused"))?;
        if *size > cap {
            return Err(format!("{path} is larger than {cap} bytes: refused"));
        }
        let bytes = self
            .store
            .read_object(&self.root, digest, *size)
            .map_err(|e| format!("{path} cannot be read from the store: {e}"))?
            .ok_or_else(|| format!("{path} is not in the store: refused"))?;
        if bytes.len() as u64 != *size {
            return Err(format!(
                "{path} is not the {size} bytes the manifest lists: refused"
            ));
        }
        if ObjectDigest::of(&bytes) != *digest {
            return Err(format!(
                "{path} is not the file the manifest lists: refused"
            ));
        }
        Ok(bytes)
    }
}

/// How the payloads of one droplet are read: from the open folder of a
/// system droplet, with the owners it trusts, or from the objects of the
/// store a verified manifest lists. Either way, the sha256 of the
/// `droplet.yaml` the droplet was planned from.
#[derive(Debug, Clone)]
pub struct PayloadAccess {
    backing: Backing,
    yaml_sha256: String,
    droplet: DropletName,
}

impl PayloadAccess {
    pub(crate) fn new(
        folder: File,
        trust: Trust,
        yaml_sha256: String,
        droplet: DropletName,
    ) -> Self {
        Self {
            backing: Backing::Folder {
                folder: Arc::new(folder),
                trust,
            },
            yaml_sha256,
            droplet,
        }
    }

    /// The access to a droplet of the catalogue: its payloads are the files
    /// `manifest` lists, read from the objects of `store` by their digests.
    /// `root` is the open root of the store and `digest` the sha256 of the
    /// manifest bytes, which the caller checked. A manifest that does not
    /// list a `droplet.yaml` is refused.
    pub(crate) fn from_store(
        store: &Store,
        root: &Arc<File>,
        manifest: &Manifest,
        digest: &ObjectDigest,
    ) -> Result<Self, DropletError> {
        let mut files: BTreeMap<String, (u64, ObjectDigest)> = BTreeMap::new();
        for file in &manifest.files {
            let path = file.path.as_str().to_string();
            files.insert(path, (file.size, file.sha256.clone()));
        }
        let Some((_, yaml)) = files.get(DROPLET_FILE_NAME) else {
            return Err(DropletError::PayloadRefused {
                path: format!("droplet.yaml of droplet '{}'", manifest.name),
                reason: "the manifest does not list it".to_string(),
            });
        };
        let yaml_sha256 = yaml.as_str().to_string();
        Ok(Self {
            backing: Backing::Store(StoreFiles {
                store: store.clone(),
                root: Arc::clone(root),
                manifest: digest.clone(),
                files: Arc::new(files),
            }),
            yaml_sha256,
            droplet: manifest.name.clone(),
        })
    }

    /// The sha256 of the `droplet.yaml` the droplet was planned from.
    pub fn yaml_sha256(&self) -> &str {
        &self.yaml_sha256
    }

    /// The sha256 of the catalogue manifest the payloads are read through:
    /// the pin that the state records for a droplet applied from the
    /// catalogue. `None` for a droplet read from a folder.
    pub fn manifest_sha256(&self) -> Option<&str> {
        match &self.backing {
            Backing::Folder { .. } => None,
            Backing::Store(files) => Some(files.manifest.as_str()),
        }
    }

    /// Reads `droplet.yaml` again from the same folder and checks it is
    /// still the one planned: changed, missing or refused → error.
    pub fn check_yaml(&self) -> Result<(), DropletError> {
        self.yaml_bytes().map(drop)
    }

    /// Reads every file the manifest of a catalogue droplet lists, once, and
    /// checks its size and sha256: the first one that fails is the error.
    /// For a droplet read from a folder there is no manifest to check
    /// against, and the payloads are checked as they are read: it is `Ok`.
    pub fn check_listed_files(&self) -> Result<(), DropletError> {
        let Backing::Store(files) = &self.backing else {
            return Ok(());
        };
        for path in files.files.keys() {
            let cap = if path == DROPLET_FILE_NAME {
                MAX_DROPLET_FILE_BYTES
            } else {
                MAX_PAYLOAD_BYTES
            };
            if let Err(reason) = files.object(path, cap) {
                return Err(DropletError::PayloadRefused {
                    path: format!("{path} of droplet '{}'", self.droplet),
                    reason,
                });
            }
        }
        Ok(())
    }

    /// Reads `droplet.yaml` again from the same folder and hands its bytes
    /// on, once they are checked to be the ones planned: changed, missing
    /// or refused → error. The publication tool takes the bytes of its
    /// manifest from here, so that what it hashes is what discovery read.
    /// For a droplet of the catalogue, the bytes come from the store and
    /// must be the file the manifest lists.
    pub fn yaml_bytes(&self) -> Result<Vec<u8>, DropletError> {
        let refuse = |reason: String| DropletError::PayloadRefused {
            path: format!("droplet.yaml of droplet '{}'", self.droplet),
            reason,
        };
        let bytes = match &self.backing {
            Backing::Folder { folder, trust } => {
                read_yaml(folder, trust).map_err(|kind| refuse(kind.to_string()))?
            }
            Backing::Store(files) => files
                .object(DROPLET_FILE_NAME, MAX_DROPLET_FILE_BYTES)
                .map_err(refuse)?,
        };
        if hex::encode(Sha256::digest(&bytes)) != self.yaml_sha256 {
            return Err(refuse(
                "it changed since the plan: nothing is installed".to_string(),
            ));
        }
        Ok(bytes)
    }

    /// Reads the payload `rel` of the droplet, by the rules of this module.
    /// Every refusal names the part refused and why.
    pub fn read(&self, rel: &RelPath) -> Result<Payload, DropletError> {
        let refuse = |reason: String| DropletError::PayloadRefused {
            path: format!("{rel} of droplet '{}'", self.droplet),
            reason,
        };
        let (folder, trust) = match &self.backing {
            Backing::Folder { folder, trust } => (folder, trust),
            Backing::Store(files) => {
                let bytes = files
                    .object(rel.as_str(), MAX_PAYLOAD_BYTES)
                    .map_err(refuse)?;
                let sha256 = hex::encode(Sha256::digest(&bytes));
                return Ok(Payload { bytes, sha256 });
            }
        };
        let (folders, name): (Vec<&str>, &str) = match rel.as_str().rsplit_once('/') {
            Some((folders, name)) => (folders.split('/').collect(), name),
            None => (Vec::new(), rel.as_str()),
        };

        let mut dir = folder
            .try_clone()
            .map_err(|e| refuse(format!("the droplet folder cannot be used: {e}")))?;
        let mut walked = String::new();
        for part in folders {
            walked.push_str(part);
            let held = at_os(&dir, OsStr::new(part));
            let next = open_dir(&held).map_err(|e| {
                refuse(match e.raw_os_error() {
                    Some(libc::ELOOP) => format!("folder {walked} is a link: refused"),
                    Some(libc::ENOTDIR) if is_link(&held) => {
                        format!("folder {walked} is a link: refused")
                    }
                    Some(libc::ENOTDIR) => format!("{walked} is not a folder: refused"),
                    _ => format!("folder {walked} cannot be opened: {e}"),
                })
            })?;
            let meta = next
                .metadata()
                .map_err(|e| refuse(format!("folder {walked} cannot be checked: {e}")))?;
            check_owner(trust, &meta, &format!("folder {walked}")).map_err(refuse)?;
            dir = next;
            walked.push('/');
        }
        walked.push_str(name);

        let target = at_os(&dir, OsStr::new(name));
        let held = OpenOptions::new()
            .read(true)
            .custom_flags(HOLD_FLAGS)
            .open(&target)
            .map_err(|e| refuse(format!("{walked} cannot be opened: {e}")))?;
        let meta = held
            .metadata()
            .map_err(|e| refuse(format!("{walked} cannot be checked: {e}")))?;
        if meta.file_type().is_symlink() {
            return Err(refuse(format!("{walked} is a link: refused")));
        }
        if !meta.is_file() {
            return Err(refuse(format!("{walked} is not a regular file: refused")));
        }
        if meta.nlink() != 1 {
            return Err(refuse(format!(
                "{walked} has more than one hard link: refused"
            )));
        }
        check_owner(trust, &meta, &walked).map_err(refuse)?;
        if meta.len() > MAX_PAYLOAD_BYTES {
            return Err(refuse(format!(
                "{walked} is larger than {MAX_PAYLOAD_BYTES} bytes: refused"
            )));
        }

        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(PAYLOAD_OPEN_FLAGS | libc::O_NOCTTY)
            .open(&target)
            .map_err(|e| refuse(format!("{walked} cannot be opened for reading: {e}")))?;
        let seen = opened
            .metadata()
            .map_err(|e| refuse(format!("{walked} cannot be checked: {e}")))?;
        if !seen.is_file() || (seen.dev(), seen.ino()) != (meta.dev(), meta.ino()) {
            return Err(refuse(format!("{walked} changed while being opened")));
        }
        let mut bytes = Vec::new();
        opened
            .take(MAX_PAYLOAD_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| refuse(format!("{walked} cannot be read: {e}")))?;
        if bytes.len() as u64 > MAX_PAYLOAD_BYTES {
            return Err(refuse(format!(
                "{walked} is larger than {MAX_PAYLOAD_BYTES} bytes: refused"
            )));
        }
        let sha256 = hex::encode(Sha256::digest(&bytes));
        Ok(Payload { bytes, sha256 })
    }
}

/// `meta` passes the owner and mode rules of `trust`; the error names `what`.
fn check_owner(trust: &Trust, meta: &Metadata, what: &str) -> Result<(), String> {
    trust
        .check(meta)
        .map_err(|kind| format!("{what} is {kind}: refused"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::discovery::{discover, DiscoveredDroplet, SourceSpec};
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    use crate::catalog::index::{ManifestFile, MANIFEST_TYPE};

    const YAML: &str = "name: cam\nversion: 1\ndescription: \"test\"\n\
                        selectors:\n  - type: pci\n    vendor: \"8086\"\n";

    fn my_uid() -> u32 {
        // SAFETY: geteuid has no precondition and cannot fail.
        unsafe { libc::geteuid() }
    }

    /// A system source under a scratch folder, trusting the user running
    /// the test, with the droplet `cam` and `files/` (0755) in it.
    fn system_tree() -> (TempDir, std::path::PathBuf) {
        let tmp = crate::test_dirs::scratch("payload-");
        let mut dir = tmp.path().to_path_buf();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        for part in ["usr", "share", "hyprnux", "droplets", "cam", "files"] {
            dir.push(part);
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let cam = dir.parent().unwrap().to_path_buf();
        put(&cam.join("droplet.yaml"), YAML.as_bytes());
        (tmp, cam)
    }

    fn put(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    fn found(tmp: &TempDir, owners: Vec<u32>) -> DiscoveredDroplet {
        let mut discovery = discover(&[SourceSpec::system(tmp.path(), Trust { owners })]);
        assert!(discovery.issues.is_empty(), "{:?}", discovery.issues);
        discovery.droplets.pop().unwrap()
    }

    fn access(tmp: &TempDir) -> PayloadAccess {
        found(tmp, vec![my_uid()]).access.unwrap()
    }

    fn rel(path: &str) -> RelPath {
        RelPath::new(path.to_string()).unwrap()
    }

    fn assert_refused(result: Result<Payload, DropletError>, why: &str) {
        match result {
            Ok(payload) => panic!(
                "expected a refusal ({why}), read {} bytes",
                payload.bytes.len()
            ),
            Err(e) => {
                let text = e.to_string();
                assert!(
                    text.contains("of droplet 'cam'") && text.contains(why),
                    "{text}"
                );
            }
        }
    }

    // The flags of the one open that reads a payload.
    #[test]
    fn test_payload_open_flags() {
        assert_eq!(
            PAYLOAD_OPEN_FLAGS,
            libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC
        );
        assert_eq!(HOLD_FLAGS & libc::O_PATH, libc::O_PATH);
    }

    // A regular payload is read whole; the sha256 is that of the
    // same bytes.
    #[test]
    fn test_payload_read_and_hashed() {
        let (tmp, cam) = system_tree();
        put(&cam.join("files/a.yaml"), b"a: 1\n");
        let payload = access(&tmp).read(&rel("files/a.yaml")).unwrap();
        assert_eq!(payload.bytes, b"a: 1\n");
        assert_eq!(payload.sha256, hex::encode(Sha256::digest(b"a: 1\n")));
    }

    // Exactly 64 KiB is read; one byte more is refused.
    #[test]
    fn test_payload_bound() {
        let (tmp, cam) = system_tree();
        let access = access(&tmp);
        put(
            &cam.join("files/a.yaml"),
            &vec![b'x'; MAX_PAYLOAD_BYTES as usize],
        );
        assert_eq!(
            access.read(&rel("files/a.yaml")).unwrap().bytes.len() as u64,
            MAX_PAYLOAD_BYTES
        );
        put(
            &cam.join("files/a.yaml"),
            &vec![b'x'; MAX_PAYLOAD_BYTES as usize + 1],
        );
        assert_refused(access.read(&rel("files/a.yaml")), "larger than 65536 bytes");
    }

    // A payload that is a link is refused, never followed.
    #[test]
    fn test_payload_link_refused() {
        let (tmp, cam) = system_tree();
        put(&cam.join("real.yaml"), b"a: 1\n");
        symlink(cam.join("real.yaml"), cam.join("files/a.yaml")).unwrap();
        assert_refused(access(&tmp).read(&rel("files/a.yaml")), "is a link");
    }

    // A folder on the way that is a link is refused too.
    #[test]
    fn test_folder_link_refused() {
        let (tmp, cam) = system_tree();
        fs::create_dir(cam.join("files/real")).unwrap();
        put(&cam.join("files/real/a.yaml"), b"a: 1\n");
        symlink("real", cam.join("files/other")).unwrap();
        assert_refused(
            access(&tmp).read(&rel("files/other/a.yaml")),
            "folder files/other is a link",
        );
    }

    // A FIFO without a writer is refused at once, never waited on.
    #[test]
    fn test_fifo_refused_without_waiting() {
        let (tmp, cam) = system_tree();
        let path = CString::new(cam.join("files/a.yaml").as_os_str().as_bytes()).unwrap();
        // SAFETY: path is NUL-terminated and only read by mkfifo.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o644) }, 0);
        assert_refused(
            access(&tmp).read(&rel("files/a.yaml")),
            "not a regular file",
        );
    }

    // A payload with two hard links is refused.
    #[test]
    fn test_two_hard_links_refused() {
        let (tmp, cam) = system_tree();
        put(&cam.join("files/a.yaml"), b"a: 1\n");
        fs::hard_link(cam.join("files/a.yaml"), cam.join("files/b.yaml")).unwrap();
        assert_refused(
            access(&tmp).read(&rel("files/a.yaml")),
            "more than one hard link",
        );
    }

    // A payload writable by the group is refused.
    #[test]
    fn test_group_writable_payload_refused() {
        let (tmp, cam) = system_tree();
        put(&cam.join("files/a.yaml"), b"a: 1\n");
        fs::set_permissions(cam.join("files/a.yaml"), fs::Permissions::from_mode(0o664)).unwrap();
        assert_refused(
            access(&tmp).read(&rel("files/a.yaml")),
            "files/a.yaml is writable by group or others (mode 0664)",
        );
    }

    // `files/` writable by the group is refused, before the file.
    #[test]
    fn test_group_writable_folder_refused() {
        let (tmp, cam) = system_tree();
        put(&cam.join("files/a.yaml"), b"a: 1\n");
        fs::set_permissions(cam.join("files"), fs::Permissions::from_mode(0o775)).unwrap();
        assert_refused(
            access(&tmp).read(&rel("files/a.yaml")),
            "folder files is writable by group or others (mode 0775)",
        );
    }

    // A payload of an owner the source does not trust is refused. The
    // tests cannot make a file of another owner, so the trust is taken
    // away from the user running them after discovery.
    #[test]
    fn test_untrusted_owner_refused() {
        let (tmp, cam) = system_tree();
        put(&cam.join("a.yaml"), b"a: 1\n");
        let mut access = access(&tmp);
        if let Backing::Folder { trust, .. } = &mut access.backing {
            *trust = Trust {
                owners: vec![my_uid().wrapping_add(1)],
            };
        }
        assert_refused(
            access.read(&rel("a.yaml")),
            &format!("a.yaml is owned by uid {}", my_uid()),
        );
    }

    // Reader side: the yaml read again from the same folder must be
    // the one planned; replaced, it is refused.
    #[test]
    fn test_yaml_checked_again_from_the_same_folder() {
        let (tmp, cam) = system_tree();
        let access = access(&tmp);
        access.check_yaml().unwrap();
        put(
            &cam.join("droplet.yaml"),
            format!("{YAML}# changed\n").as_bytes(),
        );
        let error = access.check_yaml().unwrap_err().to_string();
        assert!(error.contains("changed since the plan"), "{error}");
    }

    // The folder is the one discovery read, never a path reopened:
    // moving the droplet folder away does not change what is read.
    #[test]
    fn test_payload_read_from_the_folder_discovery_opened() {
        let (tmp, cam) = system_tree();
        put(&cam.join("files/a.yaml"), b"first\n");
        let access = access(&tmp);
        let moved = cam.with_file_name("moved");
        fs::rename(&cam, &moved).unwrap();
        fs::create_dir(&cam).unwrap();
        fs::create_dir(cam.join("files")).unwrap();
        put(&cam.join("files/a.yaml"), b"second\n");
        assert_eq!(access.read(&rel("files/a.yaml")).unwrap().bytes, b"first\n");
    }

    /// The digest a test gives the manifest: the pin of its droplet.
    fn pin() -> ObjectDigest {
        ObjectDigest::of(b"the manifest")
    }

    /// A store under a scratch folder that holds the objects of `files`, and
    /// the access a manifest listing them gives. The droplet is `cam`, and
    /// its `droplet.yaml` is always listed. The folder of the objects comes
    /// back with it, for a test that changes one.
    fn store_tree(files: &[(&str, &str)]) -> (TempDir, PathBuf, PayloadAccess) {
        let tmp = crate::test_dirs::scratch("payload-store-");
        let store = Store::new(tmp.path().join("store"), my_uid());
        let root = Arc::new(store.ensure().unwrap());
        let objects = tmp.path().join("store/objects");
        fs::create_dir(&objects).unwrap();
        fs::set_permissions(&objects, fs::Permissions::from_mode(0o755)).unwrap();
        let mut all = vec![(DROPLET_FILE_NAME, YAML)];
        all.extend_from_slice(files);
        let mut listed = Vec::new();
        for (path, text) in all {
            let bytes = text.as_bytes();
            let sha256 = ObjectDigest::of(bytes);
            put(&objects.join(sha256.as_str()), bytes);
            listed.push(ManifestFile {
                path: rel(path),
                size: bytes.len() as u64,
                sha256,
            });
        }
        let manifest = Manifest {
            kind: MANIFEST_TYPE.to_string(),
            name: DropletName::new("cam".to_string()).unwrap(),
            version: 1,
            files: listed,
        };
        let access = PayloadAccess::from_store(&store, &root, &manifest, &pin()).unwrap();
        (tmp, objects, access)
    }

    /// The object file that holds `bytes`, as a store names it.
    fn object_of(objects: &Path, bytes: &[u8]) -> PathBuf {
        objects.join(ObjectDigest::of(bytes).as_str())
    }

    // A catalogue droplet reads its payloads from the store, by the digests
    // of its manifest, and carries the pin of that manifest. A droplet read
    // from a folder has no pin and nothing more to check.
    #[test]
    fn test_store_access_reads_the_listed_files_and_carries_the_pin() {
        let (_tmp, _objects, store_access) = store_tree(&[("files/a.yaml", "a: 1\n")]);
        let payload = store_access.read(&rel("files/a.yaml")).unwrap();
        assert_eq!(payload.bytes, b"a: 1\n");
        assert_eq!(payload.sha256, hex::encode(Sha256::digest(b"a: 1\n")));
        assert_eq!(store_access.manifest_sha256(), Some(pin().as_str()));
        let yaml = ObjectDigest::of(YAML.as_bytes());
        assert_eq!(store_access.yaml_sha256(), yaml.as_str());
        assert_eq!(store_access.yaml_bytes().unwrap(), YAML.as_bytes());
        store_access.check_yaml().unwrap();
        store_access.check_listed_files().unwrap();

        let (folder_tmp, _cam) = system_tree();
        let folder = access(&folder_tmp);
        assert_eq!(folder.manifest_sha256(), None);
        folder.check_listed_files().unwrap();
    }

    // Only what the manifest lists can be read: a path it does not list is
    // refused even when an object of that content is in the store.
    #[test]
    fn test_store_access_refuses_a_file_the_manifest_does_not_list() {
        let (_tmp, objects, store_access) = store_tree(&[]);
        put(&object_of(&objects, b"b: 2\n"), b"b: 2\n");
        let read = store_access.read(&rel("files/b.yaml"));
        assert_refused(read, "is not listed in the manifest");
    }

    // An object that is not what the manifest lists is refused, each way it
    // can differ, and says which way: another content of the same size,
    // fewer bytes, more bytes, no object at all.
    #[test]
    fn test_store_access_refuses_an_object_that_differs_from_the_manifest() {
        let (_tmp, objects, store_access) = store_tree(&[("files/a.yaml", "a: 1\n")]);
        let object = object_of(&objects, b"a: 1\n");
        let read = || store_access.read(&rel("files/a.yaml"));

        put(&object, b"a: 2\n");
        assert_refused(read(), "is not the file the manifest lists");
        put(&object, b"a: 1");
        assert_refused(read(), "is not the 5 bytes the manifest lists");
        put(&object, b"a: 1\n\n");
        assert_refused(read(), "cannot be read from the store");
        fs::remove_file(&object).unwrap();
        assert_refused(read(), "is not in the store");
        put(&object, b"a: 1\n");
        assert_eq!(read().unwrap().bytes, b"a: 1\n");
    }

    // The bound of a payload holds for the store as for a folder: a file the
    // manifest lists above it is refused before its object is read.
    #[test]
    fn test_store_access_keeps_the_payload_bound() {
        let exact = "x".repeat(MAX_PAYLOAD_BYTES as usize);
        let over = "y".repeat(MAX_PAYLOAD_BYTES as usize + 1);
        let (_tmp, _objects, store_access) = store_tree(&[
            ("files/a.yaml", exact.as_str()),
            ("files/b.yaml", over.as_str()),
        ]);
        let read = store_access.read(&rel("files/a.yaml")).unwrap();
        assert_eq!(read.bytes.len() as u64, MAX_PAYLOAD_BYTES);
        let refused = store_access.read(&rel("files/b.yaml"));
        assert_refused(refused, "larger than 65536 bytes");
    }

    // A file that fails is the error of its droplet: the check of the listed
    // files names it, and the yaml of the droplet is checked the same way.
    #[test]
    fn test_store_access_check_names_the_file_that_fails() {
        let (_tmp, objects, store_access) = store_tree(&[("files/a.yaml", "a: 1\n")]);
        store_access.check_listed_files().unwrap();
        put(&object_of(&objects, b"a: 1\n"), b"a: 2\n");
        let error = store_access.check_listed_files().unwrap_err().to_string();
        assert!(
            error.contains("files/a.yaml of droplet 'cam'")
                && error.contains("is not the file the manifest lists"),
            "{error}"
        );
        put(&object_of(&objects, b"a: 1\n"), b"a: 1\n");
        put(&object_of(&objects, YAML.as_bytes()), b"name: other\n");
        let error = store_access.check_yaml().unwrap_err().to_string();
        assert!(error.contains("droplet.yaml of droplet 'cam'"), "{error}");
        assert!(store_access.check_listed_files().is_err());
    }

    // A manifest with no `droplet.yaml` gives no access.
    #[test]
    fn test_store_access_needs_the_yaml_to_be_listed() {
        let tmp = crate::test_dirs::scratch("payload-store-");
        let store = Store::new(tmp.path().join("store"), my_uid());
        let root = Arc::new(store.ensure().unwrap());
        let manifest = Manifest {
            kind: MANIFEST_TYPE.to_string(),
            name: DropletName::new("cam".to_string()).unwrap(),
            version: 1,
            files: Vec::new(),
        };
        let error = PayloadAccess::from_store(&store, &root, &manifest, &pin()).unwrap_err();
        assert!(error.to_string().contains("does not list it"), "{error}");
    }
}

//! `files:` (plan W3, W4, W9, W10; D3 to D6, Q3, Q4, Q7). A droplet owns
//! whole files under a closed allow-list: each one is created only, never
//! over an existing file, in its mode, through [`Writer`]. The folders it
//! needs are created only from the closed list of D6, `0755`, and only
//! those this droplet created are recorded. Removal deletes a file only
//! while it is still exactly what was written, and a folder only while it
//! is empty; anything else is kept and the outcome is partial.
//!
//! The content is a buffer of bytes, never a path: the payload reader
//! (C8a) gives it.

use std::path::Path;

use crate::core::droplet::FileSpec;
use crate::core::types::{CreatableDir, SystemPath};
use crate::engine::atomic_write::{
    DirCreation, DirRemoval, FileProof, FileRemoval, Intent, NoIntent, Writer, STAGING_DIR,
};
use crate::engine::state::{AppliedDir, AppliedFile, Kept};
use crate::error::DropletError;

/// Largest `files:` content, in bytes (D20, the payload bound of Q27).
pub const MAX_FILE_BYTES: usize = 64 * 1024;

/// What placing one `files:` entry created: the file and the folders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacedFile {
    pub file: AppliedFile,
    /// Created by this call, outermost first; folders already there are
    /// never recorded.
    pub dirs: Vec<AppliedDir>,
}

/// What a removal did, path by path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilesRevert {
    pub files: Vec<(String, FileRemoval)>,
    /// Deepest first.
    pub dirs: Vec<(String, DirRemoval)>,
    /// Paths whose removal failed, with the error: kept, and the removal
    /// went on with the next path (review R5).
    pub failed: Vec<(String, String)>,
}

impl FilesRevert {
    /// True when something was kept (a changed file, a folder with other
    /// entries, a failed removal): the droplet is then partial (D5, W10).
    pub fn partial(&self) -> bool {
        !self.failed.is_empty()
            || self
                .files
                .iter()
                .any(|(_, r)| !matches!(r, FileRemoval::Removed | FileRemoval::Missing))
            || self
                .dirs
                .iter()
                .any(|(_, r)| !matches!(r, DirRemoval::Removed | DirRemoval::Missing))
    }
}

/// Creates `spec.target` holding `content`, in `spec.mode` (W3). The
/// staging folder and every folder on the way are checked before anything
/// is created; missing folders of D6 are created (W4). A target already
/// there is refused (D4). If the file cannot be created, the folders this
/// call created are removed again.
pub fn apply_file(
    writer: &Writer,
    spec: &FileSpec,
    content: &[u8],
) -> Result<PlacedFile, DropletError> {
    apply_file_with(writer, spec, content, &mut NoIntent)
}

/// [`apply_file`], telling `intent` each folder before it is created and
/// the staged file before its rename (the journal of a run, C6).
pub fn apply_file_with(
    writer: &Writer,
    spec: &FileSpec,
    content: &[u8],
    intent: &mut dyn Intent,
) -> Result<PlacedFile, DropletError> {
    let target = spec.target.as_str();
    if content.len() > MAX_FILE_BYTES {
        return Err(DropletError::WriteRefused {
            path: target.to_string(),
            reason: format!("the content is larger than {MAX_FILE_BYTES} bytes"),
        });
    }
    writer.check_staging()?;
    let mut created = Vec::new();
    match place(writer, spec, content, &mut created, intent) {
        Ok(proof) => Ok(PlacedFile {
            file: AppliedFile::created(&spec.target, &proof),
            dirs: created.iter().map(AppliedDir::created).collect(),
        }),
        Err(e) => {
            // A folder that cannot be removed stays, empty, `0755` and
            // owned: harmless (W4). The first error is the one returned.
            for dir in created.iter().rev() {
                let _ = writer.remove_dir(dir.as_str());
            }
            Err(e)
        }
    }
}

fn place(
    writer: &Writer,
    spec: &FileSpec,
    content: &[u8],
    created: &mut Vec<CreatableDir>,
    intent: &mut dyn Intent,
) -> Result<FileProof, DropletError> {
    for dir in spec.target.creatable_dirs() {
        if writer.ensure_dir_with(&dir, intent)? == DirCreation::Created {
            created.push(dir);
        }
    }
    writer.create_with(spec.target.as_str(), content, spec.mode, intent)
}

/// Removes the recorded `files` (W9), then the recorded `dirs`, deepest
/// first (W10). Every recorded path is checked again against the
/// allow-list (D3) or D6 before anything is touched: one outside them
/// refuses the whole removal. A file is removed only while it matches its
/// proof, a folder only while it is empty; anything else is kept and noted.
/// A removal that fails is noted with its error, and the next path is
/// still tried (review R5).
pub fn revert_files(
    writer: &Writer,
    files: &[AppliedFile],
    dirs: &[AppliedDir],
) -> Result<FilesRevert, DropletError> {
    let targets = files
        .iter()
        .map(|file| Ok((recorded_target(&file.target)?, file.proof())))
        .collect::<Result<Vec<_>, DropletError>>()?;
    let mut folders = dirs
        .iter()
        .map(|dir| recorded_dir(&dir.path))
        .collect::<Result<Vec<_>, DropletError>>()?;
    folders.sort_by(|a, b| {
        b.depth()
            .cmp(&a.depth())
            .then_with(|| a.as_str().cmp(b.as_str()))
    });
    folders.dedup();

    let mut report = FilesRevert::default();
    for (target, proof) in targets {
        let outcome = match proof {
            Some(proof) => match writer.remove_file(target.as_str(), &proof) {
                Ok(outcome) => outcome,
                Err(e) => {
                    report.failed.push((target.to_string(), e.to_string()));
                    continue;
                }
            },
            None => FileRemoval::Changed(
                "it was recorded without a creation proof (sha256, mode, owner): kept".to_string(),
            ),
        };
        report.files.push((target.to_string(), outcome));
    }
    for dir in folders {
        match writer.remove_dir(dir.as_str()) {
            Ok(outcome) => report.dirs.push((dir.to_string(), outcome)),
            Err(e) => report.failed.push((dir.to_string(), e.to_string())),
        }
    }
    Ok(report)
}

/// The disable of recorded `files` and `dirs` (C9): each removed by
/// [`revert_files`], a file only while it is still exactly the one written
/// (D5), a folder only while it is empty. Returns the records left in
/// place, each with why and what to do; one removed or gone leaves its
/// record. A recorded path outside the allow-list (D3) or D6 refuses the
/// whole removal before anything is touched: every record is then kept.
pub fn revert_recorded(
    writer: &Writer,
    files: &[AppliedFile],
    dirs: &[AppliedDir],
) -> (Vec<Kept<AppliedFile>>, Vec<Kept<AppliedDir>>) {
    let report = match revert_files(writer, files, dirs) {
        Ok(report) => report,
        Err(e) => {
            let reason = format!("{e}, so no disable lifts it as it stands");
            return (all_kept(files, &reason), all_kept(dirs, &reason));
        }
    };
    let failed = |path: &str| {
        report
            .failed
            .iter()
            .find(|(p, _)| p == path)
            .map(|(_, e)| format!("its removal failed ({e}): run disable again once that is fixed"))
            .unwrap_or_else(|| "it was not removed: run disable again".to_string())
    };
    let files = files
        .iter()
        .filter_map(|file| {
            let path = file.target.to_string_lossy();
            let outcome = report
                .files
                .iter()
                .find(|(p, _)| *p == path)
                .map(|(_, o)| o);
            let reason = match outcome {
                Some(FileRemoval::Removed | FileRemoval::Missing) => return None,
                Some(FileRemoval::Changed(why)) => format!(
                    "{why}: it changed since the install, so it is kept; remove it by hand if \
                     it is not wanted, then run disable again"
                ),
                Some(FileRemoval::Replaced) => {
                    "it was swapped during the removal and put back: run disable again".to_string()
                }
                Some(FileRemoval::LeftInStaging(name)) => format!(
                    "it was swapped during the removal; the moved file is left in {STAGING_DIR} \
                     as {name}"
                ),
                None => failed(&path),
            };
            Some(Kept {
                record: file.clone(),
                reason,
            })
        })
        .collect();
    let dirs = dirs
        .iter()
        .filter_map(|dir| {
            let path = dir.path.to_string_lossy();
            let outcome = report.dirs.iter().find(|(p, _)| *p == path).map(|(_, o)| o);
            let reason = match outcome {
                Some(DirRemoval::Removed | DirRemoval::Missing) => return None,
                Some(DirRemoval::NotEmpty) => {
                    "something else lives in it: run disable again once it is empty".to_string()
                }
                Some(DirRemoval::Changed(why)) => format!("{why}: kept"),
                None => failed(&path),
            };
            Some(Kept {
                record: dir.clone(),
                reason,
            })
        })
        .collect();
    (files, dirs)
}

/// Every record kept, for the same `reason`.
fn all_kept<T: Clone>(records: &[T], reason: &str) -> Vec<Kept<T>> {
    records
        .iter()
        .map(|record| Kept {
            record: record.clone(),
            reason: reason.to_string(),
        })
        .collect()
}

fn recorded_target(path: &Path) -> Result<SystemPath, DropletError> {
    let text = path
        .to_str()
        .ok_or_else(|| DropletError::InvalidSystemPath(path.display().to_string()))?;
    SystemPath::new(text.to_string())
}

fn recorded_dir(path: &Path) -> Result<CreatableDir, DropletError> {
    let text = path
        .to_str()
        .ok_or_else(|| DropletError::InvalidCreatableDir(path.display().to_string()))?;
    CreatableDir::new(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::{FileMode, RelPath};
    use crate::engine::atomic_write::{OwnerPolicy, STAGING_DIR};
    use sha2::{Digest, Sha256};
    use std::cell::RefCell;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use tempfile::TempDir;
    use walkdir::WalkDir;

    const SIMPLE: &str = "/etc/libcamera/ipa/simple/x.yaml";
    const WP: &str = "/etc/wireplumber/wireplumber.conf.d/50-camera.conf";
    const BODY: &[u8] = b"version: 1\n";

    /// A test root with the folders every system has (`/etc` and the
    /// engine's own), all `0755`, owned by the user running the tests,
    /// who is the owner of the policy.
    struct Bench {
        _tmp: TempDir,
        root: PathBuf,
        uid: u32,
    }

    impl Bench {
        fn new() -> Self {
            Self::with_dirs(&[])
        }

        fn with_dirs(more: &[&str]) -> Self {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path().to_path_buf();
            let base = ["etc", "etc/hyprnux", "etc/hyprnux/droplets"];
            for dir in base.iter().chain(more) {
                fs::create_dir(root.join(dir)).unwrap();
                fs::set_permissions(root.join(dir), Permissions::from_mode(0o755)).unwrap();
            }
            // The engine's staging folder, as W1 leaves it after a first
            // run: it is never removed, so the trees compare without it
            // changing.
            let staging = root.join(STAGING_DIR.trim_start_matches('/'));
            fs::create_dir(&staging).unwrap();
            fs::set_permissions(&staging, Permissions::from_mode(0o700)).unwrap();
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

        fn names(&self, dir: &str) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(self.path(dir))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        /// Path, kind, mode, owner, links and content (sha256 or link
        /// target) of every entry under the root, links never followed.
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
                        format!("file {}", sha(&fs::read(e.path()).unwrap()))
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

        fn mkdir(&self, dir: &str, mode: u32) {
            fs::create_dir(self.path(dir)).unwrap();
            fs::set_permissions(self.path(dir), Permissions::from_mode(mode)).unwrap();
        }
    }

    fn sha(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn spec(target: &str, mode: &str) -> FileSpec {
        FileSpec {
            source: RelPath::new("files/x".to_string()).unwrap(),
            target: SystemPath::new(target.to_string()).unwrap(),
            mode: FileMode::new(mode.to_string()).unwrap(),
        }
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    fn assert_refused(result: Result<impl std::fmt::Debug, DropletError>, what: &str) {
        match result {
            Err(DropletError::WriteRefused { .. }) => {}
            other => panic!("{what}: expected WriteRefused, got {other:?}"),
        }
    }

    // T22 (load part, Q7): a relative target, `..`, a target outside the
    // allow-list or a sub-folder `.`, `..`, empty or two deep never loads.
    #[test]
    fn test_t22_bad_targets_never_load() {
        for target in [
            "etc/libcamera/ipa/x.yaml",
            "/etc/libcamera/ipa/../x.yaml",
            "/etc/libcamera/ipa/./x.yaml",
            "/etc/libcamera/ipa//x.yaml",
            "/etc/libcamera/ipa/a/b/x.yaml",
            "/etc/libcamera/x.yaml",
            "/etc/hyprnux/droplets/x.yaml",
            "/etc/udev/rules.d/x.rules",
            "/etc/wireplumber/wireplumber.conf.d/../x.conf",
        ] {
            let yaml = format!("source: files/x.yaml\ntarget: {target}\n");
            assert!(
                serde_yaml::from_str::<FileSpec>(&yaml).is_err(),
                "{target} loaded"
            );
        }
    }

    // T19 (files:): created in its mode, sha256 recorded, and nothing in
    // the target folder until the one rename.
    #[test]
    fn test_t19_file_created_in_its_mode_hashed_nothing_in_target_folder_before_rename() {
        let b = Bench::new();
        let mut w = b.writer();
        let seen = Rc::new(RefCell::new(None));
        let (seen_in, dir) = (Rc::clone(&seen), b.path("/etc/libcamera/ipa/simple"));
        w.hooks.before_rename = Some(Box::new(move || {
            let names: Vec<String> = fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            *seen_in.borrow_mut() = Some(names);
        }));
        let placed = apply_file(&w, &spec(SIMPLE, "0644"), BODY).unwrap();

        assert_eq!(seen.borrow().clone(), Some(Vec::<String>::new()));
        assert_eq!(b.names("/etc/libcamera/ipa/simple"), vec!["x.yaml"]);
        assert_eq!(fs::read(b.path(SIMPLE)).unwrap(), BODY);
        assert_eq!(mode_of(&b.path(SIMPLE)), 0o644);
        assert_eq!(placed.file.target, PathBuf::from(SIMPLE));
        assert_eq!(placed.file.sha256, sha(BODY));
        let proof = placed.file.proof().unwrap();
        assert_eq!(proof.mode.as_u32(), 0o644);
        assert_eq!(proof.uid, b.uid);
        assert!(b.names(STAGING_DIR).is_empty());

        for mode in ["0640", "0600"] {
            let b = Bench::new();
            let placed = apply_file(&b.writer(), &spec(WP, mode), BODY).unwrap();
            assert_eq!(mode_of(&b.path(WP)), placed.file.mode.as_u32(), "{mode}");
            assert_eq!(placed.file.mode.to_string(), mode);
        }
    }

    // T20 (D4 variant, Q3): a target already there, of any kind, is
    // refused and the tree stays identical; no backup exists any more, so
    // two targets with one base name never share anything.
    #[test]
    fn test_t20_existing_target_refused_tree_identical() {
        type Setup = fn(&Bench);
        let cases: [(&str, Setup); 4] = [
            ("other content", |b| {
                fs::write(b.path(SIMPLE), "kept: 1\n").unwrap()
            }),
            ("same content", |b| fs::write(b.path(SIMPLE), BODY).unwrap()),
            ("link", |b| {
                fs::write(b.path("/etc/outside.yaml"), "outside: 1\n").unwrap();
                std::os::unix::fs::symlink(b.path("/etc/outside.yaml"), b.path(SIMPLE)).unwrap();
            }),
            ("folder", |b| b.mkdir(SIMPLE, 0o755)),
        ];
        for (what, setup) in cases {
            let b = Bench::with_dirs(&[
                "etc/libcamera",
                "etc/libcamera/ipa",
                "etc/libcamera/ipa/simple",
            ]);
            setup(&b);
            let before = b.tree();
            match apply_file(&b.writer(), &spec(SIMPLE, "0644"), BODY) {
                Err(DropletError::TargetExists(path)) => assert_eq!(path, SIMPLE, "{what}"),
                other => panic!("{what}: expected TargetExists, got {other:?}"),
            }
            assert_eq!(b.tree(), before, "{what}: tree changed");
        }

        let (a, other) = ("/etc/libcamera/ipa/a/x.yaml", "/etc/libcamera/ipa/b/x.yaml");
        let b = Bench::new();
        let w = b.writer();
        let first = apply_file(&w, &spec(a, "0644"), b"a: 1\n").unwrap();
        let second = apply_file(&w, &spec(other, "0644"), b"b: 2\n").unwrap();
        let report = revert_files(&w, &[second.file], &second.dirs).unwrap();
        assert!(!report.partial(), "{report:?}");
        assert!(fs::symlink_metadata(b.path(other)).is_err());
        assert_eq!(fs::read(b.path(a)).unwrap(), b"a: 1\n");
        assert_eq!(first.file.proof().unwrap().sha256, sha(b"a: 1\n"));
    }

    // T21 (Q4, D5): a file changed after it was placed is kept, never
    // rewritten, and the outcome is partial.
    #[test]
    fn test_t21_changed_file_kept_and_partial() {
        type Change = fn(&Bench);
        let cases: [(&str, Change); 3] = [
            ("content", |b| {
                fs::write(b.path(SIMPLE), "changed: 1\n").unwrap()
            }),
            ("mode 0640", |b| {
                fs::set_permissions(b.path(SIMPLE), Permissions::from_mode(0o640)).unwrap()
            }),
            ("second hard link", |b| {
                fs::hard_link(b.path(SIMPLE), b.path("/etc/other.yaml")).unwrap()
            }),
        ];
        for (what, change) in cases {
            let b = Bench::new();
            let w = b.writer();
            let placed = apply_file(&w, &spec(SIMPLE, "0644"), BODY).unwrap();
            change(&b);
            let before = b.tree();
            let report = revert_files(&w, &[placed.file], &placed.dirs).unwrap();
            assert!(report.partial(), "{what}: {report:?}");
            match &report.files[..] {
                [(path, FileRemoval::Changed(_))] => assert_eq!(path, SIMPLE),
                other => panic!("{what}: expected one Changed, got {other:?}"),
            }
            assert_eq!(b.tree(), before, "{what}: tree changed");
        }

        let b = Bench::new();
        let w = b.writer();
        let placed = apply_file(&w, &spec(SIMPLE, "0644"), BODY).unwrap();
        let mut unproved = placed.file.clone();
        unproved.sha256 = String::new();
        let before = b.tree();
        let report = revert_files(&w, &[unproved], &[]).unwrap();
        assert!(report.partial());
        assert_eq!(b.tree(), before, "no proof: tree changed");
    }

    // T22 (placing part): a folder on the way that is a link, a file,
    // writable by group or others, or a staging folder in any other state,
    // is refused before anything is written or created.
    #[test]
    fn test_t22_unsafe_folder_on_the_way_refused_before_any_write() {
        type Setup = fn(&Bench);
        let cases: [(&str, &str, Setup); 7] = [
            ("libcamera is a link", SIMPLE, |b| {
                b.mkdir("/etc/real", 0o755);
                std::os::unix::fs::symlink(b.path("/etc/real"), b.path("/etc/libcamera")).unwrap();
            }),
            ("ipa is a link", SIMPLE, |b| {
                b.mkdir("/etc/libcamera", 0o755);
                b.mkdir("/etc/real", 0o755);
                std::os::unix::fs::symlink(b.path("/etc/real"), b.path("/etc/libcamera/ipa"))
                    .unwrap();
            }),
            ("libcamera is 0775", SIMPLE, |b| {
                b.mkdir("/etc/libcamera", 0o775)
            }),
            ("simple is a file", SIMPLE, |b| {
                b.mkdir("/etc/libcamera", 0o755);
                b.mkdir("/etc/libcamera/ipa", 0o755);
                fs::write(b.path("/etc/libcamera/ipa/simple"), b"").unwrap();
            }),
            ("wireplumber is a link", WP, |b| {
                b.mkdir("/etc/real", 0o755);
                std::os::unix::fs::symlink(b.path("/etc/real"), b.path("/etc/wireplumber"))
                    .unwrap();
            }),
            ("etc is 0757", WP, |b| {
                fs::set_permissions(b.path("/etc"), Permissions::from_mode(0o757)).unwrap()
            }),
            ("staging is 0755", SIMPLE, |b| {
                fs::set_permissions(b.path(STAGING_DIR), Permissions::from_mode(0o755)).unwrap()
            }),
        ];
        for (what, target, setup) in cases {
            let b = Bench::new();
            setup(&b);
            let before = b.tree();
            assert_refused(apply_file(&b.writer(), &spec(target, "0644"), BODY), what);
            assert_eq!(b.tree(), before, "{what}: tree changed");
        }
    }

    // T22 (state part): a recorded target or folder outside the allow-list
    // or D6 is refused before anything is removed, the valid ones too.
    #[test]
    fn test_t22_recorded_paths_checked_before_any_removal() {
        let b = Bench::new();
        let w = b.writer();
        let placed = apply_file(&w, &spec(SIMPLE, "0644"), BODY).unwrap();
        let before = b.tree();
        for bad in [
            "etc/libcamera/ipa/simple/x.yaml",
            "/etc/libcamera/ipa/simple/../x.yaml",
            "/etc/hyprnux/droplets/state.yaml",
            "/etc/hyprnux/hyprland.d/40-droplet-t.lua",
        ] {
            let mut forged = placed.file.clone();
            forged.target = PathBuf::from(bad);
            let files = [placed.file.clone(), forged];
            assert!(revert_files(&w, &files, &placed.dirs).is_err(), "{bad}");
            assert_eq!(b.tree(), before, "{bad}: tree changed");
        }
        for bad in [
            "",
            "/",
            "/etc",
            "/etc/hyprnux",
            "/etc/hyprnux/droplets",
            "/etc/libcamera/ipa/simple/x",
            "/etc/libcamera/ipa/..",
            "/etc/libcamera/ipa/.",
            "/etc/libcamera/ipa/",
            "etc/libcamera",
            "/etc/wireplumber/wireplumber.conf.d/a",
        ] {
            let mut dirs = placed.dirs.clone();
            dirs.push(AppliedDir {
                path: PathBuf::from(bad),
            });
            assert!(
                revert_files(&w, std::slice::from_ref(&placed.file), &dirs).is_err(),
                "{bad:?}"
            );
            assert_eq!(b.tree(), before, "{bad:?}: tree changed");
        }
    }

    // T30 (W4, W10, D6): missing folders of D6 are created 0755, recorded
    // outermost first, and removed with the file, deepest first.
    #[test]
    fn test_t30_missing_folders_created_0755_recorded_then_removed() {
        let b = Bench::new();
        let w = b.writer();
        let empty = b.tree();
        let placed = apply_file(&w, &spec(SIMPLE, "0644"), BODY).unwrap();
        let dirs = [
            "/etc/libcamera",
            "/etc/libcamera/ipa",
            "/etc/libcamera/ipa/simple",
        ];
        let recorded: Vec<PathBuf> = placed.dirs.iter().map(|d| d.path.clone()).collect();
        assert_eq!(recorded, dirs.map(PathBuf::from).to_vec());
        for dir in dirs {
            let meta = fs::symlink_metadata(b.path(dir)).unwrap();
            assert!(meta.is_dir(), "{dir}");
            assert_eq!(meta.mode() & 0o7777, 0o755, "{dir}");
            assert_eq!(meta.uid(), b.uid, "{dir}");
        }

        let report = revert_files(&w, &[placed.file], &placed.dirs).unwrap();
        assert!(!report.partial(), "{report:?}");
        let order: Vec<&str> = report.dirs.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            order,
            [
                "/etc/libcamera/ipa/simple",
                "/etc/libcamera/ipa",
                "/etc/libcamera"
            ]
        );
        assert_eq!(b.tree(), empty);
    }

    // T30: a foreign file in a created folder keeps it and every folder
    // above it; each is noted and the outcome is partial.
    #[test]
    fn test_t30_foreign_file_keeps_its_folder_noted() {
        let b = Bench::new();
        let w = b.writer();
        let placed = apply_file(&w, &spec(SIMPLE, "0644"), BODY).unwrap();
        fs::write(b.path("/etc/libcamera/ipa/simple/foreign.yaml"), b"x: 1\n").unwrap();

        let report = revert_files(&w, &[placed.file], &placed.dirs).unwrap();
        assert!(report.partial());
        assert_eq!(
            report.files,
            vec![(SIMPLE.to_string(), FileRemoval::Removed)]
        );
        assert!(report
            .dirs
            .iter()
            .all(|(_, outcome)| *outcome == DirRemoval::NotEmpty));
        assert_eq!(b.names("/etc/libcamera/ipa/simple"), vec!["foreign.yaml"]);
    }

    // W4: a folder already there is used as it is, never recorded and
    // never re-moded; only the missing ones belong to the droplet.
    #[test]
    fn test_w4_existing_folders_used_as_they_are_never_recorded() {
        let b = Bench::with_dirs(&["etc/libcamera"]);
        b.mkdir("/etc/libcamera/ipa", 0o700);
        let placed = apply_file(&b.writer(), &spec(SIMPLE, "0644"), BODY).unwrap();
        let recorded: Vec<PathBuf> = placed.dirs.iter().map(|d| d.path.clone()).collect();
        assert_eq!(recorded, vec![PathBuf::from("/etc/libcamera/ipa/simple")]);
        assert_eq!(mode_of(&b.path("/etc/libcamera/ipa")), 0o700);
    }

    // W4 then a failure before the rename: the folders this call created
    // are removed again, the tree is as before.
    #[test]
    fn test_w4_failure_after_the_folders_removes_them() {
        let b = Bench::new();
        let before = b.tree();
        let mut w = b.writer();
        w.hooks.fail_before_rename = true;
        match apply_file(&w, &spec(SIMPLE, "0644"), BODY) {
            Err(DropletError::WriteFailed { .. }) => {}
            other => panic!("expected WriteFailed, got {other:?}"),
        }
        assert!(b.names(STAGING_DIR).is_empty());
        assert_eq!(b.tree(), before);
    }

    // D20: a content over 64 KiB is refused before anything is written.
    #[test]
    fn test_d20_content_over_64_kib_refused() {
        let b = Bench::new();
        let before = b.tree();
        let big = vec![b'x'; MAX_FILE_BYTES + 1];
        assert_refused(apply_file(&b.writer(), &spec(WP, "0644"), &big), "65 KiB");
        assert_eq!(b.tree(), before);
        let full = vec![b'x'; MAX_FILE_BYTES];
        apply_file(&b.writer(), &spec(WP, "0644"), &full).unwrap();
    }

    // Reverted twice in folders that stay: the second run finds nothing
    // and is not partial. Once a recorded folder is gone, a file recorded
    // in it is refused, never guessed.
    #[test]
    fn test_revert_twice_finds_nothing() {
        let b = Bench::with_dirs(&["etc/wireplumber", "etc/wireplumber/wireplumber.conf.d"]);
        let w = b.writer();
        let placed = apply_file(&w, &spec(WP, "0644"), BODY).unwrap();
        assert!(placed.dirs.is_empty());
        let files = [placed.file.clone()];
        assert!(!revert_files(&w, &files, &[]).unwrap().partial());
        let again = revert_files(&w, &files, &[]).unwrap();
        assert!(!again.partial());
        assert_eq!(again.files, vec![(WP.to_string(), FileRemoval::Missing)]);

        let b = Bench::new();
        let w = b.writer();
        let placed = apply_file(&w, &spec(WP, "0644"), BODY).unwrap();
        let files = [placed.file.clone()];
        assert!(!revert_files(&w, &files, &placed.dirs).unwrap().partial());
        let before = b.tree();
        // C6: with its folders gone, the file is gone too: missing, never
        // a failure (a resume after a cut finds it so).
        let report = revert_files(&w, &files, &placed.dirs).unwrap();
        assert!(!report.partial(), "folder gone: {report:?}");
        assert_eq!(report.files, vec![(WP.to_string(), FileRemoval::Missing)]);
        assert!(report
            .dirs
            .iter()
            .all(|(_, outcome)| *outcome == DirRemoval::Missing));
        assert_eq!(b.tree(), before);
    }

    // Review R5: a removal that fails is noted with its error, and the
    // next path is still removed.
    #[test]
    fn test_r5_failed_removal_noted_next_path_still_removed() {
        let b = Bench::new();
        let w = b.writer();
        let first = apply_file(&w, &spec(WP, "0644"), BODY).unwrap();
        let second = apply_file(&w, &spec(SIMPLE, "0644"), BODY).unwrap();
        fs::set_permissions(
            b.path("/etc/wireplumber/wireplumber.conf.d"),
            Permissions::from_mode(0o775),
        )
        .unwrap();
        let files = [first.file, second.file];

        let report = revert_files(&w, &files, &second.dirs).unwrap();

        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert_eq!(report.failed[0].0, WP);
        assert!(report.failed[0].1.contains("writable by group or others"));
        assert_eq!(
            report.files,
            vec![(SIMPLE.to_string(), FileRemoval::Removed)]
        );
        assert!(report.partial());
        assert!(b.path(WP).exists());
        assert!(!b.path(SIMPLE).exists());
        assert!(!b.path("/etc/libcamera").exists());
    }
}

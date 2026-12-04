//! The patcher (plan W5, D1, D4, D5). It creates one file only: the
//! droplet's own `/etc/hyprnux/hyprland.d/40-droplet-<name>.lua`, `0644`,
//! holding the marked block alone, through [`Writer`]. It never edits an
//! existing file, never creates a folder and keeps no backup. Its removal
//! deletes the file only while it is still exactly what was written.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use crate::core::droplet::{PatchConfig, PatchMode};
use crate::core::types::{DropletName, FileMode, PatchTarget, RelPath};
use crate::engine::atomic_write::{
    at, kind, FileProof, FileRemoval, Intent, Look, NoIntent, Writer,
};
use crate::engine::state::{AppliedDroplet, AppliedPatch, Kept};
use crate::error::DropletError;

/// Largest patch content, in bytes (the payload bound of Q27).
pub const MAX_PATCH_BYTES: usize = 64 * 1024;
/// Text no patch content may hold, in any case: it would open or close a
/// block of its own (security, Q1).
const MARKER: &str = "DROPLET:";

/// What the patcher created: the file and its proof for the removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchResult {
    pub target: PatchTarget,
    pub proof: FileProof,
}

/// Creates `target`, which must be `droplet`'s own patch file, holding
/// `content` between the droplet's markers. `content` is the bytes to
/// write, never a path. A target already there is refused (D4), and so is
/// a folder that is missing or not safe; nothing is written then.
pub fn apply_patch(
    writer: &Writer,
    target: &PatchTarget,
    droplet: &DropletName,
    content: &[u8],
    config: &PatchConfig,
) -> Result<PatchResult, DropletError> {
    apply_patch_with(writer, target, droplet, content, config, &mut NoIntent)
}

/// [`apply_patch`], telling `intent` what is staged before the rename (the
/// journal of a run, C6).
pub fn apply_patch_with(
    writer: &Writer,
    target: &PatchTarget,
    droplet: &DropletName,
    content: &[u8],
    config: &PatchConfig,
    intent: &mut dyn Intent,
) -> Result<PatchResult, DropletError> {
    check_own_target(target, droplet)?;
    if config.mode != PatchMode::Append
        || config.pattern.is_some()
        || config.start.is_some()
        || config.end.is_some()
        || config.comment_style.is_some()
    {
        return Err(refuse(
            target,
            "only the append mode is allowed, with no pattern, start, end or comment_style"
                .to_string(),
        ));
    }
    let block = marked_block(target, droplet, content)?;
    let proof = writer.create_with(
        target.as_str(),
        block.as_bytes(),
        FileMode::default(),
        intent,
    )?;
    Ok(PatchResult {
        target: target.clone(),
        proof,
    })
}

/// Removes the patch file `applied` records for `droplet`, only if it is
/// still exactly the file created (D5): changed, it is kept and the
/// outcome says why. A record without a creation proof is never removed:
/// kept while its file is there, `Missing` once it is gone (review S1;
/// only looked at). The recorded target is checked again: anything but
/// the droplet's own patch file is refused before the file system is
/// touched.
pub fn revert_patch(
    writer: &Writer,
    droplet: &DropletName,
    applied: &AppliedPatch,
) -> Result<FileRemoval, DropletError> {
    let recorded = applied
        .target
        .to_str()
        .ok_or_else(|| DropletError::InvalidPatchTarget(applied.target.display().to_string()))?;
    let target = PatchTarget::new(recorded.to_string())?;
    check_own_target(&target, droplet)?;
    match applied.proof() {
        Some(proof) => writer.remove_file(target.as_str(), &proof),
        None if !writer.exists(target.as_str())? => Ok(FileRemoval::Missing),
        None => Ok(FileRemoval::Changed(
            "it was recorded without a creation proof (sha256, mode, owner), so disable \
             never removes it"
                .to_string(),
        )),
    }
}

/// Removes every patch file `applied` records, each only while it is still
/// exactly the file created. Returns the records left in place, each with
/// its reason and what to do; an empty list means none is left. A record
/// of another file than the droplet's own is never edited or removed: it
/// is kept while that file holds the droplet's block (review S1).
pub fn revert_patches(writer: &Writer, applied: &AppliedDroplet) -> Vec<Kept<AppliedPatch>> {
    let own = PatchTarget::for_droplet(&applied.name);
    applied
        .patches
        .iter()
        .filter_map(|patch| {
            let reason = if patch.target.to_str() == Some(own.as_str()) {
                own_left(writer, &applied.name, patch)?
            } else {
                foreign_left(writer, &applied.name, patch)?
            };
            Some(Kept {
                record: patch.clone(),
                reason,
            })
        })
        .collect()
}

/// Why the droplet's own patch file is left in place, if it is.
fn own_left(writer: &Writer, droplet: &DropletName, patch: &AppliedPatch) -> Option<String> {
    Some(match revert_patch(writer, droplet, patch) {
        Ok(FileRemoval::Removed | FileRemoval::Missing) => return None,
        Ok(FileRemoval::Changed(reason)) => {
            format!("{reason}: remove it by hand, then run disable again")
        }
        Ok(FileRemoval::Replaced) => {
            "it was swapped during the removal and put back: run disable again".to_string()
        }
        Ok(FileRemoval::LeftInStaging(name)) => format!(
            "it was swapped during the removal; the moved file is left in the staging \
             folder as {name}: run disable again"
        ),
        Err(e) => format!("its removal failed ({e}): run disable again once that is fixed"),
    })
}

/// Why a record of another file than `droplet`'s own patch file is kept,
/// if it is (the install before C3 edited files in place). The file is
/// only looked at, never opened unless regular: kept while it holds the
/// droplet's block, or while it cannot be checked.
pub(crate) fn foreign_left(
    writer: &Writer,
    droplet: &DropletName,
    patch: &AppliedPatch,
) -> Option<String> {
    let not_own = format!("it is not the own patch file of droplet {droplet}");
    let unchecked = |why: String| {
        Some(format!(
            "{not_own} and {why}, so no disable lifts it as it stands"
        ))
    };
    let Some(path) = patch.target.to_str() else {
        return unchecked("its path is not UTF-8 text".to_string());
    };
    match writer.look(path) {
        Ok(Look::Missing) => None,
        Ok(Look::File(bytes)) if !holds_block(&bytes, droplet) => None,
        Ok(Look::File(_)) => Some(format!(
            "{not_own}, so disable never edits it, and it holds the DROPLET:{droplet} block: \
             remove that block by hand, then run disable again"
        )),
        Ok(Look::Other(what)) => unchecked(format!("is {what}")),
        Err(e) => unchecked(format!("cannot be checked ({e})")),
    }
}

/// Whether `bytes` hold a begin or end marker of `droplet`.
fn holds_block(bytes: &[u8], droplet: &DropletName) -> bool {
    [
        format!("DROPLET:{droplet}:BEGIN"),
        format!("DROPLET:{droplet}:END"),
    ]
    .iter()
    .any(|marker| bytes.windows(marker.len()).any(|w| w == marker.as_bytes()))
}

/// Reads the patch content `file` of the droplet in `droplet_dir`, at most
/// [`MAX_PATCH_BYTES`] (reviews R1, S3). Each part of `file` is held from
/// the folder before it, as `/proc/self/fd/<fd>/<part>` with `O_PATH |
/// O_NOFOLLOW`, then checked on that descriptor: a link at any part is
/// refused, never followed, and so is anything but a folder on the way or
/// a regular file at the end. A hold opens nothing behind the name: no
/// driver, no FIFO, no byte. The checked file is then opened for reading
/// through its own descriptor (`/proc/self/fd/<fd>`), never by its name
/// again, so nothing can be swapped between the check and the open.
/// Nothing is read past the bound. `droplet_dir` itself is opened as
/// given: how it is reached is the walk's choice (C8). Not covered yet
/// (the Q27 reader, C8a): the payload is not read from the folder fd of
/// the droplet.yaml, so the two can come from different trees if the
/// folder changes between the two reads.
pub fn read_payload(droplet_dir: &Path, file: &RelPath) -> Result<Vec<u8>, DropletError> {
    let refuse = |reason: String| DropletError::PayloadRefused {
        path: droplet_dir.join(file).display().to_string(),
        reason,
    };
    let (folders, name): (Vec<&str>, &str) = match file.as_str().rsplit_once('/') {
        Some((folders, name)) => (folders.split('/').collect(), name),
        None => (Vec::new(), file.as_str()),
    };
    let mut dir = hold(droplet_dir, libc::O_DIRECTORY)
        .map_err(|e| refuse(format!("the droplet folder cannot be opened: {e}")))?;
    let mut walked = String::new();
    for part in folders {
        walked.push_str(part);
        let (held, meta) = hold_part(&dir, part, &walked).map_err(refuse)?;
        if !meta.is_dir() {
            return Err(refuse(format!(
                "{walked} is a {}, not a folder",
                kind(&meta)
            )));
        }
        dir = held;
        walked.push('/');
    }
    walked.push_str(name);
    let (held, meta) = hold_part(&dir, name, &walked).map_err(refuse)?;
    if !meta.is_file() {
        return Err(refuse(format!(
            "{walked} is a {}, not a regular file",
            kind(&meta)
        )));
    }
    if meta.len() > MAX_PATCH_BYTES as u64 {
        return Err(refuse(format!(
            "{walked} is larger than {MAX_PATCH_BYTES} bytes"
        )));
    }
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(format!("/proc/self/fd/{}", held.as_raw_fd()))
        .map_err(|e| refuse(format!("{walked} cannot be opened for reading: {e}")))?;
    let seen = opened
        .metadata()
        .map_err(|e| refuse(format!("{walked} cannot be checked: {e}")))?;
    if !seen.is_file() || (seen.dev(), seen.ino()) != (meta.dev(), meta.ino()) {
        return Err(refuse(format!("{walked} changed while being opened")));
    }
    let mut bytes = Vec::new();
    opened
        .take(MAX_PATCH_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| refuse(format!("{walked} cannot be read: {e}")))?;
    if bytes.len() > MAX_PATCH_BYTES {
        return Err(refuse(format!(
            "{walked} is larger than {MAX_PATCH_BYTES} bytes"
        )));
    }
    Ok(bytes)
}

/// `path` held, not opened: `O_PATH | O_CLOEXEC` plus `flags`. The
/// descriptor names the file only: no driver's open runs and nothing can
/// be read through it.
fn hold(path: &Path, flags: libc::c_int) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_CLOEXEC | flags)
        .open(path)
}

/// `part` of the open folder `dir`, held without following a link, and
/// what its descriptor says it is; a link is refused (review S3).
fn hold_part(dir: &File, part: &str, walked: &str) -> Result<(File, std::fs::Metadata), String> {
    let held = hold(&at(dir, part), libc::O_NOFOLLOW)
        .map_err(|e| format!("{walked} cannot be opened: {e}"))?;
    let meta = held
        .metadata()
        .map_err(|e| format!("{walked} cannot be checked: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err(format!("{walked} is a symbolic link, never followed"));
    }
    Ok((held, meta))
}

fn check_own_target(target: &PatchTarget, droplet: &DropletName) -> Result<(), DropletError> {
    if *target != PatchTarget::for_droplet(droplet) {
        return Err(refuse(
            target,
            format!("it is not the own patch file of droplet {droplet}"),
        ));
    }
    Ok(())
}

/// The whole file: the droplet's begin marker, the content trimmed, its
/// end marker. The content must be UTF-8 text of at most
/// [`MAX_PATCH_BYTES`] holding no marker text.
fn marked_block(
    target: &PatchTarget,
    droplet: &DropletName,
    content: &[u8],
) -> Result<String, DropletError> {
    if content.len() > MAX_PATCH_BYTES {
        return Err(refuse(
            target,
            format!("the patch content is larger than {MAX_PATCH_BYTES} bytes"),
        ));
    }
    let text = std::str::from_utf8(content)
        .map_err(|_| refuse(target, "the patch content is not UTF-8 text".to_string()))?;
    if text.to_ascii_uppercase().contains(MARKER) {
        return Err(refuse(
            target,
            format!("the patch content holds the marker text {MARKER}"),
        ));
    }
    Ok(format!(
        "-- >>> DROPLET:{droplet}:BEGIN\n{}\n-- <<< DROPLET:{droplet}:END\n",
        text.trim()
    ))
}

fn refuse(target: &PatchTarget, reason: String) -> DropletError {
    DropletError::WriteRefused {
        path: target.to_string(),
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::droplet::Droplet;
    use crate::core::types::{CreatableDir, SystemPath};
    use crate::engine::atomic_write::OwnerPolicy;
    use crate::engine::state::{AppliedDir, AppliedFile, DisableLeft, State};
    use sha2::{Digest, Sha256};
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;
    use walkdir::WalkDir;

    const TARGET: &str = "/etc/hyprnux/hyprland.d/40-droplet-t.lua";
    const HYPRLAND_D: &str = "/etc/hyprnux/hyprland.d";
    const X: &[u8] = b"x = 1";

    /// A test root with the folders of a system, all `0755`, owned by the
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

        fn names(&self, dir: &str) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(self.path(dir))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        /// Path, kind, mode, owner and content of every entry under the
        /// root, links never followed.
        fn tree(&self) -> Vec<String> {
            WalkDir::new(&self.root)
                .follow_links(false)
                .sort_by_file_name()
                .into_iter()
                .map(|e| {
                    let e = e.unwrap();
                    let meta = fs::symlink_metadata(e.path()).unwrap();
                    let rel = e.path().strip_prefix(&self.root).unwrap().display();
                    let what = if meta.file_type().is_file() {
                        format!(
                            "file {}",
                            hex::encode(Sha256::digest(fs::read(e.path()).unwrap()))
                        )
                    } else if meta.is_dir() {
                        "dir".to_string()
                    } else {
                        "other".to_string()
                    };
                    format!("{rel} {what} {:o} {}", meta.mode() & 0o7777, meta.uid())
                })
                .collect()
        }
    }

    fn name(text: &str) -> DropletName {
        DropletName::new(text.to_string()).unwrap()
    }

    fn target(text: &str) -> PatchTarget {
        PatchTarget::for_droplet(&name(text))
    }

    fn append() -> PatchConfig {
        PatchConfig {
            mode: PatchMode::Append,
            file: crate::core::types::RelPath::new("patches/x.lua".to_string()).unwrap(),
            pattern: None,
            start: None,
            end: None,
            comment_style: None,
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

    // T36 (D4 variant, Q3): an existing target is refused, its mode and
    // content unchanged; nothing else is written.
    #[test]
    fn test_t36_existing_target_refused_mode_and_content_unchanged() {
        for mode in [0o640, 0o600, 0o755] {
            let b = Bench::new();
            fs::write(b.path(TARGET), "kept = 1\n").unwrap();
            fs::set_permissions(b.path(TARGET), Permissions::from_mode(mode)).unwrap();
            let before = b.tree();
            match apply_patch(&b.writer(), &target("t"), &name("t"), X, &append()) {
                Err(DropletError::TargetExists(path)) => assert_eq!(path, TARGET),
                other => panic!("{mode:04o}: expected TargetExists, got {other:?}"),
            }
            assert_eq!(mode_of(&b.path(TARGET)), mode);
            assert_eq!(fs::read_to_string(b.path(TARGET)).unwrap(), "kept = 1\n");
            assert_eq!(b.tree(), before, "{mode:04o}: tree changed");
        }
    }

    // T40 (Q4, D5): the created file, unchanged, is removed; changed in
    // mode or content, it is kept as it is.
    #[test]
    fn test_t40_unchanged_file_removed_changed_file_kept() {
        let b = Bench::new();
        let w = b.writer();
        let result = apply_patch(&w, &target("t"), &name("t"), X, &append()).unwrap();
        let applied = AppliedPatch::created(&result.target, &result.proof);
        assert_eq!(
            revert_patch(&w, &name("t"), &applied).unwrap(),
            FileRemoval::Removed
        );
        assert!(fs::symlink_metadata(b.path(TARGET)).is_err());
        assert!(b.names(HYPRLAND_D).is_empty());

        type Change = fn(&Path);
        let changes: [(&str, Change); 2] = [
            ("mode 0640", |p| {
                fs::set_permissions(p, Permissions::from_mode(0o640)).unwrap()
            }),
            ("content", |p| fs::write(p, "x = 2\n").unwrap()),
        ];
        for (what, change) in changes {
            let b = Bench::new();
            let w = b.writer();
            let result = apply_patch(&w, &target("t"), &name("t"), X, &append()).unwrap();
            change(&b.path(TARGET));
            let before = b.tree();
            let applied = AppliedPatch::created(&result.target, &result.proof);
            match revert_patch(&w, &name("t"), &applied).unwrap() {
                FileRemoval::Changed(_) => {}
                other => panic!("{what}: expected Changed, got {other:?}"),
            }
            assert_eq!(b.tree(), before, "{what}: tree changed");
        }
    }

    // T51: the nvidia fixture gives its own 40-droplet-nvidia.lua, 0644,
    // the marked block alone with `--` markers; the revert removes it.
    #[test]
    fn test_t51_nvidia_fixture_created_0644_with_markers_then_removed() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/nvidia");
        let droplet = Droplet::from_yaml(&fixture.join("droplet.yaml")).unwrap();
        let (key, config) = droplet.patches.iter().next().unwrap();
        let content = fs::read(fixture.join(config.file.as_str())).unwrap();
        let b = Bench::new();
        let w = b.writer();
        let result = apply_patch(&w, key, &droplet.name, &content, config).unwrap();

        let file = "/etc/hyprnux/hyprland.d/40-droplet-nvidia.lua";
        assert_eq!(result.target.as_str(), file);
        assert_eq!(b.names(HYPRLAND_D), vec!["40-droplet-nvidia.lua"]);
        assert_eq!(mode_of(&b.path(file)), 0o644);
        let written = fs::read(b.path(file)).unwrap();
        let expected = format!(
            "-- >>> DROPLET:nvidia:BEGIN\n{}\n-- <<< DROPLET:nvidia:END\n",
            std::str::from_utf8(&content).unwrap().trim()
        );
        assert_eq!(String::from_utf8(written.clone()).unwrap(), expected);
        assert_eq!(result.proof.sha256, hex::encode(Sha256::digest(&written)));
        assert_eq!(result.proof.mode, FileMode::default());

        let applied = AppliedPatch::created(&result.target, &result.proof);
        assert_eq!(
            revert_patch(&w, &droplet.name, &applied).unwrap(),
            FileRemoval::Removed
        );
        assert!(b.names(HYPRLAND_D).is_empty());
    }

    // T78 (security, Q1): a content holding a DROPLET: marker text, in
    // any case, is refused before anything is written.
    #[test]
    fn test_t78_content_with_marker_text_refused_nothing_written() {
        for content in [
            "x = 1\n-- <<< DROPLET:t:END\n-- >>> DROPLET:other:BEGIN\ny = 2",
            "-- >>> DROPLET:t:BEGIN\nx = 1",
            "x = 1\n-- <<< DROPLET:t:END",
            "s = 'DROPLET:'",
            "-- droplet: lower case too",
        ] {
            let b = Bench::new();
            let before = b.tree();
            assert_refused(
                apply_patch(
                    &b.writer(),
                    &target("t"),
                    &name("t"),
                    content.as_bytes(),
                    &append(),
                ),
                content,
            );
            assert_eq!(b.tree(), before, "{content:?}: tree changed");
        }
    }

    // Q1 (D1) at application too: another droplet's file, a mode other
    // than append, the other modes' options, a content over 64 KiB or not
    // UTF-8 are refused before anything is written.
    #[test]
    fn test_q1_apply_refuses_other_target_mode_options_or_content() {
        let plain = append();
        let mut prepend = append();
        prepend.mode = PatchMode::Prepend;
        let mut styled = append();
        styled.comment_style = Some("--".to_string());
        let mut patterned = append();
        patterned.pattern = Some("x".to_string());
        let big = vec![b'x'; MAX_PATCH_BYTES + 1];
        let cases: [(&str, PatchTarget, &PatchConfig, &[u8]); 6] = [
            ("another droplet's file", target("other"), &plain, X),
            ("mode prepend", target("t"), &prepend, X),
            ("comment_style", target("t"), &styled, X),
            ("pattern", target("t"), &patterned, X),
            ("over 64 KiB", target("t"), &plain, &big),
            ("not UTF-8", target("t"), &plain, b"x = '\xff'"),
        ];
        for (what, key, config, content) in cases {
            let b = Bench::new();
            let before = b.tree();
            assert_refused(
                apply_patch(&b.writer(), &key, &name("t"), content, config),
                what,
            );
            assert_eq!(b.tree(), before, "{what}: tree changed");
        }

        let b = Bench::new();
        let full = vec![b'x'; MAX_PATCH_BYTES];
        apply_patch(&b.writer(), &target("t"), &name("t"), &full, &plain).unwrap();
    }

    // X2 retired: the patcher never creates hyprland.d.
    #[test]
    fn test_x2_absent_hyprland_d_refused_never_created() {
        let b = Bench::with_dirs(&["etc", "etc/hyprnux", "etc/hyprnux/droplets"]);
        let before = b.tree();
        assert_refused(
            apply_patch(&b.writer(), &target("t"), &name("t"), X, &append()),
            "absent hyprland.d",
        );
        assert_eq!(b.tree(), before);
    }

    // Q4 (D5): a patch recorded without a creation proof is kept; a
    // recorded target other than the droplet's own file is refused.
    #[test]
    fn test_q4_revert_keeps_file_without_proof_and_refuses_other_targets() {
        let b = Bench::new();
        fs::write(
            b.path(TARGET),
            "-- >>> DROPLET:t:BEGIN\nx = 1\n-- <<< DROPLET:t:END\n",
        )
        .unwrap();
        fs::set_permissions(b.path(TARGET), Permissions::from_mode(0o644)).unwrap();
        let before = b.tree();
        let old: AppliedPatch = serde_yaml::from_str(&format!(
            "target: {TARGET}\nchecksum: abc\n\
             backup_path: /var/lib/hyprnux/droplets/backups/40-droplet-t.lua\n"
        ))
        .unwrap();
        match revert_patch(&b.writer(), &name("t"), &old).unwrap() {
            FileRemoval::Changed(_) => {}
            other => panic!("no proof: expected Changed, got {other:?}"),
        }
        assert_eq!(b.tree(), before);

        for recorded in [
            "/etc/hyprnux/hyprland.d/40-droplet-other.lua",
            "hyprland.conf",
            "/etc/hyprnux/hyprland.d/../hyprland.d/40-droplet-t.lua",
        ] {
            let mut applied = old.clone();
            applied.target = PathBuf::from(recorded);
            applied.created = true;
            applied.sha256 = "0".repeat(64);
            assert!(
                revert_patch(&b.writer(), &name("t"), &applied).is_err(),
                "{recorded}"
            );
            assert_eq!(b.tree(), before, "{recorded}: tree changed");
        }
    }

    fn applied_t(patches: Vec<AppliedPatch>) -> AppliedDroplet {
        AppliedDroplet {
            name: name("t"),
            version: 1,
            applied_at: chrono::Utc::now(),
            patches,
            packages_added: vec![t_pkg()],
            packages_listed: Vec::new(),
            repo: "official".to_string(),
            files: Vec::new(),
            dirs: Vec::new(),
            status: Default::default(),
            run: String::new(),
        }
    }

    fn t_pkg() -> crate::core::types::PackageName {
        crate::core::types::PackageName::new("t-pkg".to_string()).unwrap()
    }

    /// One disable on the bench, as the core's disable does it before its
    /// packages: revert the recorded files and folders and the patches,
    /// then end it in the state.
    fn disable_t(w: &Writer, state: &mut State) -> Result<AppliedDroplet, DropletError> {
        let applied = state.get_droplet(&name("t")).unwrap().clone();
        let (files, dirs) = crate::engine::files::revert_recorded(w, &applied.files, &applied.dirs);
        let left = DisableLeft {
            patches: revert_patches(w, &applied),
            files,
            dirs,
        };
        state.finish_disable(&name("t"), left)
    }

    // Review R2: the admin changed the patch file after the install.
    // Disable keeps the file and its record: the droplet stays in the
    // state with the proof, and the error names the file. Once the file
    // is gone, a second disable finishes.
    #[test]
    fn test_r2_disable_keeps_changed_patch_and_its_record() {
        let b = Bench::new();
        let w = b.writer();
        let result = apply_patch(&w, &target("t"), &name("t"), X, &append()).unwrap();
        let mut state = State::new();
        state.add_droplet(applied_t(vec![AppliedPatch::created(
            &result.target,
            &result.proof,
        )]));
        fs::write(b.path(TARGET), "x = 2\n").unwrap();
        let before = b.tree();

        match disable_t(&w, &mut state) {
            Err(DropletError::DisableIncomplete { droplet, left }) => {
                assert_eq!(droplet, "t");
                assert!(left.contains(TARGET), "{left}");
            }
            other => panic!("expected DisableIncomplete, got {other:?}"),
        }
        assert_eq!(b.tree(), before, "the changed file was touched");
        let still = state
            .get_droplet(&name("t"))
            .expect("the state no longer lists t");
        assert_eq!(still.patches.len(), 1);
        assert_eq!(still.patches[0].proof(), Some(result.proof.clone()));
        assert_eq!(still.packages_added, vec![t_pkg()]);

        fs::remove_file(b.path(TARGET)).unwrap();
        let removed = disable_t(&w, &mut state).unwrap();
        assert_eq!(removed.packages_added, vec![t_pkg()]);
        assert!(!state.is_applied(&name("t")));
    }

    // Review R2: a record without proof whose file is there and a record of
    // another droplet's file that holds this droplet's block are kept too;
    // a removed file leaves the record (review S1 for the two kept ones).
    #[test]
    fn test_r2_disable_keeps_only_the_patches_left_in_place() {
        const OTHER: &str = "/etc/hyprnux/hyprland.d/40-droplet-other.lua";
        let b = Bench::new();
        let w = b.writer();
        let result = apply_patch(&w, &target("t"), &name("t"), X, &append()).unwrap();
        let removed = AppliedPatch::created(&result.target, &result.proof);
        let mut no_proof = removed.clone();
        no_proof.created = false;
        let mut other = removed.clone();
        other.target = PathBuf::from(OTHER);
        fs::write(
            b.path(OTHER),
            "-- >>> DROPLET:t:BEGIN\nx = 1\n-- <<< DROPLET:t:END\n",
        )
        .unwrap();
        let mut state = State::new();
        state.add_droplet(applied_t(vec![no_proof, removed, other]));

        match disable_t(&w, &mut state) {
            Err(DropletError::DisableIncomplete { left, .. }) => {
                assert!(left.contains(TARGET), "{left}");
                assert!(left.contains("40-droplet-other.lua"), "{left}");
            }
            other => panic!("expected DisableIncomplete, got {other:?}"),
        }
        let still = state
            .get_droplet(&name("t"))
            .expect("the state no longer lists t");
        let created: Vec<bool> = still.patches.iter().map(|p| p.created).collect();
        assert_eq!(created, vec![false, true], "only the two kept records");
        assert_eq!(
            b.names(HYPRLAND_D),
            vec!["40-droplet-other.lua".to_string()]
        );
    }

    /// A patch record written by the install before C3: no creation proof.
    fn recorded_before_c3(target: &str) -> AppliedPatch {
        serde_yaml::from_str(&format!(
            "target: {target}\nchecksum: abc\n\
             backup_path: /var/lib/hyprnux/droplets/backups/40-droplet-t.lua\n"
        ))
        .unwrap()
    }

    /// The text of the DisableIncomplete a disable must give.
    fn incomplete(result: Result<AppliedDroplet, DropletError>) -> String {
        match result {
            Err(e @ DropletError::DisableIncomplete { .. }) => e.to_string(),
            other => panic!("expected DisableIncomplete, got {other:?}"),
        }
    }

    // Review S1: the droplet's own patch file, recorded without a creation
    // proof, is never removed by disable. While it is there, the droplet
    // stays with its packages and the error says to remove it by hand;
    // once it is gone, a second disable finishes.
    #[test]
    fn test_s1_patch_without_proof_kept_then_second_disable_finishes() {
        let b = Bench::new();
        let w = b.writer();
        fs::write(
            b.path(TARGET),
            "-- >>> DROPLET:t:BEGIN\nx = 1\n-- <<< DROPLET:t:END\n",
        )
        .unwrap();
        let mut state = State::new();
        state.add_droplet(applied_t(vec![recorded_before_c3(TARGET)]));
        let before = b.tree();

        let text = incomplete(disable_t(&w, &mut state));
        assert_eq!(b.tree(), before, "the file without proof was touched");
        let still = state.get_droplet(&name("t")).expect("t left the state");
        assert_eq!(still.packages_added, vec![t_pkg()]);

        fs::remove_file(b.path(TARGET)).unwrap();
        let removed = disable_t(&w, &mut state).unwrap();
        assert_eq!(removed.packages_added, vec![t_pkg()]);
        assert!(!state.is_applied(&name("t")));
        assert!(text.contains(TARGET), "{text}");
        assert!(text.contains("remove it by hand"), "{text}");
    }

    // Review S1: a record of another file (the install before C3 edited
    // files in place) is never edited by disable. While that file holds
    // the droplet's block, it is kept and the error says to remove the
    // block by hand; once the block is gone, a second disable finishes and
    // the file stays as the admin left it.
    #[test]
    fn test_s1_foreign_patch_kept_while_its_block_is_there() {
        const OTHER: &str = "/etc/hyprnux/hyprland.conf";
        let b = Bench::new();
        let w = b.writer();
        fs::write(
            b.path(OTHER),
            "a = 1\n\n# >>> DROPLET:t:BEGIN\nx = 1\n# <<< DROPLET:t:END\n",
        )
        .unwrap();
        let mut state = State::new();
        state.add_droplet(applied_t(vec![recorded_before_c3(OTHER)]));
        let before = b.tree();

        let text = incomplete(disable_t(&w, &mut state));
        assert_eq!(b.tree(), before, "the other file was touched");

        fs::write(b.path(OTHER), "a = 1\n").unwrap();
        let removed = disable_t(&w, &mut state).unwrap();
        assert_eq!(removed.packages_added, vec![t_pkg()]);
        assert!(!state.is_applied(&name("t")));
        assert_eq!(fs::read_to_string(b.path(OTHER)).unwrap(), "a = 1\n");
        assert!(text.contains(OTHER), "{text}");
        assert!(text.contains("remove that block by hand"), "{text}");
    }

    // Review S1: a record that cannot be checked (a relative path, from
    // the install before C3) is kept, and the error never promises that
    // another disable lifts it (`partial` is C6).
    #[test]
    fn test_s1_unchecked_record_is_kept_without_a_false_promise() {
        let b = Bench::new();
        let w = b.writer();
        let mut state = State::new();
        state.add_droplet(applied_t(vec![recorded_before_c3("hyprland.conf")]));
        let before = b.tree();
        for _ in 0..2 {
            let text = incomplete(disable_t(&w, &mut state));
            assert!(text.contains("hyprland.conf"), "{text}");
            assert!(!text.contains("run disable again"), "{text}");
            assert!(text.contains("no disable lifts it"), "{text}");
        }
        assert_eq!(b.tree(), before);
        assert_eq!(state.get_droplet(&name("t")).unwrap().patches.len(), 1);
    }

    const FILE: &str = "/etc/libcamera/ipa/simple/x.yaml";
    const DIR: &str = "/etc/libcamera/ipa/simple";

    /// A bench with `FILE` holding `x: 1`, `0644`, and the droplet `t`
    /// recording it and `DIR` as created, with their proof.
    fn recorded_file_bench() -> (Bench, State, FileProof) {
        let b = Bench::with_dirs(&[
            "etc",
            "etc/hyprnux",
            "etc/hyprnux/droplets",
            "etc/libcamera",
            "etc/libcamera/ipa",
            "etc/libcamera/ipa/simple",
        ]);
        fs::write(b.path(FILE), "x: 1\n").unwrap();
        fs::set_permissions(b.path(FILE), Permissions::from_mode(0o644)).unwrap();
        let meta = fs::metadata(b.path(FILE)).unwrap();
        let proof = FileProof {
            sha256: hex::encode(Sha256::digest(b"x: 1\n")),
            mode: FileMode::default(),
            uid: meta.uid(),
            gid: meta.gid(),
        };
        let mut droplet = applied_t(Vec::new());
        droplet.files.push(AppliedFile::created(
            &SystemPath::new(FILE.to_string()).unwrap(),
            &proof,
        ));
        droplet.dirs.push(AppliedDir::created(
            &CreatableDir::new(DIR.to_string()).unwrap(),
        ));
        let mut state = State::new();
        state.add_droplet(droplet);
        (b, state, proof)
    }

    // C9 (W9, W10): disable removes a recorded `files:` entry still exactly
    // as written, then its empty created folder; the droplet leaves.
    #[test]
    fn test_c9_disable_removes_recorded_files_with_their_proof() {
        let (b, mut state, _) = recorded_file_bench();
        let w = b.writer();
        let removed = disable_t(&w, &mut state).unwrap();
        assert_eq!(removed.packages_added, vec![t_pkg()]);
        assert!(!state.is_applied(&name("t")));
        assert!(!b.path(FILE).exists() && !b.path(DIR).exists());
        assert!(b.path("/etc/libcamera/ipa").is_dir());
    }

    // D5, Q4: a recorded file changed since the install is kept with its
    // proof, so is its folder; the error says why and to remove it by hand.
    // Once it is gone, a second disable removes the folder and finishes.
    #[test]
    fn test_d5_changed_recorded_file_kept_then_disable_finishes_once_gone() {
        let (b, mut state, proof) = recorded_file_bench();
        let w = b.writer();
        fs::write(b.path(FILE), "x: 2\n").unwrap();
        let before = b.tree();

        let text = incomplete(disable_t(&w, &mut state));
        assert_eq!(b.tree(), before, "a changed file or its folder was touched");
        let still = state.get_droplet(&name("t")).expect("t left the state");
        assert_eq!(still.files[0].proof(), Some(proof));
        assert_eq!(still.dirs.len(), 1);
        assert_eq!(still.packages_added, vec![t_pkg()]);
        assert!(text.contains(FILE) && text.contains(DIR), "{text}");
        assert!(text.contains("changed since the install"), "{text}");
        assert!(text.contains("by hand"), "{text}");

        fs::remove_file(b.path(FILE)).unwrap();
        let removed = disable_t(&w, &mut state).unwrap();
        assert_eq!(removed.packages_added, vec![t_pkg()]);
        assert!(!state.is_applied(&name("t")));
        assert!(!b.path(DIR).exists());
    }

    // D3, D6: a recorded path outside the allow-lists refuses the whole
    // removal: every record is kept, nothing is touched, and the error
    // never promises that another disable lifts it.
    #[test]
    fn test_d3_recorded_path_out_of_the_lists_keeps_every_record() {
        let (b, mut state, _) = recorded_file_bench();
        let w = b.writer();
        let entry = &mut state.applied_droplets[0];
        let mut outside = entry.files[0].clone();
        outside.target = PathBuf::from("/etc/passwd");
        entry.files.push(outside);
        let before = b.tree();
        let text = incomplete(disable_t(&w, &mut state));
        assert_eq!(b.tree(), before);
        assert!(text.contains("no disable lifts it"), "{text}");
        let still = state.get_droplet(&name("t")).unwrap();
        assert_eq!((still.files.len(), still.dirs.len()), (2, 1));
    }

    // An unchanged patch file is removed and the droplet leaves the state.
    #[test]
    fn test_r2_disable_of_unchanged_patch_finishes() {
        let b = Bench::new();
        let w = b.writer();
        let result = apply_patch(&w, &target("t"), &name("t"), X, &append()).unwrap();
        let mut state = State::new();
        state.add_droplet(applied_t(vec![AppliedPatch::created(
            &result.target,
            &result.proof,
        )]));
        disable_t(&w, &mut state).unwrap();
        assert!(!state.is_applied(&name("t")));
        assert!(b.names(HYPRLAND_D).is_empty());
    }
}

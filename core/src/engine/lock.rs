//! The run lock. One run that writes at a time:
//! `flock(LOCK_EX | LOCK_NB)` on the descriptor of the staging folder
//! `/etc/hyprnux/droplets/staging`, with no lock file. That folder is
//! root's, `0700`: no other account can open it, so none can hold the
//! lock and block install, disable, undo or upgrade. Taken by
//! [`Writer::lock`](crate::engine::atomic_write::Writer::lock) only, which
//! reaches the folder without following a link, creates it in `0700` if
//! missing and refuses any other state; busy, it is refused at once.
//! `check-compat` and the read commands never take it.
//!
//! The descriptor is opened `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`: pacman,
//! its hooks and anything they start never inherit it. The lock lasts as
//! long as the [`RunLock`]: dropping it unlocks explicitly, because a lock
//! belongs to the open file description and a process forked by another
//! thread keeps a copy of the descriptor until its `exec`. A run that dies
//! leaves no stale lock: the kernel drops it with the descriptor.

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};

use crate::engine::atomic_write::STAGING_DIR;
use crate::error::DropletError;

/// The folder whose descriptor holds the lock: the staging folder, root's
/// only (`0700`), never a folder other accounts can open.
pub const LOCK_DIR: &str = STAGING_DIR;

/// Proof that this run holds the lock: the runs that write take one.
#[derive(Debug)]
pub struct RunLock {
    /// The locked descriptor: unlocked, then closed, when the lock drops.
    dir: File,
    root: PathBuf,
}

impl RunLock {
    /// Locks `dir`, the checked folder of [`LOCK_DIR`] under `root`.
    pub(crate) fn hold(dir: File, root: &Path) -> Result<Self, DropletError> {
        match dir.try_lock() {
            Ok(()) => Ok(Self {
                dir,
                root: root.to_path_buf(),
            }),
            Err(TryLockError::WouldBlock) => Err(DropletError::LockBusy),
            Err(TryLockError::Error(source)) => Err(DropletError::WriteFailed {
                path: LOCK_DIR.to_string(),
                step: "taking the lock",
                source,
            }),
        }
    }

    /// The root of the writer that took it: a run checks it is its own.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// The locked descriptor (a test reads its flags).
    #[cfg(test)]
    pub(crate) fn dir(&self) -> &File {
        &self.dir
    }
}

impl Drop for RunLock {
    /// Frees the lock for every copy of the descriptor: closing this one
    /// alone would keep the lock while a child forked by another thread has
    /// not yet reached its `exec`, and the next run would find it busy.
    fn drop(&mut self) {
        let _ = self.dir.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::atomic_write::{OwnerPolicy, Writer, STAGING_DIR};
    use crate::test_dirs::scratch;
    use std::fs::{self, Permissions};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    use tempfile::TempDir;

    fn bench() -> (TempDir, u32) {
        let dir = scratch("lock-");
        for part in ["etc", "etc/hyprnux", "etc/hyprnux/droplets"] {
            fs::create_dir(dir.path().join(part)).unwrap();
            fs::set_permissions(dir.path().join(part), Permissions::from_mode(0o755)).unwrap();
        }
        let uid = fs::metadata(dir.path()).unwrap().uid();
        (dir, uid)
    }

    fn writer(dir: &TempDir, uid: u32) -> Writer {
        Writer::with_root(dir.path(), OwnerPolicy::with_uid(uid))
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    // A held lock refuses a second run at once; nothing is written,
    // and the lock is free again once the first run ends.
    #[test]
    fn test_second_run_refused_while_the_lock_is_held() {
        let (dir, uid) = bench();
        let first = writer(&dir, uid).lock().unwrap();
        let before = names(&dir.path().join("etc/hyprnux/droplets"));
        match writer(&dir, uid).lock() {
            Err(DropletError::LockBusy) => {}
            other => panic!("expected LockBusy, got {other:?}"),
        }
        assert_eq!(
            DropletError::LockBusy.to_string(),
            "another hyprnux-droplet run holds the lock: nothing is done"
        );
        assert_eq!(names(&dir.path().join("etc/hyprnux/droplets")), before);
        assert_eq!(before, ["staging"], "no lock file: {before:?}");
        drop(first);
        writer(&dir, uid).lock().unwrap();
    }

    // A child forked by another thread holds a copy of every open
    // descriptor until its exec (O_CLOEXEC closes at the exec only), and
    // the lock belongs to the open file description: it must be free the
    // moment the run drops it, copy or not. The child is held between
    // fork and exec by `pre_exec`, so the window is not left to chance.
    #[test]
    fn test_lock_free_at_drop_while_a_forked_child_holds_a_copy() {
        use std::io::{Read, Write};
        use std::os::fd::{FromRawFd, RawFd};
        use std::os::unix::process::CommandExt;
        use std::process::Command;

        fn pipe() -> (File, File) {
            let mut fds: [RawFd; 2] = [-1; 2];
            // SAFETY: `fds` has room for the two descriptors pipe2 writes.
            let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
            assert_eq!(rc, 0, "pipe2: {}", std::io::Error::last_os_error());
            // SAFETY: both descriptors are new and owned by nothing else.
            unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
        }

        let (dir, uid) = bench();
        let (mut ready_r, ready_w) = pipe();
        let (go_r, mut go_w) = pipe();
        let lock = writer(&dir, uid).lock().unwrap();

        let child = std::thread::spawn(move || {
            let (ready, go) = (ready_w.as_raw_fd(), go_r.as_raw_fd());
            let mut command = Command::new("/usr/bin/true");
            // SAFETY: the closure only calls write(2) and read(2) on
            // descriptors that live until `status` returns.
            unsafe {
                command.pre_exec(move || {
                    let mut byte = 1u8;
                    libc::write(ready, (&raw const byte).cast(), 1);
                    libc::read(go, (&raw mut byte).cast(), 1);
                    Ok(())
                });
            }
            let status = command.status();
            drop((ready_w, go_r));
            status
        });

        // The child is now between fork and exec, with a copy of the lock.
        ready_r.read_exact(&mut [0u8; 1]).unwrap();
        drop(lock);
        let again = writer(&dir, uid).lock().map(|_| ());
        go_w.write_all(&[1]).unwrap();
        assert!(child.join().unwrap().unwrap().success());
        again.expect("the lock was still held after the run dropped it");
    }

    // The engine folder on the way to the lock as a link, writable by
    // group or others, or of another owner (policy) is refused, and
    // nothing is locked.
    #[test]
    fn test_lock_folder_link_writable_or_foreign_refused() {
        let (dir, uid) = bench();
        let droplets = dir.path().join("etc/hyprnux/droplets");

        fs::set_permissions(&droplets, Permissions::from_mode(0o775)).unwrap();
        let refused = writer(&dir, uid).lock().unwrap_err().to_string();
        assert!(refused.contains("writable by group or others"), "{refused}");
        fs::set_permissions(&droplets, Permissions::from_mode(0o755)).unwrap();

        let other = Writer::with_root(dir.path(), OwnerPolicy::with_uid(uid.wrapping_add(1)));
        let refused = other.lock().unwrap_err().to_string();
        assert!(refused.contains("belongs to uid"), "{refused}");

        let real = dir.path().join("etc/hyprnux/real-droplets");
        fs::rename(&droplets, &real).unwrap();
        symlink(&real, &droplets).unwrap();
        let refused = writer(&dir, uid).lock().unwrap_err().to_string();
        assert!(refused.contains("without following links"), "{refused}");
    }

    // The descriptor that holds the lock is O_DIRECTORY |
    // O_NOFOLLOW | O_CLOEXEC, as the kernel reports it.
    #[test]
    fn test_lock_descriptor_flags() {
        let (dir, uid) = bench();
        let lock = writer(&dir, uid).lock().unwrap();
        let info =
            fs::read_to_string(format!("/proc/self/fdinfo/{}", lock.dir().as_raw_fd())).unwrap();
        let flags = info
            .lines()
            .find_map(|l| l.strip_prefix("flags:"))
            .map(|v| i32::from_str_radix(v.trim(), 8).unwrap())
            .unwrap();
        for (name, bit) in [
            ("O_DIRECTORY", libc::O_DIRECTORY),
            ("O_NOFOLLOW", libc::O_NOFOLLOW),
            ("O_CLOEXEC", libc::O_CLOEXEC),
        ] {
            assert_eq!(flags & bit, bit, "{name} missing from {flags:o}");
        }
    }

    // The lock is held on the staging folder, which
    // only its owner (root in production) can open: no bit for group or
    // others, so no other account can take or hold the lock.
    #[test]
    fn test_lock_held_on_a_folder_only_its_owner_opens() {
        let (dir, uid) = bench();
        let lock = writer(&dir, uid).lock().unwrap();
        let held = lock.dir().metadata().unwrap();
        assert!(held.is_dir());
        assert_eq!(held.uid(), uid);
        assert_eq!(
            held.mode() & 0o077,
            0,
            "group or others can open the locked folder: {:04o}",
            held.mode() & 0o7777
        );
        let staging =
            fs::symlink_metadata(dir.path().join(STAGING_DIR.trim_start_matches('/'))).unwrap();
        assert_eq!(
            (held.dev(), held.ino()),
            (staging.dev(), staging.ino()),
            "the lock is not on the staging folder"
        );
    }

    // In place of the staging folder, a link, a file or a folder open
    // to group or others is refused with its reason, never repaired, and
    // nothing is locked.
    #[test]
    fn test_lock_refuses_a_link_a_file_or_an_open_staging() {
        type Setup = fn(&Path);
        let cases: [(&str, Setup, &str); 4] = [
            (
                "link to a 0700 folder",
                |staging| {
                    let real = staging.with_file_name("real-staging");
                    fs::create_dir(&real).unwrap();
                    fs::set_permissions(&real, Permissions::from_mode(0o700)).unwrap();
                    symlink(&real, staging).unwrap();
                },
                "without following links",
            ),
            (
                "regular file in 0600",
                |staging| {
                    fs::write(staging, b"").unwrap();
                    fs::set_permissions(staging, Permissions::from_mode(0o600)).unwrap();
                },
                "without following links",
            ),
            (
                "folder in 0750",
                |staging| {
                    fs::create_dir(staging).unwrap();
                    fs::set_permissions(staging, Permissions::from_mode(0o750)).unwrap();
                },
                "it is 0750, not 0700",
            ),
            (
                "folder in 0701",
                |staging| {
                    fs::create_dir(staging).unwrap();
                    fs::set_permissions(staging, Permissions::from_mode(0o701)).unwrap();
                },
                "it is 0701, not 0700",
            ),
        ];
        for (what, setup, why) in cases {
            let (dir, uid) = bench();
            let staging = dir.path().join(STAGING_DIR.trim_start_matches('/'));
            setup(&staging);
            let before = fs::symlink_metadata(&staging).unwrap();
            match writer(&dir, uid).lock() {
                Err(DropletError::WriteRefused { path, reason }) => {
                    assert_eq!(path, STAGING_DIR, "{what}");
                    assert!(reason.contains(why), "{what}: {reason}");
                }
                other => panic!("{what}: expected WriteRefused, got {other:?}"),
            }
            let after = fs::symlink_metadata(&staging).unwrap();
            assert_eq!(
                (after.ino(), after.mode()),
                (before.ino(), before.mode()),
                "{what}: repaired"
            );
        }
    }
}

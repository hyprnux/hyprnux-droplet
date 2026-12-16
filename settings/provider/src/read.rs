//! The bounded read of one file of the folder root writes.
//!
//! The folder is bound read-only in the sandbox and Settings checked it
//! (a real folder, root's, nobody else can write in it), so only root puts
//! a file there. The read still never follows a link, never opens anything
//! but a regular file, and never reads more than the bound.
//!
//! Who owns the file is not checked: in the sandbox's user namespace every
//! account but the person's reads as nobody, so root's files cannot be told
//! by their owner there.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

/// The folder root writes the files to: the one folder the pages let the
/// provider read, and the one it follows. Under `/run`, emptied at each
/// boot, and named after the pages' signed app.
pub const DIR: &str = "/run/org.hyprnux.droplet";

/// The inventory file, and its bound (the contract's 1 MiB).
pub const INVENTORY_FILE: &str = "inventory.json";
/// The most bytes of the inventory read.
pub const INVENTORY_MAX: u64 = 1024 * 1024;
/// The operation file, and its bound (the contract's reader accepts 64 KiB).
pub const OPERATION_FILE: &str = "operation.json";
/// The most bytes of the operation file read.
pub const OPERATION_MAX: u64 = 64 * 1024;

/// Why a file was not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// There is no such file.
    Missing,
    /// A link, a folder, a pipe or anything that is not a regular file.
    NotRegular,
    /// Over the bound.
    TooLarge,
    /// Any other failure of the read.
    Unreadable,
}

/// `path` opened for reading, never blocking and never through a link: a
/// pipe in place of the file opens at once (and is refused after), and a
/// link swapped in after the look is refused by the open itself.
fn open_plain(path: &Path) -> Result<File, Refused> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|fault| match fault.raw_os_error() {
            Some(code) if code == libc::ELOOP => Refused::NotRegular,
            _ if fault.kind() == ErrorKind::NotFound => Refused::Missing,
            _ => Refused::Unreadable,
        })
}

/// The bytes of the regular file `name` of `dir`, at most `max` of them.
pub fn read_file(dir: &Path, name: &str, max: u64) -> Result<Vec<u8>, Refused> {
    let path = dir.join(name);
    let before = std::fs::symlink_metadata(&path).map_err(|fault| {
        if fault.kind() == ErrorKind::NotFound {
            Refused::Missing
        } else {
            Refused::Unreadable
        }
    })?;
    if !before.is_file() {
        return Err(Refused::NotRegular);
    }
    if before.len() > max {
        return Err(Refused::TooLarge);
    }
    let file = open_plain(&path)?;
    let after = file.metadata().map_err(|_| Refused::Unreadable)?;
    // The file opened is the one looked at: nothing was swapped between.
    if !after.is_file() || after.dev() != before.dev() || after.ino() != before.ino() {
        return Err(Refused::NotRegular);
    }
    let mut bytes = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Refused::Unreadable)?;
    if bytes.len() as u64 > max {
        return Err(Refused::TooLarge);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_read_whole() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.json"), b"{\"x\":1}\n").unwrap();
        assert_eq!(
            read_file(dir.path(), "a.json", 64).unwrap(),
            b"{\"x\":1}\n".to_vec()
        );
    }

    #[test]
    fn a_missing_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_file(dir.path(), "a.json", 64), Err(Refused::Missing));
        // Nor is a missing folder a crash.
        assert_eq!(
            read_file(&dir.path().join("none"), "a.json", 64),
            Err(Refused::Missing)
        );
    }

    #[test]
    fn a_file_over_the_bound_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.json"), vec![b' '; 65]).unwrap();
        assert_eq!(read_file(dir.path(), "a.json", 64), Err(Refused::TooLarge));
        std::fs::write(dir.path().join("b.json"), vec![b' '; 64]).unwrap();
        assert_eq!(read_file(dir.path(), "b.json", 64).unwrap().len(), 64);
    }

    #[test]
    fn a_link_is_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.json"), b"{}").unwrap();
        std::os::unix::fs::symlink(dir.path().join("real.json"), dir.path().join("a.json"))
            .unwrap();
        assert_eq!(
            read_file(dir.path(), "a.json", 64),
            Err(Refused::NotRegular)
        );
    }

    #[test]
    fn a_link_is_refused_by_the_open_itself() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.json"), b"{}").unwrap();
        let link = dir.path().join("a.json");
        std::os::unix::fs::symlink(dir.path().join("real.json"), &link).unwrap();
        assert_eq!(open_plain(&link).err(), Some(Refused::NotRegular));
        assert!(open_plain(&dir.path().join("real.json")).is_ok());
    }

    #[test]
    fn a_folder_is_not_a_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("a.json")).unwrap();
        assert_eq!(
            read_file(dir.path(), "a.json", 64),
            Err(Refused::NotRegular)
        );
    }
}

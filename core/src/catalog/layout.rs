//! Where the files of a publication live, and how they are read back.
//!
//! A publication is laid out like the catalogue branch, under `v1/`:
//!
//! - `latest`: one line, the current series, an unsigned hint;
//! - `index/<series>.json` and `index/<series>.json.sig`: the index and its
//!   detached signature, written once;
//! - `objects/<sha256>`: every manifest and every file, named by the digest
//!   of its bytes, written once.
//!
//! The publisher's own folders are read here, not the ones root reads: a
//! link is never followed at the file itself and every read is bounded, but
//! no owner is asked for, because the person who builds a publication owns
//! the folder of the previous one.

use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use hyprnux_settings_attest::Digest;
use thiserror::Error;

/// The file that names the current series.
pub const LATEST_PATH: &str = "v1/latest";
/// The folder of the indexes.
pub const INDEX_DIR: &str = "v1/index";
/// The folder of the manifests and of the files.
pub const OBJECTS_DIR: &str = "v1/objects";
/// A `latest` file longer than this is refused.
pub const MAX_LATEST_BYTES: u64 = 32;
/// A series is a UNIX time of this many digits, the first one not zero.
const SERIES_DIGITS: usize = 10;

/// The path of the index of `serial`.
pub fn index_path(serial: u64) -> String {
    format!("{INDEX_DIR}/{serial}.json")
}

/// The path of the detached signature of the index of `serial`.
pub fn signature_path(serial: u64) -> String {
    format!("{INDEX_DIR}/{serial}.json.sig")
}

/// The path of the object whose bytes hash to `digest`.
pub fn object_path(digest: &Digest) -> String {
    format!("{OBJECTS_DIR}/{digest}")
}

/// The content of `latest` for `serial`: the series and a newline.
pub fn latest_line(serial: u64) -> String {
    format!("{serial}\n")
}

/// The series a `latest` file names: ten decimal digits, the first one not
/// zero, with or without the final newline, 32 bytes at most.
pub fn parse_latest(bytes: &[u8]) -> Result<u64, &'static str> {
    if bytes.len() as u64 > MAX_LATEST_BYTES {
        return Err("longer than 32 bytes");
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "not UTF-8")?;
    let digits = text.strip_suffix('\n').unwrap_or(text);
    let well_formed = digits.len() == SERIES_DIGITS
        && digits.bytes().all(|byte| byte.is_ascii_digit())
        && !digits.starts_with('0');
    if !well_formed {
        return Err("not ten decimal digits, the first one not zero");
    }
    digits.parse().map_err(|_| "not a number")
}

/// Why a file of a publication was not read.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FileError {
    #[error("missing")]
    Missing,
    #[error("larger than {max} bytes")]
    TooLarge { max: u64 },
    #[error("{0}")]
    Refused(String),
}

/// The bytes of the regular file at `path`, at most `max` of them. A link at
/// the file itself is refused, and the file is opened without waiting on a
/// pipe.
pub fn read_path(path: &Path, max: u64) -> Result<Vec<u8>, FileError> {
    let refused = |error: io::Error| FileError::Refused(error.to_string());
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(FileError::Missing),
        Err(error) => return Err(refused(error)),
    };
    if !meta.is_file() {
        return Err(FileError::Refused("not a regular file".to_string()));
    }
    if meta.len() > max {
        return Err(FileError::TooLarge { max });
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(refused)?;
    let mut bytes = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(refused)?;
    if bytes.len() as u64 > max {
        return Err(FileError::TooLarge { max });
    }
    Ok(bytes)
}

/// The same for `rel` under the publication folder `root`.
pub fn read_file(root: &Path, rel: &str, max: u64) -> Result<Vec<u8>, FileError> {
    read_path(&root.join(rel), max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn test_paths_follow_the_branch_layout() {
        let digest = Digest::of(b"x");
        assert_eq!(index_path(1_790_000_000), "v1/index/1790000000.json");
        assert_eq!(
            signature_path(1_790_000_000),
            "v1/index/1790000000.json.sig"
        );
        assert_eq!(object_path(&digest), format!("v1/objects/{digest}"));
        assert_eq!(latest_line(1_790_000_000), "1790000000\n");
    }

    #[test]
    fn test_latest_grammar() {
        assert_eq!(parse_latest(b"1790000000\n"), Ok(1_790_000_000));
        assert_eq!(parse_latest(b"1790000000"), Ok(1_790_000_000));
        for bad in [
            &b""[..],
            b"\n",
            b"179000000\n",
            b"17900000000\n",
            b"0790000000\n",
            b"17900000x0\n",
            b"1790000000\n\n",
            b"1790000000 \n",
            b" 1790000000\n",
            b"\xff\xfe",
            b"1790000000\nextra line that is long enough to pass 32 bytes",
        ] {
            assert!(parse_latest(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn test_read_file_is_bounded_and_never_follows_a_link() {
        let tmp = crate::test_dirs::scratch("catalog-layout-");
        let dir = tmp.path();
        fs::write(dir.join("a"), b"12345").unwrap();
        assert_eq!(read_file(dir, "a", 5).unwrap(), b"12345");
        assert_eq!(read_file(dir, "a", 4), Err(FileError::TooLarge { max: 4 }));
        assert_eq!(read_file(dir, "absent", 5), Err(FileError::Missing));
        symlink(dir.join("a"), dir.join("link")).unwrap();
        assert!(matches!(
            read_file(dir, "link", 5),
            Err(FileError::Refused(_))
        ));
        fs::create_dir(dir.join("folder")).unwrap();
        assert!(matches!(
            read_file(dir, "folder", 5),
            Err(FileError::Refused(_))
        ));
    }
}

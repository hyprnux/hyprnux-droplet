//! The edition of the system: one closed list, one function (Q30,
//! C8).
//!
//! The real install reads it only from `/usr/lib/hyprnux/os-release`, the
//! file the edition package installs, key `VARIANT_ID`: every folder from
//! `/` opened without following a link and owned by root without a group
//! or other write bit, the file held and checked before it is opened, read
//! up to 4096 bytes. `HYPRNUX_EDITION` is never its source: when it is set
//! and differs from the file, the install is refused (the dry run the user
//! saw may have used it).
//!
//! The read-only commands (`plan`, `install --dry-run`, the GUI) take
//! `HYPRNUX_EDITION` when it is set, else the same file under their read
//! root, else they fail. No command ever takes `community` in silence.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::discovery::{at_os, open_dir, open_issue, read_held, Trust};
use crate::error::DropletError;

/// The file the edition package installs (the `hyprnux-edition` package).
pub const EDITION_FILE: &str = "/usr/lib/hyprnux/os-release";
/// The variable the read-only commands honour, never the real install.
pub const EDITION_VAR: &str = "HYPRNUX_EDITION";
/// Largest edition file, in bytes.
pub const MAX_EDITION_FILE_BYTES: u64 = 4096;

/// The folders from the root to the edition file, and its name.
const EDITION_DIRS: [&str; 3] = ["usr", "lib", "hyprnux"];
const EDITION_FILE_NAME: &str = "os-release";
const VARIANT_KEY: &str = "VARIANT_ID=";

/// One of the three editions. Also the only values `conditions.edition`
/// of a droplet accepts (T83).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edition {
    Community,
    Pro,
    Enterprise,
}

impl Edition {
    pub const ALL: [Edition; 3] = [Edition::Community, Edition::Pro, Edition::Enterprise];

    pub const fn as_str(self) -> &'static str {
        match self {
            Edition::Community => "community",
            Edition::Pro => "pro",
            Edition::Enterprise => "enterprise",
        }
    }

    /// The edition for the real install: the file at `/` only, owned by
    /// root, compared with `HYPRNUX_EDITION` when that is set.
    pub fn for_real_install() -> Result<Self, DropletError> {
        real_install_at(
            Path::new("/"),
            &Trust::root_only(),
            std::env::var_os(EDITION_VAR),
        )
    }

    /// The edition for a command that only reads: `HYPRNUX_EDITION` when it
    /// is set, else the file under `root` with `trust`, else an error.
    pub fn for_reading(root: &Path, trust: &Trust) -> Result<Self, DropletError> {
        reading_at(root, trust, std::env::var_os(EDITION_VAR))
    }
}

impl FromStr for Edition {
    type Err = DropletError;

    /// Exactly one of the closed list: no space, no capital, no alias.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Edition::ALL
            .into_iter()
            .find(|e| e.as_str() == text)
            .ok_or_else(|| {
                DropletError::Edition(format!(
                    "unknown edition '{text}': expected community, pro or enterprise"
                ))
            })
    }
}

impl fmt::Display for Edition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn real_install_at(
    root: &Path,
    trust: &Trust,
    var: Option<OsString>,
) -> Result<Edition, DropletError> {
    let system = read_file(root, trust).map_err(|reason| {
        DropletError::Edition(format!(
            "cannot read the system edition from {EDITION_FILE} ({reason}): nothing is installed"
        ))
    })?;
    if let Some(var) = var {
        let asked = from_var(&var)?;
        if asked != system {
            return Err(DropletError::Edition(format!(
                "{EDITION_VAR}={asked} differs from the system edition {system} \
                 ({EDITION_FILE}): nothing is installed"
            )));
        }
    }
    Ok(system)
}

fn reading_at(root: &Path, trust: &Trust, var: Option<OsString>) -> Result<Edition, DropletError> {
    if let Some(var) = var {
        return from_var(&var);
    }
    read_file(root, trust).map_err(|reason| {
        DropletError::Edition(format!(
            "cannot read the system edition from {} ({reason}); set {EDITION_VAR} to \
             community, pro or enterprise to choose one",
            edition_path(root).display()
        ))
    })
}

fn from_var(var: &OsStr) -> Result<Edition, DropletError> {
    let text = var.to_str().ok_or_else(|| {
        DropletError::Edition(format!("{EDITION_VAR} is not valid UTF-8: refused"))
    })?;
    text.parse()
        .map_err(|e| DropletError::Edition(format!("{EDITION_VAR}: {e}")))
}

fn edition_path(root: &Path) -> PathBuf {
    let mut path = root.to_path_buf();
    path.extend(EDITION_DIRS);
    path.push(EDITION_FILE_NAME);
    path
}

/// Reads the edition file under `root`: `root` and every folder below it
/// opened from the one before without following a link and checked with
/// `trust`, then the file held, checked and read by the discovery's reader.
fn read_file(root: &Path, trust: &Trust) -> Result<Edition, String> {
    let mut walked = root.to_path_buf();
    let mut dir =
        open_dir(root).map_err(|e| format!("{}: {}", root.display(), open_issue(&e, root)))?;
    check_dir(&dir, &walked, trust)?;
    for part in EDITION_DIRS {
        walked.push(part);
        let next = at_os(&dir, OsStr::new(part));
        dir = open_dir(&next)
            .map_err(|e| format!("{}: {}", walked.display(), open_issue(&e, &next)))?;
        check_dir(&dir, &walked, trust)?;
    }
    let bytes = read_held(
        &dir,
        OsStr::new(EDITION_FILE_NAME),
        trust,
        MAX_EDITION_FILE_BYTES,
    )
    .map_err(|kind| kind.to_string())?;
    parse_os_release(&bytes)
}

fn check_dir(dir: &File, walked: &Path, trust: &Trust) -> Result<(), String> {
    let meta = dir
        .metadata()
        .map_err(|e| format!("{}: {e}", walked.display()))?;
    trust
        .check(&meta)
        .map_err(|kind| format!("{}: {kind}", walked.display()))
}

/// The edition of an os-release text: UTF-8, exactly one `VARIANT_ID=`
/// line, its value bare or in double quotes, one of the closed list.
/// Comment lines and other keys are left aside.
fn parse_os_release(bytes: &[u8]) -> Result<Edition, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "not UTF-8".to_string())?;
    let mut found = None;
    for line in text.lines().filter(|l| !l.starts_with('#')) {
        let Some(value) = line.strip_prefix(VARIANT_KEY) else {
            continue;
        };
        if found.is_some() {
            return Err("VARIANT_ID is set more than once".to_string());
        }
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        found = Some(value.parse::<Edition>().map_err(|e| e.to_string())?);
    }
    found.ok_or_else(|| "no VARIANT_ID line".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dirs::scratch;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    use tempfile::TempDir;

    /// A root with `usr/lib/hyprnux/os-release` holding `body`, every part
    /// `0755` / `0644`, owned by the user running the tests.
    fn tree(body: &[u8]) -> (TempDir, Trust) {
        let dir = scratch("edition-");
        let path = dir.path().join("usr/lib/hyprnux");
        fs::create_dir_all(&path).unwrap();
        for part in ["usr", "usr/lib", "usr/lib/hyprnux"] {
            fs::set_permissions(dir.path().join(part), Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(path.join("os-release"), body).unwrap();
        fs::set_permissions(path.join("os-release"), Permissions::from_mode(0o644)).unwrap();
        let uid = fs::metadata(dir.path()).unwrap().uid();
        (dir, Trust { owners: vec![uid] })
    }

    fn file(dir: &TempDir) -> PathBuf {
        dir.path().join("usr/lib/hyprnux/os-release")
    }

    fn read(dir: &TempDir, trust: &Trust) -> Result<Edition, String> {
        read_file(dir.path(), trust)
    }

    // T76: the closed list, nothing else.
    #[test]
    fn test_t76_closed_list() {
        for good in Edition::ALL {
            assert_eq!(good.as_str().parse::<Edition>().unwrap(), good);
        }
        for bad in ["Pro", "pro ", " pro", "x", "", "core", "PRO"] {
            let error = bad.parse::<Edition>().unwrap_err().to_string();
            assert_eq!(
                error,
                format!("unknown edition '{bad}': expected community, pro or enterprise")
            );
        }
    }

    // T82: the file read as installed, bare or quoted, comments aside.
    #[test]
    fn test_t82_file_read() {
        for (body, edition) in [
            (&b"NAME=Hyprnux\nVARIANT_ID=pro\n"[..], Edition::Pro),
            (
                b"# c\nVARIANT_ID=\"enterprise\"\nID=hyprnux\n",
                Edition::Enterprise,
            ),
            (b"VARIANT_ID=community", Edition::Community),
        ] {
            let (dir, trust) = tree(body);
            assert_eq!(read(&dir, &trust).unwrap(), edition);
        }
    }

    // T82: every bad content is refused, with why.
    #[test]
    fn test_t82_bad_content_refused() {
        for (body, why) in [
            (&b"NAME=Hyprnux\n"[..], "no VARIANT_ID line"),
            (b"VARIANT_ID=pro\nVARIANT_ID=pro\n", "more than once"),
            (b"VARIANT_ID=core\n", "unknown edition 'core'"),
            (b"VARIANT_ID=Pro\n", "unknown edition 'Pro'"),
            (b"VARIANT_ID='pro'\n", "unknown edition ''pro''"),
            (b"VARIANT_ID=\xff\n", "not UTF-8"),
            (b"#VARIANT_ID=pro\n", "no VARIANT_ID line"),
        ] {
            let (dir, trust) = tree(body);
            let error = read(&dir, &trust).unwrap_err();
            assert!(error.contains(why), "{error}");
        }
    }

    // T82: a file of 4097 bytes is refused; 4096 is read.
    #[test]
    fn test_t82_size_bound() {
        let mut body = b"VARIANT_ID=pro\n".to_vec();
        body.resize(MAX_EDITION_FILE_BYTES as usize, b'#');
        let (dir, trust) = tree(&body);
        assert_eq!(read(&dir, &trust).unwrap(), Edition::Pro);
        body.push(b'#');
        let (dir, trust) = tree(&body);
        assert!(read(&dir, &trust).unwrap_err().contains("larger than 4096"));
    }

    // T82: absent, a link, writable by others, another owner, a folder
    // writable by others or a link on the way: refused.
    #[test]
    fn test_t82_file_and_folders_checked() {
        let (dir, trust) = tree(b"VARIANT_ID=pro\n");
        fs::remove_file(file(&dir)).unwrap();
        assert!(read(&dir, &trust).is_err(), "absent");

        let (dir, trust) = tree(b"VARIANT_ID=pro\n");
        fs::write(dir.path().join("other"), b"VARIANT_ID=pro\n").unwrap();
        fs::remove_file(file(&dir)).unwrap();
        symlink(dir.path().join("other"), file(&dir)).unwrap();
        assert!(read(&dir, &trust).unwrap_err().contains("symbolic link"));

        let (dir, trust) = tree(b"VARIANT_ID=pro\n");
        fs::set_permissions(file(&dir), Permissions::from_mode(0o664)).unwrap();
        assert!(read(&dir, &trust).unwrap_err().contains("writable"));

        let (dir, _) = tree(b"VARIANT_ID=pro\n");
        let root_only = Trust::root_only();
        assert!(read(&dir, &root_only).unwrap_err().contains("not trusted"));

        let (dir, trust) = tree(b"VARIANT_ID=pro\n");
        fs::set_permissions(dir.path().join("usr/lib"), Permissions::from_mode(0o775)).unwrap();
        let error = read(&dir, &trust).unwrap_err();
        assert!(
            error.contains("usr/lib:") && error.contains("writable"),
            "{error}"
        );

        let (dir, trust) = tree(b"VARIANT_ID=pro\n");
        fs::rename(dir.path().join("usr/lib"), dir.path().join("usr/real")).unwrap();
        symlink("real", dir.path().join("usr/lib")).unwrap();
        let error = read(&dir, &trust).unwrap_err();
        assert!(error.contains("symbolic link"), "{error}");
    }

    // T82: the real install takes the file; the variable is never its
    // source, and a variable that differs refuses the install.
    #[test]
    fn test_t82_real_install_file_first_variable_must_agree() {
        let (dir, trust) = tree(b"VARIANT_ID=pro\n");
        assert_eq!(
            real_install_at(dir.path(), &trust, None).unwrap(),
            Edition::Pro
        );
        assert_eq!(
            real_install_at(dir.path(), &trust, Some("pro".into())).unwrap(),
            Edition::Pro
        );
        let error = real_install_at(dir.path(), &trust, Some("enterprise".into()))
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "HYPRNUX_EDITION=enterprise differs from the system edition pro \
             (/usr/lib/hyprnux/os-release): nothing is installed"
        );
        // T76 in the real install: a bad value is refused too.
        let error = real_install_at(dir.path(), &trust, Some("Pro".into()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown edition 'Pro'"), "{error}");

        fs::remove_file(file(&dir)).unwrap();
        for var in [None, Some(OsString::from("pro"))] {
            let error = real_install_at(dir.path(), &trust, var)
                .unwrap_err()
                .to_string();
            assert!(
                error
                    .starts_with("cannot read the system edition from /usr/lib/hyprnux/os-release")
                    && error.ends_with("nothing is installed"),
                "{error}"
            );
        }
    }

    // T76: the read-only commands take the variable first, refuse a bad
    // value, else read the file, else fail; never community in silence.
    #[test]
    fn test_t76_reading_variable_then_file_never_a_default() {
        let (dir, trust) = tree(b"VARIANT_ID=enterprise\n");
        assert_eq!(
            reading_at(dir.path(), &trust, Some("pro".into())).unwrap(),
            Edition::Pro
        );
        assert_eq!(
            reading_at(dir.path(), &trust, None).unwrap(),
            Edition::Enterprise
        );
        for bad in ["Pro", "pro ", "x"] {
            let error = reading_at(dir.path(), &trust, Some(bad.into()))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("unknown edition '{bad}'")),
                "{error}"
            );
        }
        fs::remove_file(file(&dir)).unwrap();
        let error = reading_at(dir.path(), &trust, None)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("cannot read the system edition from"),
            "{error}"
        );
        assert!(error.contains("set HYPRNUX_EDITION"), "{error}");
    }

    // The serde names are the closed list (used by `conditions.edition`).
    #[test]
    fn test_serde_names_are_the_closed_list() {
        for edition in Edition::ALL {
            let yaml = serde_yaml::to_string(&edition).unwrap();
            assert_eq!(yaml.trim(), edition.as_str());
            let back: Edition = serde_yaml::from_str(edition.as_str()).unwrap();
            assert_eq!(back, edition);
        }
        assert!(serde_yaml::from_str::<Edition>("core").is_err());
    }
}

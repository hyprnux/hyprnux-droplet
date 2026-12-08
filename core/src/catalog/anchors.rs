//! The trust anchors of the catalogue.
//!
//! An anchor is a keyring (the public keys that may sign an index) with its
//! fingerprint file (the signing subkey and primary key pairs that are
//! allowed to). The keyring alone never decides who may sign: the pairs do.
//!
//! Two places hold anchors, both read the way root reads them:
//!
//! - `/usr/share/hyprnux/droplet-keys/`, shipped by a signed package: the
//!   official pair `droplet-catalog.gpg` and `droplet-catalog.fpr`, and
//!   `droplet-catalog.floor`, the series of the last index published when
//!   the package was built;
//! - `/etc/hyprnux/droplet-keys.d/`, written by an administrator, never by
//!   a package: pairs `NAME.gpg` and `NAME.fpr`, to sign a catalogue of
//!   their own.
//!
//! Every folder from the root prefix down and every file must belong to an
//! accepted owner and have no group or other write bit; no link is ever
//! followed; every read is bounded. A pair that cannot be read is ignored
//! and named, never half used, and never an error: a missing or broken
//! anchor closes the catalogue, it does not stop the droplets of the
//! package. No anchor at all is the state `no-anchor`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

use hyprnux_policy::attestation::{FINGERPRINTS_CAP, KEYRING_CAP};
use hyprnux_settings_attest::documents::{parse_fingerprints, AnchorKey, LocalAnchorName};

use crate::core::discovery::{at_os, open_dir, open_issue, read_held, Trust, MAX_DIR_ENTRIES};

/// The folder of the shipped anchor, under the root prefix (`/`).
pub const SHIPPED_DIR: &str = "usr/share/hyprnux/droplet-keys";
/// The folder of the local anchors, under the root prefix (`/`).
pub const LOCAL_DIR: &str = "etc/hyprnux/droplet-keys.d";
/// The keyring of the official anchor.
pub const OFFICIAL_KEYRING: &str = "droplet-catalog.gpg";
/// The fingerprint file of the official anchor.
pub const OFFICIAL_FINGERPRINTS: &str = "droplet-catalog.fpr";
/// The floor of the package: one decimal line.
pub const OFFICIAL_FLOOR: &str = "droplet-catalog.floor";
/// Suffix of the keyring of a local pair.
const KEYRING_SUFFIX: &str = ".gpg";
/// Suffix of the fingerprint file of a local pair.
const FINGERPRINTS_SUFFIX: &str = ".fpr";
/// The largest floor file read, in bytes.
pub const FLOOR_CAP: u64 = 64;
/// More local pairs than this are ignored, so that the keyrings held in
/// memory stay bounded.
pub const MAX_LOCAL_ANCHORS: usize = 16;
/// How a key fingerprint is written: 40 hex characters.
const FINGERPRINT_LEN: usize = 40;
/// What `ignored` calls the official pair.
const OFFICIAL_LABEL: &str = "hyprnux";

/// Who an anchor stands for: what an index verified by it is attributed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signer {
    /// The official anchor shipped by the keyring package.
    Hyprnux,
    /// A local pair of an administrator.
    Local(LocalAnchorName),
}

impl fmt::Display for Signer {
    /// `hyprnux`, or `local:NAME`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hyprnux => f.write_str(OFFICIAL_LABEL),
            Self::Local(name) => write!(f, "local:{name}"),
        }
    }
}

impl Signer {
    /// The signer a word names, the inverse of [`fmt::Display`]: `hyprnux`,
    /// or `local:NAME` with a name of the local grammar. The store keeps
    /// signers as words in its pointer, so it needs this to read them back
    /// without trusting what the file says.
    pub fn parse(word: &str) -> Option<Self> {
        if word == OFFICIAL_LABEL {
            return Some(Self::Hyprnux);
        }
        let name = word.strip_prefix("local:")?;
        LocalAnchorName::parse(name).ok().map(Self::Local)
    }
}

/// One anchor, read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    pub signer: Signer,
    /// The bytes of the keyring (binary OpenPGP public keys).
    pub keyring: Vec<u8>,
    /// The pairs allowed to sign, several during a rotation.
    pub keys: Vec<AnchorKey>,
}

/// A pair or a folder that was not used, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ignored {
    /// `hyprnux`, `local:NAME`, or the folder when it was the folder.
    pub pair: String,
    pub why: String,
}

/// Everything read from the two places.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Anchors {
    /// The official anchor first, then the local ones by name.
    pub anchors: Vec<Anchor>,
    /// The floor of the package: 0 when its file is missing.
    pub floor: u64,
    pub ignored: Vec<Ignored>,
}

impl Anchors {
    /// Whether nothing can verify an index: the state `no-anchor`.
    pub fn is_empty(&self) -> bool {
        self.anchors.is_empty()
    }

    fn ignore(&mut self, pair: impl Into<String>, why: impl Into<String>) {
        self.ignored.push(Ignored {
            pair: pair.into(),
            why: why.into(),
        });
    }
}

/// The anchors of the running system: every folder from `/` owned by root.
pub fn load_system() -> Anchors {
    load(Path::new("/"), &Trust::root_only())
}

/// The anchors under the root prefix `root`, every folder from `root` down
/// and every file owned by one of `trust`'s owners.
pub fn load(root: &Path, trust: &Trust) -> Anchors {
    let mut found = Anchors::default();
    load_official(root, trust, &mut found);
    load_local(root, trust, &mut found);
    found
}

fn load_official(root: &Path, trust: &Trust, found: &mut Anchors) {
    let dir = match open_chain(root, SHIPPED_DIR, trust) {
        Ok(Some(dir)) => dir,
        Ok(None) => return,
        Err(why) => return found.ignore(OFFICIAL_LABEL, why),
    };
    let names = match list_names(&dir) {
        Ok(names) => names,
        Err(why) => return found.ignore(OFFICIAL_LABEL, format!("{SHIPPED_DIR}: {why}")),
    };
    let has = |wanted: &str| {
        names
            .iter()
            .any(|name| name.as_os_str() == OsStr::new(wanted))
    };
    match (has(OFFICIAL_KEYRING), has(OFFICIAL_FINGERPRINTS)) {
        (false, false) => return,
        (true, true) => {}
        (true, false) => {
            return found.ignore(
                OFFICIAL_LABEL,
                format!("{OFFICIAL_FINGERPRINTS} is missing"),
            )
        }
        (false, true) => {
            return found.ignore(OFFICIAL_LABEL, format!("{OFFICIAL_KEYRING} is missing"))
        }
    }
    let anchor = match read_pair(
        &dir,
        OFFICIAL_KEYRING,
        OFFICIAL_FINGERPRINTS,
        trust,
        Signer::Hyprnux,
    ) {
        Ok(anchor) => anchor,
        Err(why) => return found.ignore(OFFICIAL_LABEL, why),
    };
    let floor = if has(OFFICIAL_FLOOR) {
        match read_floor(&dir, trust) {
            Ok(floor) => floor,
            Err(why) => return found.ignore(OFFICIAL_LABEL, why),
        }
    } else {
        0
    };
    found.anchors.push(anchor);
    found.floor = floor;
}

fn load_local(root: &Path, trust: &Trust, found: &mut Anchors) {
    let folder = format!("/{LOCAL_DIR}");
    let dir = match open_chain(root, LOCAL_DIR, trust) {
        Ok(Some(dir)) => dir,
        Ok(None) => return,
        Err(why) => return found.ignore(folder, why),
    };
    let names = match list_names(&dir) {
        Ok(names) => names,
        Err(why) => return found.ignore(folder.clone(), format!("{folder}: {why}")),
    };
    // Which of the two files each name has.
    let mut pairs: BTreeMap<String, (bool, bool)> = BTreeMap::new();
    for name in &names {
        let text = name.to_string_lossy();
        if let Some(stem) = text.strip_suffix(KEYRING_SUFFIX) {
            pairs.entry(stem.to_string()).or_default().0 = true;
        } else if let Some(stem) = text.strip_suffix(FINGERPRINTS_SUFFIX) {
            pairs.entry(stem.to_string()).or_default().1 = true;
        }
    }
    let mut taken = 0;
    for (stem, (has_keyring, has_fingerprints)) in pairs {
        let label = format!("local:{stem}");
        let Ok(name) = LocalAnchorName::parse(&stem) else {
            found.ignore(label, "the name is not of ^[a-z0-9][a-z0-9-]{0,31}$");
            continue;
        };
        if !has_keyring {
            found.ignore(label, format!("{stem}{KEYRING_SUFFIX} is missing"));
            continue;
        }
        if !has_fingerprints {
            found.ignore(label, format!("{stem}{FINGERPRINTS_SUFFIX} is missing"));
            continue;
        }
        if taken >= MAX_LOCAL_ANCHORS {
            found.ignore(label, format!("more than {MAX_LOCAL_ANCHORS} local pairs"));
            continue;
        }
        let keyring = format!("{stem}{KEYRING_SUFFIX}");
        let fingerprints = format!("{stem}{FINGERPRINTS_SUFFIX}");
        match read_pair(&dir, &keyring, &fingerprints, trust, Signer::Local(name)) {
            Ok(anchor) => {
                taken += 1;
                found.anchors.push(anchor);
            }
            Err(why) => found.ignore(label, why),
        }
    }
}

/// Reads one keyring and its fingerprint file from the open folder.
fn read_pair(
    dir: &File,
    keyring: &str,
    fingerprints: &str,
    trust: &Trust,
    signer: Signer,
) -> Result<Anchor, String> {
    let keyring_bytes = read_file(dir, keyring, trust, KEYRING_CAP)?;
    if keyring_bytes.is_empty() {
        return Err(format!("{keyring} is empty"));
    }
    let fingerprint_bytes = read_file(dir, fingerprints, trust, FINGERPRINTS_CAP)?;
    let keys = parse_fpr(&fingerprint_bytes).map_err(|why| format!("{fingerprints}: {why}"))?;
    Ok(Anchor {
        signer,
        keyring: keyring_bytes,
        keys,
    })
}

fn read_floor(dir: &File, trust: &Trust) -> Result<u64, String> {
    let bytes = read_file(dir, OFFICIAL_FLOOR, trust, FLOOR_CAP)?;
    parse_floor(&bytes).map_err(|why| format!("{OFFICIAL_FLOOR}: {why}"))
}

/// The bytes of `name` in the open folder: held and checked before it is
/// opened, never through a link, at most `cap` bytes.
fn read_file(dir: &File, name: &str, trust: &Trust, cap: u64) -> Result<Vec<u8>, String> {
    read_held(dir, OsStr::new(name), trust, cap).map_err(|kind| format!("{name}: {kind}"))
}

/// A fingerprint file: one or more lines of two different uppercase
/// 40-hex fingerprints, the signing subkey then the primary key, each line
/// ended by a newline.
pub fn parse_fpr(bytes: &[u8]) -> Result<Vec<AnchorKey>, String> {
    let keys = parse_fingerprints(bytes).map_err(|error| error.to_string())?;
    let all_v4 = keys.iter().all(|key| {
        key.signing.as_str().len() == FINGERPRINT_LEN
            && key.primary.as_str().len() == FINGERPRINT_LEN
    });
    if !all_v4 {
        return Err(format!(
            "every fingerprint must be {FINGERPRINT_LEN} hex characters"
        ));
    }
    Ok(keys)
}

/// A floor file: one decimal number, with or without its final newline.
pub fn parse_floor(bytes: &[u8]) -> Result<u64, &'static str> {
    let text = std::str::from_utf8(bytes).map_err(|_| "not UTF-8")?;
    let digits = text.strip_suffix('\n').unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("not one decimal number");
    }
    digits.parse().map_err(|_| "larger than a 64-bit number")
}

/// Opens `rel` under `top` one folder at a time, from `top` itself: none
/// through a link, each checked with `trust` on its own descriptor.
/// `Ok(None)` when a folder does not exist.
fn open_chain(top: &Path, rel: &str, trust: &Trust) -> Result<Option<File>, String> {
    let mut dir =
        open_dir(top).map_err(|e| format!("{}: {}", top.display(), open_issue(&e, top)))?;
    check_folder(&dir, top, trust)?;
    let mut walked = top.to_path_buf();
    for part in rel.split('/') {
        walked.push(part);
        let next = at_os(&dir, OsStr::new(part));
        dir = match open_dir(&next) {
            Ok(opened) => opened,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {}", walked.display(), open_issue(&e, &next))),
        };
        check_folder(&dir, &walked, trust)?;
    }
    Ok(Some(dir))
}

fn check_folder(dir: &File, shown: &Path, trust: &Trust) -> Result<(), String> {
    let meta = dir
        .metadata()
        .map_err(|e| format!("{}: {e}", shown.display()))?;
    trust
        .check(&meta)
        .map_err(|kind| format!("{}: {kind}", shown.display()))
}

/// The names in the open folder, at most [`MAX_DIR_ENTRIES`].
fn list_names(dir: &File) -> Result<Vec<OsString>, String> {
    let read =
        fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())).map_err(|e| e.to_string())?;
    let mut names = Vec::new();
    for (seen, entry) in read.enumerate() {
        if seen >= MAX_DIR_ENTRIES {
            return Err(format!("more than {MAX_DIR_ENTRIES} entries"));
        }
        if let Ok(entry) = entry {
            names.push(entry.file_name());
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    use std::path::PathBuf;
    use tempfile::TempDir;

    const SIGNING: char = 'A';
    const PRIMARY: char = 'B';

    /// Test folders live under the build's target folder, never in /tmp.
    fn scratch() -> TempDir {
        let tmp = crate::test_dirs::scratch("anchors-");
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        tmp
    }

    /// The owner of the scratch folder: the only owner these tests trust.
    fn trust_of(root: &Path) -> Trust {
        Trust {
            owners: vec![fs::metadata(root).unwrap().uid()],
        }
    }

    /// Creates `rel` under `root`, every new folder with mode 0755.
    fn mkdirs(root: &Path, rel: &str) -> PathBuf {
        let mut dir = root.to_path_buf();
        for part in rel.split('/') {
            dir.push(part);
            if !dir.exists() {
                fs::create_dir(&dir).unwrap();
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        dir
    }

    /// Writes `bytes` at `root/rel` with mode 0644.
    fn put(root: &Path, rel: &str, bytes: &[u8]) -> PathBuf {
        let (parent, _) = rel.rsplit_once('/').unwrap();
        mkdirs(root, parent);
        let path = root.join(rel);
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        path
    }

    fn line(signing: char, primary: char) -> String {
        format!(
            "{} {}\n",
            signing.to_string().repeat(40),
            primary.to_string().repeat(40)
        )
    }

    fn official(root: &Path) {
        put(
            root,
            &format!("{SHIPPED_DIR}/{OFFICIAL_KEYRING}"),
            b"official-keyring",
        );
        let fpr = line(SIGNING, PRIMARY);
        put(
            root,
            &format!("{SHIPPED_DIR}/{OFFICIAL_FINGERPRINTS}"),
            fpr.as_bytes(),
        );
    }

    fn local(root: &Path, name: &str) {
        let keyring = format!("{name}-keyring");
        put(root, &format!("{LOCAL_DIR}/{name}.gpg"), keyring.as_bytes());
        let fpr = line('C', 'D');
        put(root, &format!("{LOCAL_DIR}/{name}.fpr"), fpr.as_bytes());
    }

    fn load_in(root: &Path) -> Anchors {
        load(root, &trust_of(root))
    }

    fn ignored(found: &Anchors, pair: &str) -> String {
        found
            .ignored
            .iter()
            .find(|entry| entry.pair == pair)
            .unwrap_or_else(|| panic!("{pair} is not named in {:?}", found.ignored))
            .why
            .clone()
    }

    #[test]
    fn test_official_pair_and_floor_are_read() {
        let tmp = scratch();
        official(tmp.path());
        put(
            tmp.path(),
            &format!("{SHIPPED_DIR}/{OFFICIAL_FLOOR}"),
            b"1700000000\n",
        );
        let found = load_in(tmp.path());
        assert!(found.ignored.is_empty(), "{:?}", found.ignored);
        assert_eq!(found.floor, 1_700_000_000);
        assert_eq!(found.anchors.len(), 1);
        let anchor = &found.anchors[0];
        assert_eq!(anchor.signer, Signer::Hyprnux);
        assert_eq!(anchor.keyring, b"official-keyring");
        assert_eq!(anchor.keys.len(), 1);
        assert_eq!(anchor.keys[0].signing.as_str(), "A".repeat(40));
        assert_eq!(anchor.keys[0].primary.as_str(), "B".repeat(40));
        assert!(!found.is_empty());
    }

    #[test]
    fn test_nothing_installed_is_no_anchor() {
        let tmp = scratch();
        let found = load_in(tmp.path());
        assert!(found.is_empty());
        assert!(found.ignored.is_empty());
        assert_eq!(found.floor, 0);
    }

    #[test]
    fn test_missing_floor_is_zero() {
        let tmp = scratch();
        official(tmp.path());
        let found = load_in(tmp.path());
        assert_eq!(found.anchors.len(), 1);
        assert_eq!(found.floor, 0);
        assert!(found.ignored.is_empty());
    }

    #[test]
    fn test_floor_that_cannot_be_read_closes_the_official_pair() {
        for bad in ["12x\n", "", "\n", "-1\n", "1.5\n", "99999999999999999999\n"] {
            let tmp = scratch();
            official(tmp.path());
            put(
                tmp.path(),
                &format!("{SHIPPED_DIR}/{OFFICIAL_FLOOR}"),
                bad.as_bytes(),
            );
            let found = load_in(tmp.path());
            assert!(found.is_empty(), "{bad:?}");
            assert!(
                ignored(&found, "hyprnux").contains(OFFICIAL_FLOOR),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn test_floor_is_one_decimal_number() {
        assert_eq!(parse_floor(b"0\n"), Ok(0));
        assert_eq!(parse_floor(b"42"), Ok(42));
        assert_eq!(parse_floor(b"007\n"), Ok(7));
        assert_eq!(parse_floor(b"18446744073709551615\n"), Ok(u64::MAX));
        for bad in [
            &b"18446744073709551616"[..],
            b" 1",
            b"1\n\n",
            b"1 \n",
            b"0x10",
            b"\xff",
            b"",
        ] {
            assert!(parse_floor(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn test_fingerprint_line_is_two_uppercase_40_hex_fingerprints() {
        let keys = parse_fpr(format!("{}{}", line('A', 'B'), line('C', 'D')).as_bytes()).unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[1].signing.as_str(), "C".repeat(40));
        assert_eq!(keys[1].primary.as_str(), "D".repeat(40));
        let a = "A".repeat(40);
        let b = "B".repeat(40);
        for bad in [
            String::new(),
            "\n".to_string(),
            format!("{a} {b}"),
            format!("{a}\n"),
            format!("{a} {b} {a}\n"),
            format!("{a} {a}\n"),
            format!("{} {b}\n", "a".repeat(40)),
            format!("{} {b}\n", &a[..39]),
            format!("{} {}\n", "A".repeat(64), "B".repeat(64)),
            format!("{a}  {b}\n"),
            format!("{a} {b}\r\n"),
            format!("{a} {b}\n\n"),
        ] {
            assert!(parse_fpr(bad.as_bytes()).is_err(), "{bad:?}");
        }
        assert!(parse_fpr(b"\xff\n").is_err());
    }

    #[test]
    fn test_rotation_lists_two_pairs() {
        let tmp = scratch();
        official(tmp.path());
        let both = format!("{}{}", line('A', 'B'), line('E', 'B'));
        put(
            tmp.path(),
            &format!("{SHIPPED_DIR}/{OFFICIAL_FINGERPRINTS}"),
            both.as_bytes(),
        );
        let found = load_in(tmp.path());
        assert_eq!(found.anchors[0].keys.len(), 2);
    }

    #[test]
    fn test_local_pairs_come_after_the_official_one_by_name() {
        let tmp = scratch();
        local(tmp.path(), "lab-2");
        local(tmp.path(), "dev");
        official(tmp.path());
        let found = load_in(tmp.path());
        assert!(found.ignored.is_empty(), "{:?}", found.ignored);
        let signers: Vec<String> = found.anchors.iter().map(|a| a.signer.to_string()).collect();
        assert_eq!(signers, ["hyprnux", "local:dev", "local:lab-2"]);
        assert_eq!(found.anchors[1].keyring, b"dev-keyring");
        assert_eq!(found.anchors[1].keys[0].signing.as_str(), "C".repeat(40));
    }

    #[test]
    fn test_local_pair_with_a_bad_name_is_ignored_and_named() {
        let tmp = scratch();
        let long = "a".repeat(33);
        let bad = ["Bad", "-lead", "under_score", "dot.name", long.as_str()];
        for name in bad {
            local(tmp.path(), name);
        }
        local(tmp.path(), "good");
        let found = load_in(tmp.path());
        assert_eq!(found.anchors.len(), 1);
        assert_eq!(found.anchors[0].signer.to_string(), "local:good");
        for name in bad {
            assert!(ignored(&found, &format!("local:{name}")).contains("name"));
        }
        let longest = "a".repeat(32);
        local(tmp.path(), &longest);
        let found = load_in(tmp.path());
        assert_eq!(found.anchors.len(), 2);
    }

    #[test]
    fn test_pair_with_one_file_is_ignored() {
        let tmp = scratch();
        put(tmp.path(), &format!("{LOCAL_DIR}/only-key.gpg"), b"key");
        let fpr = line('C', 'D');
        put(
            tmp.path(),
            &format!("{LOCAL_DIR}/only-fpr.fpr"),
            fpr.as_bytes(),
        );
        put(tmp.path(), &format!("{LOCAL_DIR}/README"), b"not a pair");
        let found = load_in(tmp.path());
        assert!(found.is_empty());
        assert!(ignored(&found, "local:only-key").contains("only-key.fpr is missing"));
        assert!(ignored(&found, "local:only-fpr").contains("only-fpr.gpg is missing"));
        assert_eq!(found.ignored.len(), 2);

        put(
            tmp.path(),
            &format!("{SHIPPED_DIR}/{OFFICIAL_KEYRING}"),
            b"key",
        );
        let found = load_in(tmp.path());
        assert!(ignored(&found, "hyprnux").contains(OFFICIAL_FINGERPRINTS));
    }

    #[test]
    fn test_unusable_fingerprint_file_ignores_the_pair() {
        let tmp = scratch();
        local(tmp.path(), "dev");
        put(
            tmp.path(),
            &format!("{LOCAL_DIR}/dev.fpr"),
            b"not fingerprints\n",
        );
        local(tmp.path(), "ok");
        let found = load_in(tmp.path());
        assert_eq!(found.anchors.len(), 1);
        assert!(ignored(&found, "local:dev").contains("dev.fpr"));
    }

    #[test]
    fn test_empty_keyring_ignores_the_pair() {
        let tmp = scratch();
        local(tmp.path(), "dev");
        put(tmp.path(), &format!("{LOCAL_DIR}/dev.gpg"), b"");
        let found = load_in(tmp.path());
        assert!(found.is_empty());
        assert!(ignored(&found, "local:dev").contains("empty"));
    }

    #[test]
    fn test_files_over_their_cap_are_ignored() {
        let tmp = scratch();
        local(tmp.path(), "big-key");
        put(
            tmp.path(),
            &format!("{LOCAL_DIR}/big-key.gpg"),
            &vec![1; KEYRING_CAP as usize + 1],
        );
        local(tmp.path(), "big-fpr");
        let long = line('C', 'D').repeat(FINGERPRINTS_CAP as usize / 82 + 1);
        put(
            tmp.path(),
            &format!("{LOCAL_DIR}/big-fpr.fpr"),
            long.as_bytes(),
        );
        local(tmp.path(), "fits");
        put(
            tmp.path(),
            &format!("{LOCAL_DIR}/fits.gpg"),
            &vec![1; KEYRING_CAP as usize],
        );
        let found = load_in(tmp.path());
        assert_eq!(found.anchors.len(), 1);
        assert!(ignored(&found, "local:big-key").contains("larger than"));
        assert!(ignored(&found, "local:big-fpr").contains("larger than"));
    }

    #[test]
    fn test_only_so_many_local_pairs_are_taken() {
        let tmp = scratch();
        for n in 0..=MAX_LOCAL_ANCHORS {
            local(tmp.path(), &format!("k{n:02}"));
        }
        let found = load_in(tmp.path());
        assert_eq!(found.anchors.len(), MAX_LOCAL_ANCHORS);
        assert!(ignored(&found, &format!("local:k{MAX_LOCAL_ANCHORS}")).contains("more than"));
    }

    #[test]
    fn test_linked_file_is_not_followed() {
        let tmp = scratch();
        let target = put(tmp.path(), "elsewhere/key.bin", b"key");
        local(tmp.path(), "dev");
        let link = tmp.path().join(LOCAL_DIR).join("dev.gpg");
        fs::remove_file(&link).unwrap();
        symlink(&target, &link).unwrap();
        local(tmp.path(), "ok");
        let found = load_in(tmp.path());
        assert_eq!(found.anchors.len(), 1);
        assert!(ignored(&found, "local:dev").contains("symbolic link"));

        official(tmp.path());
        let fpr = tmp.path().join(SHIPPED_DIR).join(OFFICIAL_FINGERPRINTS);
        fs::remove_file(&fpr).unwrap();
        symlink(&target, &fpr).unwrap();
        let found = load_in(tmp.path());
        assert!(ignored(&found, "hyprnux").contains("symbolic link"));
        assert_eq!(found.anchors.len(), 1);
    }

    #[test]
    fn test_linked_folder_is_not_followed() {
        let tmp = scratch();
        let real = mkdirs(tmp.path(), "real-keys");
        local(&real, "dev");
        mkdirs(tmp.path(), "etc/hyprnux");
        symlink(real.join(LOCAL_DIR), tmp.path().join(LOCAL_DIR)).unwrap();
        let found = load_in(tmp.path());
        assert!(found.is_empty());
        assert!(ignored(&found, &format!("/{LOCAL_DIR}")).contains("symbolic link"));
    }

    #[test]
    fn test_linked_folder_above_the_anchor_is_not_followed() {
        let tmp = scratch();
        let real = mkdirs(tmp.path(), "real-usr");
        official(&real);
        symlink(real.join("usr"), tmp.path().join("usr")).unwrap();
        let found = load_in(tmp.path());
        assert!(found.is_empty());
        assert!(ignored(&found, "hyprnux").contains("symbolic link"));
    }

    #[test]
    fn test_file_that_is_not_regular_is_ignored() {
        let tmp = scratch();
        local(tmp.path(), "dev");
        let path = tmp.path().join(LOCAL_DIR).join("dev.gpg");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let found = load_in(tmp.path());
        assert!(found.is_empty());
        assert!(ignored(&found, "local:dev").contains("not a regular file"));
    }

    #[test]
    fn test_file_writable_by_group_or_others_is_ignored() {
        for mode in [0o664, 0o646, 0o666] {
            let tmp = scratch();
            local(tmp.path(), "dev");
            local(tmp.path(), "ok");
            let path = tmp.path().join(LOCAL_DIR).join("dev.fpr");
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            let found = load_in(tmp.path());
            assert_eq!(found.anchors.len(), 1, "{mode:o}");
            assert!(
                ignored(&found, "local:dev").contains("writable"),
                "{mode:o}"
            );
        }
    }

    #[test]
    fn test_folder_writable_by_group_or_others_closes_the_anchor() {
        for mode in [0o775, 0o757] {
            let tmp = scratch();
            official(tmp.path());
            local(tmp.path(), "dev");
            let shipped = tmp.path().join(SHIPPED_DIR);
            fs::set_permissions(&shipped, fs::Permissions::from_mode(mode)).unwrap();
            let local_dir = tmp.path().join(LOCAL_DIR);
            fs::set_permissions(&local_dir, fs::Permissions::from_mode(mode)).unwrap();
            let found = load_in(tmp.path());
            assert!(found.is_empty(), "{mode:o}");
            assert!(ignored(&found, "hyprnux").contains("writable"), "{mode:o}");
            let folder = format!("/{LOCAL_DIR}");
            assert!(ignored(&found, &folder).contains("writable"), "{mode:o}");
        }
    }

    #[test]
    fn test_folder_above_the_anchor_writable_by_group_closes_it() {
        let tmp = scratch();
        official(tmp.path());
        let usr = tmp.path().join("usr");
        fs::set_permissions(&usr, fs::Permissions::from_mode(0o775)).unwrap();
        let found = load_in(tmp.path());
        assert!(found.is_empty());
        assert!(ignored(&found, "hyprnux").contains("writable"));
    }

    #[test]
    fn test_root_prefix_that_is_writable_closes_both_places() {
        let tmp = scratch();
        official(tmp.path());
        local(tmp.path(), "dev");
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o775)).unwrap();
        let found = load(tmp.path(), &trust_of(tmp.path()));
        assert!(found.is_empty());
        assert_eq!(found.ignored.len(), 2);
    }

    #[test]
    fn test_other_owner_closes_everything() {
        let tmp = scratch();
        official(tmp.path());
        local(tmp.path(), "dev");
        let stranger = fs::metadata(tmp.path()).unwrap().uid().wrapping_add(1);
        let found = load(
            tmp.path(),
            &Trust {
                owners: vec![stranger],
            },
        );
        assert!(found.is_empty());
        assert!(ignored(&found, "hyprnux").contains("not trusted"));
        assert!(ignored(&found, &format!("/{LOCAL_DIR}")).contains("not trusted"));
    }

    #[test]
    fn test_system_root_is_checked_for_root_only() {
        // The scratch folder is not owned by root unless the tests run as
        // root: then it stands for the real thing and is read.
        let tmp = scratch();
        official(tmp.path());
        let found = load(tmp.path(), &Trust::root_only());
        // SAFETY: geteuid has no precondition and cannot fail.
        let root = unsafe { libc::geteuid() } == 0;
        assert_eq!(found.anchors.len(), usize::from(root));
        // Both places fail at their root prefix when it is not root's.
        assert_eq!(found.ignored.len(), if root { 0 } else { 2 });
    }

    #[test]
    fn test_signer_words() {
        assert_eq!(Signer::Hyprnux.to_string(), "hyprnux");
        let name = LocalAnchorName::parse("dev-1").unwrap();
        assert_eq!(Signer::Local(name).to_string(), "local:dev-1");
    }

    #[test]
    fn test_signer_words_read_back() {
        for word in ["hyprnux", "local:dev", "local:dev-1", "local:0"] {
            assert_eq!(Signer::parse(word).unwrap().to_string(), word);
        }
        for bad in [
            "",
            "Hyprnux",
            "local:",
            "local:Dev",
            "local:-x",
            "local:a b",
            "local",
            "other:dev",
            "hyprnux ",
        ] {
            assert_eq!(Signer::parse(bad), None, "{bad:?}");
        }
    }
}

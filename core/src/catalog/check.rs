//! Checking a publication folder the way a machine will.
//!
//! The steps, in this order, each refusing before the next one runs:
//!
//! 1. `v1/latest`, read by its grammar: it only names the series to check,
//!    and is never trusted for anything else;
//! 2. the index of the series and its detached signature, verified against
//!    the anchors by [`verify_index`]: signature, size, canonical form,
//!    fields, rules, and dates at the time the caller gives;
//! 3. the series the index carries, which must be the one its file name
//!    says, and which must not be below the floor of the anchors;
//! 4. every manifest the index names and every file the manifests name,
//!    each read by its digest, which must be the one in its name, and of the
//!    size the manifest says.
//!
//! The anchors come from the system folders by default; a caller that is
//! about to ship an anchor points at a root prefix of its own, with the
//! owners it trusts. The only process that can run is `gpgv`, through the
//! runner the caller gives: [`SystemGpgv`] in the command line, a fake in
//! tests. Nothing is written.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use hyprnux_policy::attestation::GpgvRunner;
pub use hyprnux_policy::attestation::SystemGpgv;
use hyprnux_settings_attest::documents::SIGNATURE_CAP;
use hyprnux_settings_attest::ids::UnixTime;
use hyprnux_settings_attest::Digest;
use thiserror::Error;

use super::anchors::{self, Anchors, Signer};
use super::index::{parse_manifest, MAX_INDEX_BYTES, MAX_MANIFEST_BYTES};
use super::layout::{
    index_path, object_path, parse_latest, read_file, signature_path, FileError, LATEST_PATH,
    MAX_LATEST_BYTES,
};
use super::verify::{verify_index, Checked};
use crate::core::discovery::Trust;
use crate::core::types::DropletName;

/// Where the anchors the publication is checked against are read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnchorSource {
    /// The anchors of the running system, owned by root.
    System,
    /// The anchors under a root prefix, every folder from it down and every
    /// file owned by one of the owners of `trust`.
    Under { root: PathBuf, trust: Trust },
}

/// Reads the anchors from `source`, by the rules of [`anchors`].
pub fn load_anchors(source: &AnchorSource) -> Anchors {
    match source {
        AnchorSource::System => anchors::load_system(),
        AnchorSource::Under { root, trust } => anchors::load(root, trust),
    }
}

/// What a check is asked to do.
#[derive(Debug, Clone, Copy)]
pub struct CheckRequest<'a> {
    /// The publication folder, laid out like the catalogue branch.
    pub dir: &'a Path,
    pub anchors: &'a Anchors,
    /// The series to check; the one `latest` names when it is not given.
    pub series: Option<u64>,
    /// The time now, for the dates of the index.
    pub now: UnixTime,
}

/// What a publication that passed the check holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub serial: u64,
    /// The anchor that signed the index.
    pub signer: Signer,
    /// Versions listed, every droplet together.
    pub versions: usize,
    /// Distinct manifests and files read back and found whole.
    pub objects: usize,
}

/// Why a publication did not pass the check.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CheckError {
    /// No anchor can verify an index; the text names the pairs that were
    /// set aside, when there are some.
    #[error("{0}")]
    NoAnchor(String),
    /// A file of the publication could not be read.
    #[error("{path}: {why}")]
    File { path: String, why: String },
    /// `latest` is not a series line.
    #[error("latest is not a series line: {0}")]
    BadLatest(&'static str),
    /// The index does not verify.
    #[error("the index of series {serial} does not verify: {reason}: {detail}")]
    Index {
        serial: u64,
        reason: &'static str,
        detail: String,
    },
    /// The index verifies, but is out of its dates.
    #[error("the index of series {serial} is stale: {reason}")]
    Stale { serial: u64, reason: &'static str },
    /// The file of a series carries another series.
    #[error("the index file of series {expected} carries series {found}")]
    SerialMismatch { expected: u64, found: u64 },
    /// The series is under the floor of the anchors: a machine refuses it.
    #[error("series {serial} is below the floor {floor} of the anchors")]
    BelowFloor { serial: u64, floor: u64 },
    /// An object the index or a manifest names is not in the publication.
    #[error("the object {0} is missing")]
    MissingObject(String),
    /// An object that is not what its name says.
    #[error("the object {digest} is refused: {why}")]
    BadObject { digest: String, why: String },
}

fn file_error(rel: &str, error: FileError) -> CheckError {
    CheckError::File {
        path: rel.to_string(),
        why: error.to_string(),
    }
}

/// The text of [`CheckError::NoAnchor`]: the pairs that were set aside tell
/// why a folder that was meant to hold an anchor does not.
fn no_anchor(anchors: &Anchors) -> CheckError {
    let ignored: Vec<String> = anchors
        .ignored
        .iter()
        .map(|set_aside| format!("{}: {}", set_aside.pair, set_aside.why))
        .collect();
    let mut text = "no anchor to verify the index against".to_string();
    if !ignored.is_empty() {
        text.push_str(&format!(" ({})", ignored.join("; ")));
    }
    CheckError::NoAnchor(text)
}

/// Checks the publication in `request.dir` with `runner`.
pub fn check_publication(
    runner: &dyn GpgvRunner,
    request: &CheckRequest<'_>,
) -> Result<Report, CheckError> {
    let dir = request.dir;
    let latest =
        read_file(dir, LATEST_PATH, MAX_LATEST_BYTES).map_err(|e| file_error(LATEST_PATH, e))?;
    let latest = parse_latest(&latest).map_err(CheckError::BadLatest)?;
    let serial = request.series.unwrap_or(latest);
    let index_rel = index_path(serial);
    let signature_rel = signature_path(serial);
    let index = read_file(dir, &index_rel, MAX_INDEX_BYTES as u64)
        .map_err(|e| file_error(&index_rel, e))?;
    let signature = read_file(dir, &signature_rel, SIGNATURE_CAP as u64)
        .map_err(|e| file_error(&signature_rel, e))?;
    let signed = match verify_index(runner, request.anchors, &index, &signature, request.now) {
        Checked::NoAnchor => return Err(no_anchor(request.anchors)),
        Checked::Invalid { reason, detail } => {
            return Err(CheckError::Index {
                serial,
                reason: reason.as_str(),
                detail,
            });
        }
        Checked::Stale { why, .. } => {
            return Err(CheckError::Stale {
                serial,
                reason: why.as_str(),
            });
        }
        Checked::Verified(signed) => signed,
    };
    if signed.index.serial != serial {
        return Err(CheckError::SerialMismatch {
            expected: serial,
            found: signed.index.serial,
        });
    }
    let floor = request.anchors.floor;
    if serial < floor {
        return Err(CheckError::BelowFloor { serial, floor });
    }
    let mut seen: HashSet<Digest> = HashSet::new();
    let mut versions = 0;
    for droplet in &signed.index.droplets {
        for entry in &droplet.versions {
            versions += 1;
            check_version(
                dir,
                &droplet.name,
                entry.version,
                &entry.manifest,
                &mut seen,
            )?;
        }
    }
    Ok(Report {
        serial,
        signer: signed.signer,
        versions,
        objects: seen.len(),
    })
}

/// The object named `digest`: there, whole, and at most `max` bytes.
fn read_object(dir: &Path, digest: &Digest, max: u64) -> Result<Vec<u8>, CheckError> {
    let bad = |why: String| CheckError::BadObject {
        digest: digest.to_string(),
        why,
    };
    let bytes = match read_file(dir, &object_path(digest), max) {
        Ok(bytes) => bytes,
        Err(FileError::Missing) => return Err(CheckError::MissingObject(digest.to_string())),
        Err(other) => return Err(bad(other.to_string())),
    };
    let found = Digest::of(&bytes);
    if found != *digest {
        return Err(bad(format!("its bytes hash to {found}")));
    }
    Ok(bytes)
}

/// One version of the index: its manifest, and each file the manifest
/// lists. A file already read for another version is not read again.
fn check_version(
    dir: &Path,
    name: &DropletName,
    version: u32,
    manifest: &Digest,
    seen: &mut HashSet<Digest>,
) -> Result<(), CheckError> {
    let bad = |why: String| CheckError::BadObject {
        digest: manifest.to_string(),
        why,
    };
    let bytes = read_object(dir, manifest, MAX_MANIFEST_BYTES as u64)?;
    let listed = parse_manifest(&bytes).map_err(|e| bad(e.to_string()))?;
    if listed.name != *name || listed.version != version {
        return Err(bad(format!(
            "it is the manifest of {} {}, and the index lists it for {name} {version}",
            listed.name, listed.version
        )));
    }
    seen.insert(manifest.clone());
    for file in &listed.files {
        if seen.contains(&file.sha256) {
            continue;
        }
        let bytes = read_object(dir, &file.sha256, file.size)?;
        if bytes.len() as u64 != file.size {
            return Err(CheckError::BadObject {
                digest: file.sha256.to_string(),
                why: format!(
                    "it holds {} bytes, and the manifest of {name} {version} says {}",
                    bytes.len(),
                    file.size
                ),
            });
        }
        seen.insert(file.sha256.clone());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::anchors::Anchor;
    use crate::catalog::build::test_support::{build_in, mkdirs, put, ship, T0};
    use crate::catalog::layout::OBJECTS_DIR;
    use hyprnux_policy::attestation::{GpgvError, GpgvOutput, GpgvRequest};
    use hyprnux_settings_attest::documents::AnchorKey;
    use hyprnux_settings_attest::ids::{Fingerprint, DAY_SECONDS};
    use hyprnux_settings_attest::to_canonical;
    use serde_json::{json, Value};
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use tempfile::TempDir;

    /// One binary signature packet, as far as the toolkit checks before it
    /// runs `gpgv`.
    const SIGNATURE: [u8; 5] = [0x88, 0x03, 1, 2, 3];

    fn scratch() -> TempDir {
        crate::test_dirs::scratch("catalog-check-")
    }

    fn fingerprint(digit: char) -> Fingerprint {
        Fingerprint::parse(&digit.to_string().repeat(40)).unwrap()
    }

    fn key() -> AnchorKey {
        AnchorKey {
            signing: fingerprint('A'),
            primary: fingerprint('B'),
        }
    }

    /// The official anchor, listing the pair (A, B).
    fn anchors() -> Anchors {
        Anchors {
            anchors: vec![Anchor {
                signer: Signer::Hyprnux,
                keyring: b"official-keyring".to_vec(),
                keys: vec![key()],
            }],
            floor: 0,
            ignored: Vec::new(),
        }
    }

    /// A `gpgv` that gives a fixed answer.
    struct FakeGpgv(Result<GpgvOutput, GpgvError>);

    impl FakeGpgv {
        /// A good signature by the pair (A, B), as `--status-fd` says it.
        fn good() -> Self {
            let status = format!(
                "[GNUPG:] NEWSIG\n[GNUPG:] GOODSIG 0123456789ABCDEF Hyprnux\n\
                 [GNUPG:] VALIDSIG {} 2026-12-07 1796000000 0 4 0 22 8 00 {}\n",
                fingerprint('A'),
                fingerprint('B')
            );
            Self(Ok(GpgvOutput {
                success: true,
                status: status.into_bytes(),
            }))
        }

        fn refusing() -> Self {
            let status = b"[GNUPG:] BADSIG 0123456789ABCDEF Hyprnux\n".to_vec();
            Self(Ok(GpgvOutput {
                success: false,
                status,
            }))
        }
    }

    impl GpgvRunner for FakeGpgv {
        fn run(&self, _: &GpgvRequest<'_>) -> Result<GpgvOutput, GpgvError> {
            self.0.clone()
        }
    }

    /// A publication of two droplets built at `T0`, with the signature file
    /// that the fake runner accepts.
    fn published(root: &Path) -> PathBuf {
        ship(root, "base", 1, &[]);
        ship(root, "app", 2, &["base"]);
        build_in(root, None, "pub", T0, &[]).unwrap();
        let dir = root.join("pub");
        let rel = signature_path(u64::try_from(T0).unwrap());
        put(&dir, &rel, &SIGNATURE);
        dir
    }

    fn request<'a>(dir: &'a Path, anchors: &'a Anchors, now: i64) -> CheckRequest<'a> {
        CheckRequest {
            dir,
            anchors,
            series: None,
            now: UnixTime(now),
        }
    }

    fn check(dir: &Path) -> Result<Report, CheckError> {
        let anchors = anchors();
        check_publication(&FakeGpgv::good(), &request(dir, &anchors, T0 + 60))
    }

    /// The objects of the publication in `dir`, by path.
    fn objects(dir: &Path) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = fs::read_dir(dir.join(OBJECTS_DIR))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        found.sort();
        found
    }

    #[test]
    fn test_built_publication_passes_the_check() {
        let tmp = scratch();
        let dir = published(tmp.path());
        let report = check(&dir).unwrap();
        assert_eq!(report.serial, u64::try_from(T0).unwrap());
        assert_eq!(report.signer, Signer::Hyprnux);
        assert_eq!(report.versions, 2);
        assert_eq!(report.objects, 4);
    }

    #[test]
    fn test_series_can_be_named_and_must_be_the_one_of_its_file() {
        let tmp = scratch();
        let root = tmp.path();
        let dir = published(root);
        let anchors = anchors();
        let named = CheckRequest {
            series: Some(u64::try_from(T0).unwrap()),
            ..request(&dir, &anchors, T0 + 60)
        };
        assert!(check_publication(&FakeGpgv::good(), &named).is_ok());
        // The file of another series that carries this index is refused.
        let later = u64::try_from(T0).unwrap() + 1;
        let index = fs::read(dir.join(index_path(u64::try_from(T0).unwrap()))).unwrap();
        put(&dir, &index_path(later), &index);
        put(&dir, &signature_path(later), &SIGNATURE);
        let wrong = CheckRequest {
            series: Some(later),
            ..named
        };
        let error = check_publication(&FakeGpgv::good(), &wrong).unwrap_err();
        let wanted = CheckError::SerialMismatch {
            expected: later,
            found: u64::try_from(T0).unwrap(),
        };
        assert_eq!(error, wanted);
        // A series that has no index is a missing file.
        let absent = CheckRequest {
            series: Some(later + 1),
            ..named
        };
        let error = check_publication(&FakeGpgv::good(), &absent).unwrap_err();
        assert!(matches!(error, CheckError::File { .. }), "{error:?}");
    }

    #[test]
    fn test_check_reads_the_anchors_of_a_given_root() {
        let tmp = scratch();
        let root = tmp.path();
        let dir = published(root);
        let shipping = mkdirs(root, "shipping");
        let folder = "usr/share/hyprnux/droplet-keys";
        let pair = format!("{} {}\n", "A".repeat(40), "B".repeat(40));
        put(
            &shipping,
            &format!("{folder}/droplet-catalog.gpg"),
            b"keyring",
        );
        put(
            &shipping,
            &format!("{folder}/droplet-catalog.fpr"),
            pair.as_bytes(),
        );
        let owner = fs::metadata(root).unwrap().uid();
        let source = AnchorSource::Under {
            root: shipping.clone(),
            trust: Trust {
                owners: vec![owner],
            },
        };
        let anchors = load_anchors(&source);
        assert_eq!(anchors.anchors.len(), 1, "{:?}", anchors.ignored);
        let ok = check_publication(&FakeGpgv::good(), &request(&dir, &anchors, T0 + 60));
        assert_eq!(ok.unwrap().signer, Signer::Hyprnux);
        // The floor the shipped anchor carries is read as well: a series
        // below it is refused.
        let floor = format!("{}\n", T0 + 1);
        put(
            &shipping,
            &format!("{folder}/droplet-catalog.floor"),
            floor.as_bytes(),
        );
        let anchors = load_anchors(&source);
        let error =
            check_publication(&FakeGpgv::good(), &request(&dir, &anchors, T0 + 60)).unwrap_err();
        let wanted = CheckError::BelowFloor {
            serial: u64::try_from(T0).unwrap(),
            floor: u64::try_from(T0 + 1).unwrap(),
        };
        assert_eq!(error, wanted);
        // A root with no anchor in it closes the check, and says why when a
        // folder was set aside.
        let nothing = AnchorSource::Under {
            root: root.join("elsewhere"),
            trust: Trust {
                owners: vec![owner],
            },
        };
        let none = load_anchors(&nothing);
        assert!(none.is_empty());
        let error =
            check_publication(&FakeGpgv::good(), &request(&dir, &none, T0 + 60)).unwrap_err();
        assert!(matches!(error, CheckError::NoAnchor(_)), "{error:?}");
        mkdirs(&shipping, "etc/hyprnux/droplet-keys.d");
        put(&shipping, "etc/hyprnux/droplet-keys.d/dev.gpg", b"keyring");
        let half = load_anchors(&source);
        assert_eq!(half.anchors.len(), 1);
        assert_eq!(half.ignored.len(), 1);
    }

    #[test]
    fn test_object_with_a_bad_digest_is_refused() {
        let tmp = scratch();
        let dir = published(tmp.path());
        for object in objects(&dir) {
            let kept = fs::read(&object).unwrap();
            fs::write(&object, b"tampered").unwrap();
            let error = check(&dir).unwrap_err();
            assert!(matches!(error, CheckError::BadObject { .. }), "{error:?}");
            fs::write(&object, kept).unwrap();
        }
        assert!(check(&dir).is_ok());
    }

    #[test]
    fn test_file_of_another_size_than_the_manifest_says_is_refused() {
        let tmp = scratch();
        let dir = published(tmp.path());
        let serial = u64::try_from(T0).unwrap();
        let index_rel = index_path(serial);
        let mut index: Value =
            serde_json::from_slice(&fs::read(dir.join(&index_rel)).unwrap()).unwrap();
        // Forge a manifest of `base` that claims one byte more for its file,
        // and point the index at it: every digest is right, only the size
        // is not what the bytes are.
        let old = index["droplets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|droplet| droplet["name"] == "base")
            .unwrap()["versions"][0]["manifest"]
            .as_str()
            .unwrap()
            .to_string();
        let old = Digest::parse(&old).unwrap();
        let mut manifest: Value =
            serde_json::from_slice(&fs::read(dir.join(object_path(&old))).unwrap()).unwrap();
        let size = manifest["files"][0]["size"].as_u64().unwrap();
        manifest["files"][0]["size"] = json!(size + 1);
        let forged = to_canonical(&manifest).unwrap();
        let digest = Digest::of(&forged);
        put(&dir, &object_path(&digest), &forged);
        for droplet in index["droplets"].as_array_mut().unwrap() {
            if droplet["name"] == "base" {
                droplet["versions"][0]["manifest"] = json!(digest.as_str());
            }
        }
        put(&dir, &index_rel, &to_canonical(&index).unwrap());
        let error = check(&dir).unwrap_err();
        assert!(matches!(error, CheckError::BadObject { .. }), "{error:?}");
    }

    #[test]
    fn test_missing_object_is_refused() {
        let tmp = scratch();
        let dir = published(tmp.path());
        for object in objects(&dir) {
            let kept = fs::read(&object).unwrap();
            fs::remove_file(&object).unwrap();
            let error = check(&dir).unwrap_err();
            let name = object.file_name().unwrap().to_string_lossy().into_owned();
            let wanted = CheckError::MissingObject(name);
            assert_eq!(error, wanted);
            put(
                &dir,
                &format!(
                    "{OBJECTS_DIR}/{}",
                    object.file_name().unwrap().to_string_lossy()
                ),
                &kept,
            );
        }
        assert!(check(&dir).is_ok());
    }

    #[test]
    fn test_latest_that_is_not_a_series_line_is_refused() {
        let tmp = scratch();
        let dir = published(tmp.path());
        for bad in [
            "abc\n",
            "",
            "179000000\n",
            "01790000000\n",
            "1790000000\n\n",
        ] {
            fs::write(dir.join(LATEST_PATH), bad).unwrap();
            let error = check(&dir).unwrap_err();
            assert!(
                matches!(error, CheckError::BadLatest(_)),
                "{bad:?}: {error:?}"
            );
        }
        fs::remove_file(dir.join(LATEST_PATH)).unwrap();
        let error = check(&dir).unwrap_err();
        assert!(
            matches!(&error, CheckError::File { why, .. } if why == "missing"),
            "{error:?}"
        );
    }

    #[test]
    fn test_bad_signature_is_refused() {
        let tmp = scratch();
        let dir = published(tmp.path());
        let anchors = anchors();
        let error = check_publication(&FakeGpgv::refusing(), &request(&dir, &anchors, T0 + 60))
            .unwrap_err();
        assert!(
            matches!(
                &error,
                CheckError::Index {
                    reason: "signature",
                    ..
                }
            ),
            "{error:?}"
        );
        // A signature file that is not one binary packet never reaches gpgv.
        put(
            &dir,
            &signature_path(u64::try_from(T0).unwrap()),
            b"-----BEGIN PGP SIGNATURE-----",
        );
        let error = check(&dir).unwrap_err();
        assert!(
            matches!(
                &error,
                CheckError::Index {
                    reason: "signature",
                    ..
                }
            ),
            "{error:?}"
        );
        // A signature file that is not there is a missing file.
        let rel = signature_path(u64::try_from(T0).unwrap());
        fs::remove_file(dir.join(&rel)).unwrap();
        let error = check(&dir).unwrap_err();
        assert!(
            matches!(&error, CheckError::File { path, .. } if *path == rel),
            "{error:?}"
        );
    }

    #[test]
    fn test_index_that_is_not_canonical_is_refused() {
        let tmp = scratch();
        let dir = published(tmp.path());
        let rel = index_path(u64::try_from(T0).unwrap());
        let mut index = fs::read(dir.join(&rel)).unwrap();
        index.push(b'\n');
        fs::write(dir.join(&rel), index).unwrap();
        let error = check(&dir).unwrap_err();
        assert!(
            matches!(
                &error,
                CheckError::Index {
                    reason: "not-canonical",
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[test]
    fn test_stale_index_and_missing_anchor_are_refused() {
        let tmp = scratch();
        let dir = published(tmp.path());
        let anchors = anchors();
        let late = T0 + 46 * DAY_SECONDS;
        let error =
            check_publication(&FakeGpgv::good(), &request(&dir, &anchors, late)).unwrap_err();
        let wanted = CheckError::Stale {
            serial: u64::try_from(T0).unwrap(),
            reason: "expired",
        };
        assert_eq!(error, wanted);
        let none = Anchors::default();
        let error =
            check_publication(&FakeGpgv::good(), &request(&dir, &none, T0 + 60)).unwrap_err();
        assert!(matches!(error, CheckError::NoAnchor(_)), "{error:?}");
    }
}

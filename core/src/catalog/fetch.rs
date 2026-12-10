//! The fetch: what runs without any privilege before admission.
//!
//! It runs as a user that owns nothing but its own folder (`FETCH_DIR` on
//! the system), asks the server for the files of a publication through
//! [`Curl`], and leaves in that folder exactly what `admit` reads:
//! `index.json`, `index.json.sig`, `objects/<sha256>` for every manifest and
//! every file, and `result`, one word of a closed list, written last.
//!
//! Nothing it did counts. `admit` reads the folder again as root and checks
//! every byte; the checks here only keep the unprivileged side from
//! downloading what is certain to be refused, and from putting an unchecked
//! name anywhere. The steps, in this order, each ending the pass at the first
//! stop with the word that says why:
//!
//! 1. the folder is emptied of whatever an earlier pass left;
//! 2. the configuration: switched off (and not forced), or unreadable, ends
//!    with `off` before anything is asked of the network. An unreadable file
//!    never falls back to the defaults here, because the source in it may be
//!    one the administrator changed;
//! 3. `latest` is read and its grammar checked before it is made a path. A
//!    series that is not above the one the store holds for the source is
//!    `unchanged`;
//! 4. the index and its signature are read and the signature is checked with
//!    the anchors of the system, so that a forged index never makes the
//!    machine download its objects: any failure is `bad-signature`;
//! 5. every manifest and every file of the versions the edition of the
//!    machine is offered, for every droplet and not only those of this
//!    hardware, is read and checked against the digest the index gives;
//! 6. the result word is written.
//!
//! It always ends by writing a word: a day without network, a server that
//! answers an error, a pass that went wrong on this side are results, not
//! failures of the unit, so that the system is never marked degraded for
//! them. The only error is a folder that cannot be written at all.

use std::collections::BTreeSet;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use hyprnux_policy::attestation::GpgvRunner;
use hyprnux_settings_attest::documents::SIGNATURE_CAP;
use hyprnux_settings_attest::ids::UnixTime;
use hyprnux_settings_attest::Digest;
use thiserror::Error;

use super::admit::{
    FetchResult, FETCH_INDEX_FILE, FETCH_OBJECTS_DIR, FETCH_SIGNATURE_FILE, RESULT_FILE,
};
use super::anchors::{Anchors, Signer};
use super::config::{CatalogConfig, DeveloperMode};
use super::curl::{Curl, Failure, Part};
use super::index::{parse_manifest, Index, MAX_INDEX_BYTES, MAX_MANIFEST_BYTES};
use super::layout::{parse_latest, MAX_LATEST_BYTES};
use super::store::{Store, MAX_STORE_BYTES};
use super::verify::{verify_index, Checked};
use crate::core::edition::Edition;

/// The most one pass downloads in all, in bytes: what the store takes at
/// most, since `admit` would refuse a larger series anyway.
pub const MAX_TOTAL_BYTES: u64 = MAX_STORE_BYTES;

/// What one fetch is given.
pub struct FetchRequest<'a> {
    /// The folder the fetch owns: [`FETCH_DIR`] on the system, a folder of
    /// their own in the tests.
    pub dir: &'a Path,
    /// The configuration, or `None` when it could not be read: the fetch
    /// then does nothing and says `off`, forced or not.
    pub config: Option<&'a CatalogConfig>,
    /// Fetch even though the automatic search is off. It never overrides a
    /// configuration that could not be read.
    pub force: bool,
    /// The store, read only: the pointer says which series the machine holds.
    pub store: &'a Store,
    /// The transfer program.
    pub curl: &'a Curl,
    /// `gpgv`: [`SystemGpgv`](super::check::SystemGpgv) in the command, a
    /// fake in the tests.
    pub runner: &'a dyn GpgvRunner,
    /// The anchors, read by the caller just before.
    pub anchors: &'a Anchors,
    /// The edition of the machine, read the way `admit` reads it, so that
    /// both agree on the objects, or `None` when it could not be read: the
    /// fetch cannot tell which versions to take then, and ends with
    /// `fetch-failed` before asking anything of the network.
    pub edition: Option<Edition>,
    /// The time now, for the dates of the index.
    pub now: UnixTime,
}

/// The fetch folder could not be emptied or written, so that not even a
/// result could be left.
#[derive(Debug, Error)]
pub enum FetchError {
    #[error("{path}: {step}: {source}")]
    Folder {
        path: String,
        step: &'static str,
        #[source]
        source: io::Error,
    },
}

/// The error of a failed step on `path`, for `map_err`.
fn failed<'a>(path: &'a Path, step: &'static str) -> impl FnOnce(io::Error) -> FetchError + 'a {
    move |source| FetchError::Folder {
        path: path.display().to_string(),
        step,
        source,
    }
}

/// The fetch folder, which only this process writes.
struct Folder<'a> {
    root: &'a Path,
}

impl Folder<'_> {
    /// Removes everything in the folder, whatever it is: a file, a folder
    /// with its content, a link (the link, never what it points at). A
    /// folder that is not there is made, `0700`.
    fn empty(&self) -> Result<(), FetchError> {
        let entries = match fs::read_dir(self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return DirBuilder::new()
                    .mode(0o700)
                    .create(self.root)
                    .map_err(failed(self.root, "making the folder"));
            }
            Err(error) => return Err(failed(self.root, "listing the folder")(error)),
        };
        for entry in entries {
            let path = entry
                .map_err(failed(self.root, "listing the folder"))?
                .path();
            let meta = fs::symlink_metadata(&path).map_err(failed(&path, "looking at it"))?;
            let gone = if meta.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            gone.map_err(failed(&path, "removing it"))?;
        }
        Ok(())
    }

    /// Makes the folder of the objects.
    fn make_objects(&self) -> io::Result<()> {
        DirBuilder::new()
            .mode(0o755)
            .create(self.root.join(FETCH_OBJECTS_DIR))
    }

    /// Writes `bytes` to the new file `name` of the folder (`name` is a
    /// fixed name, or `objects/` and a digest): never over a file, never
    /// through a link.
    fn put(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(self.root.join(name))?;
        file.write_all(bytes)
    }
}

/// What the pass downloads: the objects it has, and what is left of the
/// budget of the whole pass.
struct Session<'a> {
    curl: &'a Curl,
    config: &'a CatalogConfig,
    folder: &'a Folder<'a>,
    seen: BTreeSet<Digest>,
    left: u64,
}

impl Session<'_> {
    /// The object `digest`, at most `cap` bytes, counted against the budget.
    fn get(&mut self, digest: &Digest, cap: u64) -> Result<Vec<u8>, FetchResult> {
        // A file may not make the pass go over what is left of its budget.
        let cap = cap.min(self.left);
        let bytes = self
            .curl
            .get(self.config, &Part::Object(digest), cap)
            .map_err(stopped)?;
        self.left = self
            .left
            .checked_sub(bytes.len() as u64)
            .ok_or(FetchResult::TooLarge)?;
        Ok(bytes)
    }

    /// Whether the object is already in the folder.
    fn has(&self, digest: &Digest) -> bool {
        self.seen.contains(digest)
    }

    /// Puts the object in the folder, once. Its name is its digest, which
    /// the caller checked against the bytes.
    fn keep(&mut self, digest: &Digest, bytes: &[u8]) -> Result<(), FetchResult> {
        if self.seen.insert(digest.clone()) {
            self.folder
                .put(&format!("{FETCH_OBJECTS_DIR}/{digest}"), bytes)
                .map_err(|_| FetchResult::FetchFailed)?;
        }
        Ok(())
    }
}

/// The word of a transfer that gave no bytes.
const fn stopped(failure: Failure) -> FetchResult {
    match failure {
        Failure::HttpError => FetchResult::HttpError,
        Failure::TooLarge => FetchResult::TooLarge,
        Failure::Unreachable => FetchResult::Unreachable,
        Failure::NotStarted => FetchResult::FetchFailed,
    }
}

/// The series the machine already holds for the source it fetches from, or
/// 0 when it holds none or the store cannot be read (`admit` is the one that
/// decides then). For the official source it is the highest series ever
/// admitted from it. For a developer's catalogue it is the highest series
/// ever admitted from the local anchor the administrator named, whether it
/// is the series now current or a floor kept while another signer is, and 0
/// when no anchor is named: no local series is the one this source offers
/// then. Each signer has its own floor, the same one `admit` holds.
fn known_series(store: &Store, developer: &DeveloperMode) -> u64 {
    let pointer = store
        .open()
        .ok()
        .flatten()
        .and_then(|root| store.read_pointer(&root).ok().flatten());
    let Some(pointer) = pointer else {
        return 0;
    };
    if !developer.is_on() {
        return pointer.held_floor(&Signer::Hyprnux);
    }
    match developer.signer() {
        Some(chosen) => pointer.held_floor(&Signer::Local(chosen.clone())),
        None => 0,
    }
}

/// Runs one fetch and leaves its folder as `admit` reads it. The result is
/// the word it wrote.
pub fn fetch(request: &FetchRequest<'_>) -> Result<FetchResult, FetchError> {
    let folder = Folder { root: request.dir };
    folder.empty()?;
    let said = match decide(request, &folder) {
        Ok(()) => FetchResult::Ready,
        Err(stop) => stop,
    };
    if said != FetchResult::Ready {
        // A pass that stopped leaves no half of a publication behind.
        folder.empty()?;
    }
    let line = format!("{}\n", said.as_str());
    folder
        .put(RESULT_FILE, line.as_bytes())
        .map_err(failed(request.dir, "writing the result"))?;
    Ok(said)
}

/// Steps 2 to 5. `Ok` is a folder that is ready; `Err` is the word of the
/// stop, `unchanged` and `off` included.
fn decide(request: &FetchRequest<'_>, folder: &Folder<'_>) -> Result<(), FetchResult> {
    let Some(config) = request.config else {
        return Err(FetchResult::Off);
    };
    if !config.auto && !request.force {
        return Err(FetchResult::Off);
    }
    let Some(edition) = request.edition else {
        return Err(FetchResult::FetchFailed);
    };
    let curl = request.curl;
    let latest = curl
        .get(config, &Part::Latest, MAX_LATEST_BYTES)
        .map_err(stopped)?;
    let serial = parse_latest(&latest).map_err(|_| FetchResult::FetchFailed)?;
    if serial <= known_series(request.store, &config.developer) {
        return Err(FetchResult::Unchanged);
    }
    let index = curl
        .get(config, &Part::Index(serial), MAX_INDEX_BYTES as u64)
        .map_err(stopped)?;
    let signature = curl
        .get(config, &Part::Signature(serial), SIGNATURE_CAP as u64)
        .map_err(stopped)?;
    // The dates are `admit`'s to judge, with its own clock and its own
    // word for each: an index that is out of its dates is still the index
    // the signer made, and the signature is all this check is for.
    let signed = match verify_index(
        request.runner,
        request.anchors,
        &index,
        &signature,
        request.now,
    ) {
        Checked::Verified(signed) | Checked::Stale { signed, .. } => signed,
        Checked::NoAnchor => return Err(FetchResult::FetchFailed),
        Checked::Invalid { .. } => return Err(FetchResult::BadSignature),
    };
    if signed.index.serial != serial {
        return Err(FetchResult::FetchFailed);
    }
    let wrote = |name: &str, bytes: &[u8]| {
        folder
            .put(name, bytes)
            .map_err(|_| FetchResult::FetchFailed)
    };
    wrote(FETCH_INDEX_FILE, &index)?;
    wrote(FETCH_SIGNATURE_FILE, &signature)?;
    folder
        .make_objects()
        .map_err(|_| FetchResult::FetchFailed)?;
    let chosen = match &signed.signer {
        Signer::Hyprnux => true,
        Signer::Local(name) => config.developer.signer() == Some(name),
    };
    if !chosen {
        // `admit` ends with `local-not-chosen` before it reads any object:
        // there is nothing to gain by downloading them.
        return Ok(());
    }
    let mut session = Session {
        curl,
        config,
        folder,
        seen: BTreeSet::new(),
        left: MAX_TOTAL_BYTES,
    };
    fetch_objects(&mut session, &signed.index, edition)
}

/// Step 5: every manifest and every file of every version `edition` is
/// offered, each checked on the bytes read against its digest, its size and
/// its place in its manifest, the same checks `admit` makes again.
fn fetch_objects(
    session: &mut Session<'_>,
    index: &Index,
    edition: Edition,
) -> Result<(), FetchResult> {
    for droplet in &index.droplets {
        let offered = droplet
            .versions
            .iter()
            .filter(|entry| entry.editions.contains(&edition));
        for entry in offered {
            let held = session.get(&entry.manifest, MAX_MANIFEST_BYTES as u64)?;
            if Digest::of(&held) != entry.manifest {
                return Err(FetchResult::FetchFailed);
            }
            let manifest = parse_manifest(&held).map_err(|_| FetchResult::FetchFailed)?;
            if manifest.name != droplet.name || manifest.version != entry.version {
                return Err(FetchResult::FetchFailed);
            }
            session.keep(&entry.manifest, &held)?;
            for file in &manifest.files {
                if session.has(&file.sha256) {
                    continue;
                }
                let bytes = session.get(&file.sha256, file.size)?;
                if bytes.len() as u64 != file.size || Digest::of(&bytes) != file.sha256 {
                    return Err(FetchResult::FetchFailed);
                }
                session.keep(&file.sha256, &bytes)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::admit::test_support::{
        admitted, anchors, Bench, FakeGpgv, Staged, SIGNATURE,
    };
    use crate::catalog::admit::{admit, AdmitRequest};
    use crate::catalog::build::test_support::{put, ship, T0};
    use crate::catalog::config::test_support::config_store;
    use crate::catalog::config::SourceUrl;
    use crate::catalog::store::Outcome;
    use crate::engine::signals::serial;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::PathBuf;

    const SOURCE: &str = "https://example.test/catalog/v1/";
    const PREFIX: &str = "https://example.test/catalog/";

    fn config() -> CatalogConfig {
        CatalogConfig {
            source: SourceUrl::parse(SOURCE).unwrap(),
            ..CatalogConfig::default()
        }
    }

    /// A bench with two droplets built and served by a fake program: the
    /// first, `thing`, is the one the bench stages; `other` is not one of
    /// the hardware of any test, and its objects must still be fetched.
    struct Rig {
        bench: Bench,
        staged: Staged,
        served: PathBuf,
        program: PathBuf,
        builds: usize,
        scripts: usize,
    }

    impl Rig {
        fn new(prefix: &str) -> Self {
            let bench = Bench::new(prefix);
            ship(&bench.publisher, "other", 1, &[]);
            let staged = bench.stage(1, 10, "");
            let mut rig = Self {
                bench,
                staged,
                served: PathBuf::new(),
                program: PathBuf::new(),
                builds: 1,
                scripts: 0,
            };
            rig.serve();
            rig
        }

        /// Builds the droplet `thing` at `version`, issued `at` seconds
        /// after the first time of the tests, and serves it.
        fn restage(&mut self, version: u32, at: i64) {
            self.staged = self.bench.stage(version, at, "");
            self.builds += 1;
            self.serve();
        }

        /// Serves the last publication built: its signature is put next to
        /// the index, and the program answers the URLs under the source from
        /// its folder, with an error status for what is not there.
        fn serve(&mut self) {
            self.served = self.bench.publisher.join(format!("pub-{}", self.builds));
            put(
                &self.served,
                &format!("v1/index/{}.json.sig", self.staged.serial),
                &SIGNATURE,
            );
            let served = self.served.display().to_string();
            self.program = self.script(&format!(
                "for url; do :; done\n\
                 printf '%s\\n' \"$url\" >> '{log}'\n\
                 rel=${{url#{PREFIX}}}\n\
                 case \"$rel\" in v1/*) ;; *) exit 22 ;; esac\n\
                 [ -f '{served}'/\"$rel\" ] || exit 22\n\
                 cat '{served}'/\"$rel\"\n\
                 printf 200",
                log = self.log().display()
            ));
        }

        fn log(&self) -> PathBuf {
            self.bench.tmp.path().join("curl.log")
        }

        /// A program that runs `body`.
        fn script(&mut self, body: &str) -> PathBuf {
            self.scripts += 1;
            let path = self.bench.tmp.path().join(format!("curl-{}", self.scripts));
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        /// The URLs the program was asked for, in order.
        fn calls(&self) -> Vec<String> {
            fs::read_to_string(self.log())
                .unwrap_or_default()
                .lines()
                .map(|url| url.strip_prefix(PREFIX).unwrap().to_string())
                .collect()
        }

        fn forget_calls(&self) {
            let _ = fs::remove_file(self.log());
        }

        fn run_with(
            &self,
            program: &Path,
            runner: &dyn GpgvRunner,
            config: Option<&CatalogConfig>,
            force: bool,
            edition: Option<Edition>,
        ) -> FetchResult {
            let curl = Curl::with_program(program);
            let anchors = anchors(0);
            fetch(&FetchRequest {
                dir: self.bench.fetch.root(),
                config,
                force,
                store: &self.bench.store,
                curl: &curl,
                runner,
                anchors: &anchors,
                edition,
                now: UnixTime(T0 + 100),
            })
            .unwrap()
        }

        fn run(
            &self,
            runner: &dyn GpgvRunner,
            config: Option<&CatalogConfig>,
            force: bool,
        ) -> FetchResult {
            self.run_with(
                &self.program,
                runner,
                config,
                force,
                Some(Edition::Community),
            )
        }

        /// The fetch with the official signer and the default test
        /// configuration.
        fn go(&self) -> FetchResult {
            self.run(&FakeGpgv::official(), Some(&config()), false)
        }

        /// What the fetch wrote as its result.
        fn word(&self) -> String {
            fs::read_to_string(self.bench.fetch_path(RESULT_FILE)).unwrap()
        }

        /// The names in the fetch folder.
        fn names(&self) -> Vec<String> {
            Bench::names(self.bench.fetch.root())
        }

        /// One admission at the time of the fetch, with the official signer.
        fn admit(&self) -> Outcome {
            let anchors = anchors(0);
            let runner = FakeGpgv::official();
            admit(&self.bench.request(&runner, &anchors, T0 + 100, &[]))
                .unwrap()
                .outcome
        }

        /// The objects in the fetch folder, sorted.
        fn fetched_objects(&self) -> Vec<String> {
            Bench::names(&self.bench.fetch_path(FETCH_OBJECTS_DIR))
        }
    }

    fn digests(staged: &Staged) -> Vec<String> {
        let mut names: Vec<String> = staged.objects.iter().map(Digest::to_string).collect();
        names.sort();
        names
    }

    #[test]
    fn test_the_result_words_read_back_as_themselves() {
        for said in [
            FetchResult::Ready,
            FetchResult::Unchanged,
            FetchResult::Unreachable,
            FetchResult::HttpError,
            FetchResult::TooLarge,
            FetchResult::BadSignature,
            FetchResult::Off,
            FetchResult::FetchFailed,
        ] {
            assert_eq!(FetchResult::parse(said.as_str().as_bytes()), said);
        }
        assert_eq!(FetchResult::Ready.as_str(), "ok");
    }

    // A fetch that goes well leaves the files in the layout `admit` reads,
    // the objects of every droplet, and `result` last, and `admit` takes it.
    #[test]
    fn test_a_fetch_that_goes_well_leaves_what_admit_takes() {
        let _serial = serial();
        let rig = Rig::new("fetch-ok-");
        assert_eq!(rig.go(), FetchResult::Ready);
        assert_eq!(rig.word(), "ok\n");
        assert_eq!(
            rig.names(),
            ["index.json", "index.json.sig", "objects", "result"]
        );
        let index = fs::read(rig.bench.fetch_path(FETCH_INDEX_FILE)).unwrap();
        assert_eq!(index, rig.staged.index);
        let signature = fs::read(rig.bench.fetch_path(FETCH_SIGNATURE_FILE)).unwrap();
        assert_eq!(signature, SIGNATURE);
        // The manifest and the file of each of the two droplets.
        assert_eq!(rig.staged.objects.len(), 4);
        assert_eq!(rig.fetched_objects(), digests(&rig.staged));
        let serial = rig.staged.serial;
        let calls = rig.calls();
        assert_eq!(
            calls[..3],
            [
                "v1/latest".to_string(),
                format!("v1/index/{serial}.json"),
                format!("v1/index/{serial}.json.sig"),
            ]
        );
        assert_eq!(calls.len(), 7);
        assert!(calls[3..].iter().all(|url| url.starts_with("v1/objects/")));
        assert_eq!(rig.admit(), Outcome::Admitted);
        let root = rig.bench.store.open().unwrap().unwrap();
        let status = rig.bench.store.read_status(&root).unwrap().unwrap();
        assert_eq!(status.outcome, Outcome::Admitted);
        assert_eq!(status.serial, Some(serial));
    }

    // A series that is not above the one the store holds is `unchanged`,
    // after one request; a newer one is taken.
    #[test]
    fn test_a_series_not_above_the_admitted_one_is_unchanged() {
        let _serial = serial();
        let mut rig = Rig::new("fetch-unchanged-");
        assert_eq!(rig.go(), FetchResult::Ready);
        assert_eq!(rig.admit(), Outcome::Admitted);
        rig.forget_calls();
        assert_eq!(rig.go(), FetchResult::Unchanged);
        assert_eq!(rig.word(), "unchanged\n");
        assert_eq!(rig.names(), ["result"]);
        assert_eq!(rig.calls(), ["v1/latest"]);
        // An older series than the one held is unchanged as well.
        rig.restage(2, 5);
        rig.forget_calls();
        assert_eq!(rig.go(), FetchResult::Unchanged);
        assert_eq!(rig.calls(), ["v1/latest"]);
        // A newer one goes through.
        rig.restage(2, 100);
        rig.forget_calls();
        assert_eq!(rig.go(), FetchResult::Ready);
        assert_eq!(rig.names().len(), 4);
        assert_eq!(rig.fetched_objects(), digests(&rig.staged));
    }

    // The series known for a developer's catalogue is the current one when
    // the local anchor named for it made it, so a fetch of it is unchanged;
    // for the official source it is the official floor, which a local series
    // does not raise.
    #[test]
    fn test_the_series_known_depends_on_the_source_chosen() {
        let _serial = serial();
        let rig = Rig::new("fetch-known-");
        let runner = FakeGpgv::developer();
        let dev = DeveloperMode::named("dev").unwrap();
        let developer = CatalogConfig {
            developer: dev.clone(),
            ..config()
        };
        assert_eq!(
            rig.run(&runner, Some(&developer), false),
            FetchResult::Ready
        );
        let anchors = anchors(0);
        let request = rig.bench.request_local(&runner, &anchors, T0 + 100, &[]);
        assert_eq!(admit(&request).unwrap().outcome, Outcome::Admitted);
        rig.forget_calls();
        assert_eq!(
            rig.run(&runner, Some(&developer), false),
            FetchResult::Unchanged
        );
        assert_eq!(rig.calls(), ["v1/latest"]);
        // The same series for the official source is not held: its floor is
        // 0, and `admit` decides on the signer.
        assert_eq!(rig.run(&runner, Some(&config()), false), FetchResult::Ready);
        let store = &rig.bench.store;
        assert_eq!(known_series(store, &DeveloperMode::Off), 0);
        assert_eq!(known_series(store, &dev), rig.staged.serial);
        // Another local anchor, or none named, is not the signer of it.
        let other = DeveloperMode::named("other").unwrap();
        assert_eq!(known_series(store, &other), 0);
        assert_eq!(known_series(store, &DeveloperMode::Unnamed), 0);
        let empty = Store::new(rig.bench.tmp.path().join("none"), 0);
        assert_eq!(known_series(&empty, &DeveloperMode::Off), 0);
        assert_eq!(known_series(&empty, &dev), 0);
        // An official series admitted after it makes the local one no longer
        // current, but the floor kept for the local anchor holds.
        let held = rig.staged.serial;
        admitted(&rig.bench, 2, 100, &[]);
        assert_eq!(known_series(store, &dev), held);
        assert_eq!(known_series(store, &other), 0);
    }

    // Anything but ten digits is refused before it is made a path.
    #[test]
    fn test_a_latest_that_is_not_a_series_is_refused() {
        let _serial = serial();
        let rig = Rig::new("fetch-latest-");
        for bad in [
            &b"abc\n"[..],
            b"",
            b"179000000\n",
            b"17900000000\n",
            b"../../etc/x\n",
            b"1790000010\nextra\n",
        ] {
            put(&rig.served, "v1/latest", bad);
            rig.forget_calls();
            assert_eq!(rig.go(), FetchResult::FetchFailed, "{bad:?}");
            assert_eq!(rig.word(), "fetch-failed\n");
            assert_eq!(rig.names(), ["result"]);
            assert_eq!(rig.calls(), ["v1/latest"]);
        }
        let long = vec![b'1'; 33];
        put(&rig.served, "v1/latest", &long);
        assert_eq!(rig.go(), FetchResult::TooLarge);
    }

    // A signature that does not verify stops the pass before any object is
    // asked for, and nothing of the index stays in the folder.
    #[test]
    fn test_a_forged_index_never_makes_the_fetch_ask_for_its_objects() {
        let _serial = serial();
        let rig = Rig::new("fetch-forged-");
        let said = rig.run(&FakeGpgv::refusing(), Some(&config()), false);
        assert_eq!(said, FetchResult::BadSignature);
        assert_eq!(rig.word(), "bad-signature\n");
        assert_eq!(rig.names(), ["result"]);
        let serial = rig.staged.serial;
        assert_eq!(
            rig.calls(),
            [
                "v1/latest".to_string(),
                format!("v1/index/{serial}.json"),
                format!("v1/index/{serial}.json.sig"),
            ]
        );
        let said = rig.run(&FakeGpgv::timing_out(), Some(&config()), false);
        assert_eq!(said, FetchResult::BadSignature);
        // An index that is not an index is refused the same way.
        put(&rig.served, &format!("v1/index/{serial}.json"), b"{}");
        rig.forget_calls();
        assert_eq!(rig.go(), FetchResult::BadSignature);
        assert!(rig.calls().iter().all(|url| !url.contains("objects/")));
    }

    // The signature is the only gate: no anchor installed means the index
    // cannot be checked, and nothing is downloaded.
    #[test]
    fn test_no_anchor_ends_the_pass_before_the_objects() {
        let _serial = serial();
        let rig = Rig::new("fetch-noanchor-");
        let none = Anchors::default();
        let curl = Curl::with_program(&rig.program);
        let runner = FakeGpgv::official();
        let config = config();
        let said = fetch(&FetchRequest {
            dir: rig.bench.fetch.root(),
            config: Some(&config),
            force: false,
            store: &rig.bench.store,
            curl: &curl,
            runner: &runner,
            anchors: &none,
            edition: Some(Edition::Community),
            now: UnixTime(T0 + 100),
        })
        .unwrap();
        assert_eq!(said, FetchResult::FetchFailed);
        assert_eq!(rig.names(), ["result"]);
        assert!(rig.calls().iter().all(|url| !url.contains("objects/")));
    }

    // An object that is not what the index says ends the pass, whether it is
    // a manifest or a file, and nothing stays in the folder but the word.
    #[test]
    fn test_an_object_that_is_not_its_digest_ends_the_pass() {
        let _serial = serial();
        let rig = Rig::new("fetch-mismatch-");
        for digest in &rig.staged.objects {
            let path = rig.served.join(format!("v1/objects/{digest}"));
            let original = fs::read(&path).unwrap();
            let mut changed = original.clone();
            changed[0] ^= 1;
            put(&rig.served, &format!("v1/objects/{digest}"), &changed);
            assert_eq!(rig.go(), FetchResult::FetchFailed, "{digest}");
            assert_eq!(rig.word(), "fetch-failed\n");
            assert_eq!(rig.names(), ["result"]);
            put(&rig.served, &format!("v1/objects/{digest}"), &original);
        }
        assert_eq!(rig.go(), FetchResult::Ready);
    }

    // An object longer than the size its manifest gives is cut by the
    // transfer's own bound, and says so.
    #[test]
    fn test_a_file_longer_than_its_size_is_too_large() {
        let _serial = serial();
        let rig = Rig::new("fetch-long-");
        let digest = rig.staged.objects[0].clone();
        let mut longer = fs::read(rig.served.join(format!("v1/objects/{digest}"))).unwrap();
        longer.extend(std::iter::repeat_n(b'x', 20_000));
        put(&rig.served, &format!("v1/objects/{digest}"), &longer);
        assert_eq!(rig.go(), FetchResult::TooLarge);
        assert_eq!(rig.names(), ["result"]);
    }

    // Off, or a configuration that could not be read, asks nothing of the
    // network; `force` overrides the first and never the second.
    #[test]
    fn test_off_asks_nothing_and_force_overrides_only_the_switch() {
        let _serial = serial();
        let rig = Rig::new("fetch-off-");
        let runner = FakeGpgv::official();
        let off = CatalogConfig {
            auto: false,
            ..config()
        };
        // Leftovers of an earlier pass are gone, links and folders included.
        let fetch_root = rig.bench.fetch.root();
        symlink("/nonexistent", fetch_root.join("link")).unwrap();
        put(fetch_root, "objects/stale", b"old");
        assert_eq!(rig.run(&runner, Some(&off), false), FetchResult::Off);
        assert_eq!(rig.word(), "off\n");
        assert_eq!(rig.names(), ["result"]);
        assert!(rig.calls().is_empty());
        assert_eq!(rig.run(&runner, None, false), FetchResult::Off);
        assert_eq!(rig.run(&runner, None, true), FetchResult::Off);
        assert!(rig.calls().is_empty());
        assert_eq!(rig.run(&runner, Some(&off), true), FetchResult::Ready);
        assert_eq!(rig.fetched_objects(), digests(&rig.staged));
        assert_eq!(rig.word(), "ok\n");
    }

    // Each failure of the transfer is the word of its exit code, and the
    // fetch still ends by writing it.
    #[test]
    fn test_a_failed_transfer_is_a_word_not_a_failure() {
        let _serial = serial();
        let mut rig = Rig::new("fetch-words-");
        let runner = FakeGpgv::official();
        let config = config();
        for (body, said, word) in [
            ("exit 7", FetchResult::Unreachable, "unreachable\n"),
            ("exit 28", FetchResult::Unreachable, "unreachable\n"),
            ("exit 22", FetchResult::HttpError, "http-error\n"),
            ("exit 63", FetchResult::TooLarge, "too-large\n"),
            // A redirect is not followed, and the program ends well with its
            // body: the status it prints says what the server answered.
            ("printf 'moved302'", FetchResult::HttpError, "http-error\n"),
        ] {
            let program = rig.script(body);
            let got = rig.run_with(
                &program,
                &runner,
                Some(&config),
                false,
                Some(Edition::Community),
            );
            assert_eq!(got, said, "{body}");
            assert_eq!(rig.word(), word);
            assert_eq!(rig.names(), ["result"]);
        }
        // A program that is not there is a failure on this side.
        let got = rig.run_with(
            Path::new("/nonexistent/curl"),
            &runner,
            Some(&config),
            false,
            Some(Edition::Community),
        );
        assert_eq!(got, FetchResult::FetchFailed);
        assert_eq!(rig.word(), "fetch-failed\n");
        // The server answers an error for the index: the pass ends there.
        let serial = rig.staged.serial;
        fs::remove_file(rig.served.join(format!("v1/index/{serial}.json"))).unwrap();
        assert_eq!(rig.go(), FetchResult::HttpError);
        assert_eq!(rig.names(), ["result"]);
    }

    // The objects of every droplet are fetched, not only those of the
    // hardware; of the versions the edition is offered only. An edition
    // that is not known ends the pass before the network.
    #[test]
    fn test_the_objects_are_those_of_the_edition() {
        let _serial = serial();
        let rig = Rig::new("fetch-edition-");
        let runner = FakeGpgv::official();
        let config = config();
        // The versions are published for the community edition only: a pro
        // machine takes the index and no object.
        let said = rig.run_with(
            &rig.program,
            &runner,
            Some(&config),
            false,
            Some(Edition::Pro),
        );
        assert_eq!(said, FetchResult::Ready);
        assert_eq!(
            rig.names(),
            ["index.json", "index.json.sig", "objects", "result"]
        );
        assert!(rig.fetched_objects().is_empty());
        rig.forget_calls();
        let said = rig.run_with(&rig.program, &runner, Some(&config), false, None);
        assert_eq!(said, FetchResult::FetchFailed);
        assert_eq!(rig.names(), ["result"]);
        assert!(rig.calls().is_empty());
        let said = rig.run(&runner, Some(&config), false);
        assert_eq!(said, FetchResult::Ready);
        assert_eq!(rig.fetched_objects(), digests(&rig.staged));
    }

    // An index signed by a local anchor that was not chosen as the source
    // is taken without its objects, and `admit` says why it is refused;
    // once chosen, the objects come and `admit` takes it.
    #[test]
    fn test_a_developers_index_comes_with_its_objects_only_when_chosen() {
        let _serial = serial();
        let rig = Rig::new("fetch-developer-");
        let runner = FakeGpgv::developer();
        let anchors = anchors(0);
        let plain = config();
        assert_eq!(rig.run(&runner, Some(&plain), false), FetchResult::Ready);
        assert_eq!(
            rig.names(),
            ["index.json", "index.json.sig", "objects", "result"]
        );
        assert!(rig.fetched_objects().is_empty());
        let outcome = admit(&rig.bench.request(&runner, &anchors, T0 + 100, &[]))
            .unwrap()
            .outcome;
        assert_eq!(outcome, Outcome::LocalNotChosen);
        // Another local anchor was named: this signer is nobody's choice.
        let named_other = CatalogConfig {
            developer: DeveloperMode::named("other").unwrap(),
            ..config()
        };
        assert_eq!(
            rig.run(&runner, Some(&named_other), false),
            FetchResult::Ready
        );
        assert!(rig.fetched_objects().is_empty());
        let chosen = CatalogConfig {
            developer: DeveloperMode::named("dev").unwrap(),
            ..config()
        };
        assert_eq!(rig.run(&runner, Some(&chosen), false), FetchResult::Ready);
        assert_eq!(rig.fetched_objects(), digests(&rig.staged));
        let outcome = admit(&rig.bench.request_local(&runner, &anchors, T0 + 100, &[]))
            .unwrap()
            .outcome;
        assert_eq!(outcome, Outcome::Admitted);
    }

    // `admit` takes the developer choice from `catalog.toml`: a source
    // chosen without the flag never admits an index of a local signer, the
    // old form `developer = true` names none, and one chosen with the name of
    // the signer admits that signer.
    #[test]
    fn test_admit_reads_developer_from_the_configuration() {
        let _serial = serial();
        let rig = Rig::new("fetch-choice-");
        let runner = FakeGpgv::developer();
        let anchors = anchors(0);
        let chosen = CatalogConfig {
            developer: DeveloperMode::named("dev").unwrap(),
            ..config()
        };
        assert_eq!(rig.run(&runner, Some(&chosen), false), FetchResult::Ready);
        let store = config_store(rig.bench.tmp.path());
        let source = SourceUrl::parse(SOURCE).unwrap();
        // No file: the defaults, developer false.
        let accept = store.load().unwrap().developer.signer().cloned();
        let request = AdmitRequest {
            accept_local: accept,
            ..rig.bench.request(&runner, &anchors, T0 + 100, &[])
        };
        assert_eq!(admit(&request).unwrap().outcome, Outcome::LocalNotChosen);
        // A source chosen without the flag: still none.
        store
            .set_source(source.clone(), DeveloperMode::Off)
            .unwrap();
        let accept = store.load().unwrap().developer.signer().cloned();
        let request = AdmitRequest {
            accept_local: accept,
            ..rig.bench.request(&runner, &anchors, T0 + 100, &[])
        };
        assert_eq!(admit(&request).unwrap().outcome, Outcome::LocalNotChosen);
        // The old form names no signer: no local index is admitted.
        store
            .set_source(source.clone(), DeveloperMode::Unnamed)
            .unwrap();
        let accept = store.load().unwrap().developer.signer().cloned();
        assert_eq!(accept, None);
        let request = AdmitRequest {
            accept_local: accept,
            ..rig.bench.request(&runner, &anchors, T0 + 100, &[])
        };
        assert_eq!(admit(&request).unwrap().outcome, Outcome::LocalNotChosen);
        // Another local anchor named: not the signer of this index.
        let other = DeveloperMode::named("other").unwrap();
        store.set_source(source.clone(), other).unwrap();
        let accept = store.load().unwrap().developer.signer().cloned();
        let request = AdmitRequest {
            accept_local: accept,
            ..rig.bench.request(&runner, &anchors, T0 + 100, &[])
        };
        assert_eq!(admit(&request).unwrap().outcome, Outcome::LocalNotChosen);
        // With the name of the signer: its index is admitted.
        store
            .set_source(source, DeveloperMode::named("dev").unwrap())
            .unwrap();
        let accept = store.load().unwrap().developer.signer().cloned();
        assert_eq!(accept.as_ref().map(|name| name.as_str()), Some("dev"));
        let request = AdmitRequest {
            accept_local: accept,
            ..rig.bench.request(&runner, &anchors, T0 + 100, &[])
        };
        assert_eq!(admit(&request).unwrap().outcome, Outcome::Admitted);
    }

    // The fetch folder is the fetch's own: it only ever creates files and
    // names built from fixed words and verified digests.
    #[test]
    fn test_the_fetch_names_only_fixed_files_and_digests() {
        let _serial = serial();
        let rig = Rig::new("fetch-names-");
        assert_eq!(rig.go(), FetchResult::Ready);
        for name in rig.fetched_objects() {
            assert_eq!(name.len(), 64, "{name}");
            assert!(name
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        }
        let source = include_str!("fetch.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        for forbidden in [
            "Command::new",
            "process::",
            "TcpStream",
            "UdpSocket",
            "geteuid",
        ] {
            assert!(!code.contains(forbidden), "{forbidden}");
        }
        assert!(!code.contains("/usr/bin/curl"));
    }
}

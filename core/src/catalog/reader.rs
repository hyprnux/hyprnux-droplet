//! The read side of the store: what every command that reads the catalogue
//! does with the admitted copy, every time.
//!
//! Nothing read here is trusted because admission wrote it. The steps:
//!
//! 1. the pointer is opened and read once, bounded, and parsed whole;
//! 2. the series it names is opened by descriptor and a shared lock is taken
//!    on it, which only keeps the cleanup from removing it under the reader;
//! 3. the index and its signature are read once each, bounded, and the digest
//!    of the index must be the pointer's;
//! 4. the signature, the form and the dates are checked again with
//!    [`verify_index`], against the anchors read now: a key withdrawn since
//!    the admission closes the catalogue at once;
//! 5. the signer and the series of the index must be the pointer's.
//!
//! A series signed by a local anchor is read only while the administrator
//! still chooses that anchor, which the caller says: the choice is made again
//! at every read, not once at the admission, so that turning the developer's
//! catalogue off, or naming another anchor, ends what the series offers at
//! once. A series whose signer is not chosen reads as `invalid` with the
//! reason `local-not-chosen`, before anything of it is opened.
//!
//! The result is a state with its reason, and the withdrawals the pointer
//! keeps. Those hold in every state, whatever the other steps found, since
//! they can only hold something back: the engine takes them with the ones of
//! `withdrawn.yaml`, and nothing here changes what it resolves.
//!
//! A reader that finds the lock of the series held by someone else goes on
//! without it (see [`super::store`]). A pointer replaced while it reads can
//! name a series the cleanup removed since; the read is then tried again from
//! the pointer, a few times, and a series that is still not there is an
//! `invalid` catalogue with the reason `series`.

use hyprnux_policy::attestation::GpgvRunner;
use hyprnux_settings_attest::documents::LocalAnchorName;
use hyprnux_settings_attest::ids::UnixTime;
use hyprnux_settings_attest::Digest;

use super::anchors::{Anchors, Signer};
use super::store::{Pointer, Retained, SeriesLock, Store, READ_ATTEMPTS};
use super::verify::{verify_index, Checked, SignedIndex, State};

/// The store or the pointer could not be read.
pub const REASON_STORE: &str = "store";
/// The pointer is there but is not a pointer.
pub const REASON_POINTER: &str = "pointer";
/// The series the pointer names is missing or cannot be read.
pub const REASON_SERIES: &str = "series";
/// The index is not the one whose digest the pointer holds.
pub const REASON_DIGEST: &str = "digest";
/// The index is not the series or not the signer the pointer names.
pub const REASON_MISMATCH: &str = "mismatch";
/// The series is signed by a local anchor that the configuration does not
/// choose now: the developer's catalogue is off, or names another anchor.
pub const REASON_LOCAL_NOT_CHOSEN: &str = "local-not-chosen";

/// What the store holds, as a command sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogRead {
    pub state: State,
    /// The reason word of an `invalid` or `stale` state: one of the words
    /// of the verification, or one of the `REASON_` words of this module.
    pub reason: Option<&'static str>,
    /// What was found, in words for a log; never for a person to be asked.
    pub detail: Option<String>,
    /// The index, when its signature checked: `verified` and `stale` only.
    pub signed: Option<SignedIndex>,
    /// The pointer, when it could be read.
    pub pointer: Option<Pointer>,
    /// The withdrawals of the pointer: empty when there is none. They hold in
    /// every state.
    pub withdrawn: Vec<Retained>,
}

impl CatalogRead {
    fn bare(state: State) -> Self {
        Self {
            state,
            reason: None,
            detail: None,
            signed: None,
            pointer: None,
            withdrawn: Vec::new(),
        }
    }

    fn refused(reason: &'static str, detail: impl Into<String>) -> Self {
        Self {
            reason: Some(reason),
            detail: Some(detail.into()),
            ..Self::bare(State::Invalid)
        }
    }

    /// The same read, with the pointer and the withdrawals it keeps.
    fn with_pointer(mut self, pointer: &Pointer) -> Self {
        self.withdrawn = pointer.withdrawn.clone();
        self.pointer = Some(pointer.clone());
        self
    }
}

/// Reads the catalogue as of `now`, with `runner` for the signature. `chosen`
/// is the local anchor the configuration chooses for a developer's catalogue,
/// when it names one: a series signed by any other local anchor is refused.
pub fn read_catalog(
    store: &Store,
    runner: &dyn GpgvRunner,
    anchors: &Anchors,
    now: UnixTime,
    chosen: Option<&LocalAnchorName>,
) -> CatalogRead {
    let mut tries = 1;
    loop {
        let (read, moved) = attempt(store, runner, anchors, now, chosen);
        if !moved || tries >= READ_ATTEMPTS {
            return read;
        }
        tries += 1;
    }
}

/// One read. The flag says the series could not be read after the pointer
/// was, which a pointer replaced in between explains: worth another try.
fn attempt(
    store: &Store,
    runner: &dyn GpgvRunner,
    anchors: &Anchors,
    now: UnixTime,
    chosen: Option<&LocalAnchorName>,
) -> (CatalogRead, bool) {
    let root = match store.open() {
        Ok(Some(root)) => root,
        Ok(None) => return (CatalogRead::bare(State::Absent), false),
        Err(error) => {
            return (CatalogRead::refused(REASON_STORE, error.to_string()), false);
        }
    };
    let pointer = match store.read_pointer(&root) {
        Ok(Some(pointer)) => pointer,
        Ok(None) => return (CatalogRead::bare(State::Absent), false),
        Err(error) => {
            return (
                CatalogRead::refused(REASON_POINTER, error.to_string()),
                false,
            );
        }
    };
    if !is_chosen(&pointer.anchor, chosen) {
        let read = CatalogRead::refused(
            REASON_LOCAL_NOT_CHOSEN,
            "the series is signed by a local anchor that is not the one chosen",
        );
        return (read.with_pointer(&pointer), false);
    }
    let (series, folder) = match store.open_series(&root, &pointer.anchor, pointer.serial) {
        Ok(Some(found)) => found,
        Ok(None) => {
            let read = CatalogRead::refused(REASON_SERIES, "the series is not in the store");
            return (read.with_pointer(&pointer), true);
        }
        Err(error) => {
            let read = CatalogRead::refused(REASON_SERIES, error.to_string());
            return (read.with_pointer(&pointer), true);
        }
    };
    let _shared = SeriesLock::shared(&series);
    let (index, signature) = match store.read_series(&series, &folder) {
        Ok(pair) => pair,
        Err(error) => {
            let read = CatalogRead::refused(REASON_SERIES, error.to_string());
            return (read.with_pointer(&pointer), true);
        }
    };
    if Digest::of(&index) != pointer.sha256 {
        let read = CatalogRead::refused(REASON_DIGEST, "the index is not the one admitted");
        return (read.with_pointer(&pointer), false);
    }
    let read = judge(
        verify_index(runner, anchors, &index, &signature, now),
        &pointer,
    );
    (read.with_pointer(&pointer), false)
}

/// Whether the signer the pointer names may be believed now: the official
/// anchor always, and a local one only when it is the anchor chosen. A pointer
/// that names a signer other than the one that signed its index is refused
/// later for that, so the signer the pointer names is the one that counts.
fn is_chosen(signer: &Signer, chosen: Option<&LocalAnchorName>) -> bool {
    match signer {
        Signer::Hyprnux => true,
        Signer::Local(name) => chosen == Some(name),
    }
}

/// The state of `checked`, once the pointer's own claims are checked against
/// what the signature says.
fn judge(checked: Checked, pointer: &Pointer) -> CatalogRead {
    let reason = checked.reason();
    let state = checked.state();
    match checked {
        Checked::NoAnchor => CatalogRead::bare(State::NoAnchor),
        Checked::Invalid { reason, detail } => CatalogRead {
            reason: Some(reason.as_str()),
            detail: Some(detail),
            ..CatalogRead::bare(State::Invalid)
        },
        Checked::Stale { signed, .. } | Checked::Verified(signed) => {
            if signed.signer != pointer.anchor || signed.index.serial != pointer.serial {
                return CatalogRead::refused(
                    REASON_MISMATCH,
                    "the index is not the series or the signer the pointer names",
                );
            }
            CatalogRead {
                reason,
                signed: Some(signed),
                ..CatalogRead::bare(state)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::admit::test_support::{admitted, anchors, Bench, FakeGpgv};
    use crate::catalog::build::test_support::T0;
    use crate::catalog::store::POINTER_FILE;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    fn read(bench: &Bench, runner: &FakeGpgv, anchors: &Anchors, now: i64) -> CatalogRead {
        read_catalog(&bench.store, runner, anchors, UnixTime(now), None)
    }

    fn named(word: &str) -> LocalAnchorName {
        LocalAnchorName::parse(word).unwrap()
    }

    /// [`read`] when the configuration chooses the local anchor `chosen`.
    fn read_as(bench: &Bench, runner: &FakeGpgv, chosen: &str, now: i64) -> CatalogRead {
        let chosen = named(chosen);
        read_catalog(
            &bench.store,
            runner,
            &anchors(0),
            UnixTime(now),
            Some(&chosen),
        )
    }

    const OLD_THING: &str = "- name: old-thing\n  reason: broken\n  note: \"Corrupts data.\"\n";

    /// The series of an index issued `at` seconds after the first time.
    fn serial(at: i64) -> u64 {
        u64::try_from(T0 + at).unwrap()
    }

    fn serial_dir(bench: &Bench, serial: u64) -> std::path::PathBuf {
        bench.store_path(&format!("series/official-{serial}"))
    }

    #[test]
    fn test_a_store_that_is_not_there_or_has_no_pointer_is_absent() {
        let bench = Bench::new("reader-");
        let anchors = anchors(0);
        let found = read(&bench, &FakeGpgv::official(), &anchors, T0 + 100);
        assert_eq!(found.state, State::Absent);
        assert_eq!(found.reason, None);
        assert!(found.pointer.is_none() && found.withdrawn.is_empty());
        bench.store.ensure().unwrap();
        let found = read(&bench, &FakeGpgv::official(), &anchors, T0 + 100);
        assert_eq!(found.state, State::Absent);
    }

    #[test]
    fn test_an_admitted_series_reads_back_verified() {
        let bench = Bench::new("reader-");
        let first = admitted(&bench, 1, 10, &[]);
        let anchors = anchors(0);
        let found = read(&bench, &FakeGpgv::official(), &anchors, T0 + 100);
        assert_eq!(found.state, State::Verified, "{found:?}");
        assert_eq!(found.reason, None);
        let signed = found.signed.as_ref().unwrap();
        assert_eq!(signed.signer, Signer::Hyprnux);
        assert_eq!(signed.index.serial, first.serial);
        assert_eq!(found.pointer.as_ref().unwrap().serial, first.serial);
        assert!(found.withdrawn.is_empty());
    }

    #[test]
    fn test_a_local_signer_is_read_back_as_the_local_signer() {
        let bench = Bench::new("reader-");
        let anchors = anchors(0);
        bench.stage(1, 10, "");
        let admit = crate::catalog::admit::admit;
        let runner = FakeGpgv::developer();
        let report = admit(&bench.request_local(&runner, &anchors, T0 + 70, &[])).unwrap();
        assert_eq!(report.anchor.as_deref(), Some("local:dev"));
        let found = read_as(&bench, &runner, "dev", T0 + 100);
        assert_eq!(found.state, State::Verified, "{found:?}");
        assert_eq!(found.signed.unwrap().signer.to_string(), "local:dev");
        // The reader checks again against the anchors it is given: an index
        // that the official signature did not make is not read as official.
        let found = read_as(&bench, &FakeGpgv::official(), "dev", T0 + 100);
        assert_eq!(found.state, State::Invalid);
        assert_eq!(found.reason, Some(REASON_MISMATCH));
    }

    // The choice of the local anchor is made at every read: a series that
    // was admitted while the developer's catalogue named its anchor is
    // refused once the catalogue is off or names another anchor, and it
    // reads again when its anchor is chosen again. The pointer and its
    // withdrawals are kept: they hold in every state.
    #[test]
    fn test_a_local_series_is_read_only_while_its_anchor_is_chosen() {
        let bench = Bench::new("reader-");
        let anchors = anchors(0);
        bench.stage(1, 10, OLD_THING);
        let runner = FakeGpgv::developer();
        let request = bench.request_local(&runner, &anchors, T0 + 70, &[]);
        crate::catalog::admit::admit(&request).unwrap();

        let found = read_as(&bench, &runner, "dev", T0 + 100);
        assert_eq!(found.state, State::Verified, "{found:?}");

        let cases = [
            ("off", read(&bench, &runner, &anchors, T0 + 100)),
            ("renamed", read_as(&bench, &runner, "other", T0 + 100)),
        ];
        for (word, found) in cases {
            assert_eq!(found.state, State::Invalid, "{word}");
            assert_eq!(found.reason, Some(REASON_LOCAL_NOT_CHOSEN), "{word}");
            assert!(found.signed.is_none(), "{word}");
            assert_eq!(found.withdrawn.len(), 1, "{word}");
            let pointer = found.pointer.as_ref().unwrap();
            assert_eq!(pointer.anchor.to_string(), "local:dev", "{word}");
        }

        let again = read_as(&bench, &runner, "dev", T0 + 100);
        assert_eq!(again.state, State::Verified, "{again:?}");
    }

    // The official series does not depend on the choice: it reads the same
    // with no local anchor chosen and with one.
    #[test]
    fn test_the_official_series_is_read_whatever_anchor_is_chosen() {
        let bench = Bench::new("reader-");
        admitted(&bench, 1, 10, &[]);
        let runner = FakeGpgv::official();
        let none = read(&bench, &runner, &anchors(0), T0 + 100);
        let some = read_as(&bench, &runner, "dev", T0 + 100);
        assert_eq!(none.state, State::Verified, "{none:?}");
        assert_eq!(some.state, State::Verified, "{some:?}");
        assert_eq!(none.signed, some.signed);
    }

    #[test]
    fn test_an_expired_or_early_index_is_stale_and_keeps_its_signature() {
        let bench = Bench::new("reader-");
        admitted(&bench, 1, 10, &[]);
        let anchors = anchors(0);
        let late = read(
            &bench,
            &FakeGpgv::official(),
            &anchors,
            T0 + 10 + 46 * 86_400,
        );
        assert_eq!(late.state, State::Stale);
        assert_eq!(late.reason, Some("expired"));
        assert!(late.signed.is_some());
        // The clock went back since the admission.
        let early = read(&bench, &FakeGpgv::official(), &anchors, T0 + 10 - 1000);
        assert_eq!(early.state, State::Stale);
        assert_eq!(early.reason, Some("clock"));
        assert!(early.signed.is_some());
    }

    #[test]
    fn test_a_signature_that_no_longer_verifies_is_invalid() {
        let bench = Bench::new("reader-");
        admitted(&bench, 1, 10, &[]);
        let anchors = anchors(0);
        let found = read(&bench, &FakeGpgv::refusing(), &anchors, T0 + 100);
        assert_eq!(found.state, State::Invalid);
        assert_eq!(found.reason, Some("signature"));
        assert!(found.signed.is_none());
        let found = read(&bench, &FakeGpgv::timing_out(), &anchors, T0 + 100);
        assert_eq!(found.reason, Some("gpgv-timeout"));
    }

    #[test]
    fn test_no_anchor_is_its_own_state_and_keeps_the_withdrawals() {
        let bench = Bench::new("reader-");
        let list = OLD_THING;
        bench.stage(1, 10, list);
        let anchors = anchors(0);
        let runner = FakeGpgv::official();
        let report = crate::catalog::admit::admit(&bench.request(&runner, &anchors, T0 + 70, &[]));
        assert!(report.is_ok());
        let none = Anchors::default();
        let found = read(&bench, &runner, &none, T0 + 100);
        assert_eq!(found.state, State::NoAnchor);
        assert_eq!(found.reason, None);
        assert!(found.signed.is_none());
        assert_eq!(found.withdrawn.len(), 1);
        assert_eq!(found.withdrawn[0].name.as_str(), "old-thing");
        assert_eq!(found.pointer.unwrap().serial, serial(10));
    }

    #[test]
    fn test_withdrawals_hold_in_every_state() {
        let bench = Bench::new("reader-");
        let list = OLD_THING;
        bench.stage(1, 10, list);
        let anchors = anchors(0);
        let runner = FakeGpgv::official();
        crate::catalog::admit::admit(&bench.request(&runner, &anchors, T0 + 70, &[])).unwrap();
        let cases = [
            ("verified", read(&bench, &runner, &anchors, T0 + 100)),
            (
                "stale",
                read(&bench, &runner, &anchors, T0 + 10 + 46 * 86_400),
            ),
            (
                "invalid",
                read(&bench, &FakeGpgv::refusing(), &anchors, T0 + 100),
            ),
        ];
        for (word, found) in cases {
            assert_eq!(found.state.as_str(), word);
            assert_eq!(found.withdrawn.len(), 1, "{word}");
            assert_eq!(found.withdrawn[0].name.as_str(), "old-thing", "{word}");
        }
        // The index damaged in the store: still the pointer's withdrawals.
        let index = serial_dir(&bench, serial(10)).join("index.json");
        fs::write(&index, b"damaged").unwrap();
        let found = read(&bench, &runner, &anchors, T0 + 100);
        assert_eq!(found.state, State::Invalid);
        assert_eq!(found.reason, Some(REASON_DIGEST));
        assert_eq!(found.withdrawn.len(), 1);
    }

    #[test]
    fn test_an_index_that_is_not_the_one_admitted_is_refused() {
        let bench = Bench::new("reader-");
        admitted(&bench, 1, 10, &[]);
        let anchors = anchors(0);
        let index = serial_dir(&bench, serial(10)).join("index.json");
        let mut bytes = fs::read(&index).unwrap();
        bytes.push(b' ');
        fs::write(&index, bytes).unwrap();
        let found = read(&bench, &FakeGpgv::official(), &anchors, T0 + 100);
        assert_eq!(found.state, State::Invalid);
        assert_eq!(found.reason, Some(REASON_DIGEST));
        assert!(found.signed.is_none());
    }

    #[test]
    fn test_a_pointer_that_names_a_series_that_is_not_there_is_tried_again_then_refused() {
        let bench = Bench::new("reader-");
        admitted(&bench, 1, 10, &[]);
        let anchors = anchors(0);
        fs::remove_dir_all(serial_dir(&bench, serial(10))).unwrap();
        let found = read(&bench, &FakeGpgv::official(), &anchors, T0 + 100);
        assert_eq!(found.state, State::Invalid);
        assert_eq!(found.reason, Some(REASON_SERIES));
        assert_eq!(found.pointer.as_ref().unwrap().serial, serial(10));
        // A folder without its signature is the same.
        let dir = serial_dir(&bench, serial(10));
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        fs::write(dir.join("index.json"), b"x").unwrap();
        let found = read(&bench, &FakeGpgv::official(), &anchors, T0 + 100);
        assert_eq!(found.reason, Some(REASON_SERIES));
    }

    #[test]
    fn test_a_newer_series_is_the_one_read() {
        // Two admissions: the reader follows the pointer to the newer one.
        let bench = Bench::new("reader-");
        admitted(&bench, 1, 10, &[]);
        let second = admitted(&bench, 2, 20, &[]);
        let anchors = anchors(0);
        let root = bench.store.open().unwrap().unwrap();
        let pointer = bench.store.read_pointer(&root).unwrap().unwrap();
        assert_eq!(pointer.serial, second.serial);
        let found = read(&bench, &FakeGpgv::official(), &anchors, T0 + 100);
        assert_eq!(found.state, State::Verified);
        assert_eq!(found.pointer.unwrap().serial, second.serial);
    }

    #[test]
    fn test_a_bad_pointer_or_a_bad_store_is_invalid_with_its_reason() {
        let bench = Bench::new("reader-");
        admitted(&bench, 1, 10, &[]);
        let anchors = anchors(0);
        let pointer = bench.store_path(POINTER_FILE);
        fs::write(&pointer, b"{}").unwrap();
        let found = read(&bench, &FakeGpgv::official(), &anchors, T0 + 100);
        assert_eq!(found.state, State::Invalid);
        assert_eq!(found.reason, Some(REASON_POINTER));
        assert!(found.pointer.is_none() && found.withdrawn.is_empty());
        // A store that is not clean is refused whole.
        fs::set_permissions(bench.store.root(), Permissions::from_mode(0o777)).unwrap();
        let found = read(&bench, &FakeGpgv::official(), &anchors, T0 + 100);
        assert_eq!(found.state, State::Invalid);
        assert_eq!(found.reason, Some(REASON_STORE));
        fs::set_permissions(bench.store.root(), Permissions::from_mode(0o755)).unwrap();
        // Another owner.
        let stranger = Store::new(bench.store.root().to_path_buf(), bench.uid + 1);
        let found = read_catalog(
            &stranger,
            &FakeGpgv::official(),
            &anchors,
            UnixTime(T0 + 100),
            None,
        );
        assert_eq!(found.reason, Some(REASON_STORE));
    }

    #[test]
    fn test_the_pointer_and_the_index_must_agree_on_series_and_signer() {
        let bench = Bench::new("reader-");
        let first = admitted(&bench, 1, 10, &[]);
        let root = bench.store.open().unwrap().unwrap();
        let mut pointer = bench.store.read_pointer(&root).unwrap().unwrap();
        // The pointer says the developer signed it; the signature says the
        // official anchor did.
        pointer.anchor = Signer::parse("local:dev").unwrap();
        pointer.floors.insert("local:dev".to_string(), first.serial);
        fs::write(bench.store_path(POINTER_FILE), pointer.to_bytes().unwrap()).unwrap();
        fs::rename(
            serial_dir(&bench, first.serial),
            bench.store_path(&format!("series/local-dev-{}", first.serial)),
        )
        .unwrap();
        let found = read_as(&bench, &FakeGpgv::official(), "dev", T0 + 100);
        assert_eq!(found.state, State::Invalid);
        assert_eq!(found.reason, Some(REASON_MISMATCH));
    }

    #[test]
    fn test_a_held_exclusive_lock_does_not_keep_a_reader_out() {
        let bench = Bench::new("reader-");
        let first = admitted(&bench, 1, 10, &[]);
        let anchors = anchors(0);
        let root = bench.store.open().unwrap().unwrap();
        let (series, _) = bench
            .store
            .open_series(&root, &Signer::Hyprnux, first.serial)
            .unwrap()
            .unwrap();
        // The cleanup holds the series exclusively.
        let holder = SeriesLock::exclusive(&series).unwrap();
        let found = read(&bench, &FakeGpgv::official(), &anchors, T0 + 100);
        assert_eq!(found.state, State::Verified);
        drop(holder);
    }

    #[test]
    fn test_a_reader_holds_the_series_shared_while_it_reads() {
        // The shared lock is taken after the series is opened and kept until
        // the read ends: a cleanup that comes in at the same time skips it.
        let source = include_str!("reader.rs");
        let code = source.split("\n#[cfg(test)]").next().unwrap();
        let open = code.find("store.open_series(").unwrap();
        let lock = code.find("SeriesLock::shared(").unwrap();
        let verify = code.find("verify_index(runner").unwrap();
        assert!(open < lock && lock < verify);
        assert!(code.contains("let _shared ="));
    }

    #[test]
    fn test_reading_writes_nothing() {
        let bench = Bench::new("reader-");
        admitted(&bench, 1, 10, &[]);
        let anchors = anchors(0);
        let before = tree(bench.store.root());
        read(&bench, &FakeGpgv::official(), &anchors, T0 + 100);
        read(&bench, &FakeGpgv::refusing(), &anchors, T0 + 100);
        assert_eq!(tree(bench.store.root()), before);
    }

    /// Every path under `dir` with its size and its modification time.
    fn tree(dir: &std::path::Path) -> Vec<(String, u64, std::time::SystemTime)> {
        let mut found = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(folder) = pending.pop() {
            for entry in fs::read_dir(&folder).unwrap() {
                let path = entry.unwrap().path();
                let meta = fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    pending.push(path.clone());
                }
                found.push((
                    path.display().to_string(),
                    meta.len(),
                    meta.modified().unwrap(),
                ));
            }
        }
        found.sort();
        found
    }
}

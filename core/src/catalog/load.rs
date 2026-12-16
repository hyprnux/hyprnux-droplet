//! The catalogue as droplets: what a read of the store turns into candidates
//! for the engine.
//!
//! The reader ([`super::reader`]) says what the store holds and whether its
//! index can be trusted. This module takes that read, the edition of the
//! machine and what is applied, and gives the droplets the engine may plan
//! from the catalogue, in the shape of the ones it finds in a folder
//! ([`DiscoveredDroplet`], with [`DropletSource::Catalog`]), and a
//! [`CatalogLayer`] that says what else the catalogue implies. Joining them
//! to the droplets of the package is [`super::merge`].
//!
//! Every droplet is judged alone, and nothing here fails the engine:
//!
//! - an absent, invalid or unanchored catalogue gives no candidate; a store
//!   that cannot be opened gives none either;
//! - a verified one gives, for each droplet, the version [`select_version`]
//!   takes for the edition. A version that needs a newer engine than this one
//!   is passed over with that reason in [`CatalogLayer::notes`]: its
//!   `droplet.yaml` is never read, so a format this engine does not know can
//!   never be a parse error;
//! - a stale one gives no new candidate. It only keeps able to repair what is
//!   applied: a droplet whose record was laid down from the catalogue, with
//!   the pin of the manifest it came from, is offered again at that same
//!   version and that same manifest, marked in
//!   [`CatalogLayer::repair_only`], and nothing else is. A verified one is
//!   held back the same way when [`LoadRequest::hold_back`] says so;
//! - a droplet applied from the catalogue and left `partial` is repaired at
//!   the version it was laid down at, never moved to a higher one. When the
//!   index no longer serves that version as it was, nothing is offered and
//!   the droplet is noted [`UNAVAILABLE`];
//! - the manifest and the `droplet.yaml` of a version are read from the
//!   store by their digests, and every file the manifest lists is checked
//!   against its size and digest. A version that fails any of it is left out
//!   with the note [`MISMATCH_FILES`] or [`MALFORMED`], and the other
//!   droplets are unaffected.
//!
//! A candidate that is the very copy a catalogue record was laid down from
//! (same version, same manifest when the record pins one) is named in
//! [`CatalogLayer::laid_down`], so that [`super::merge`] keeps it over a copy
//! of the package.
//!
//! The withdrawals hold in every state, so [`CatalogLayer::withdrawn`] is
//! filled whatever the state is: the ones the package ships, the ones the
//! pointer of the store keeps and the ones of the index just read.

use std::fs::File;
use std::sync::Arc;

use hyprnux_settings_attest::Digest;

use super::index::{parse_manifest, IndexDroplet, VersionEntry, Withdrawal, MAX_MANIFEST_BYTES};
use super::reader::CatalogRead;
use super::select::select_version;
use super::store::{Origin, Retained, Store, OBJECTS_DIR};
use super::verify::State;
use crate::core::discovery::{parse_droplet, CatalogLayer, DiscoveredDroplet, DropletSource};
use crate::core::edition::Edition;
use crate::core::payload::PayloadAccess;
use crate::core::types::{DropletName, RelPath};
use crate::engine::state::{AppliedDroplet, DropletStatus, RecordOrigin};

/// The note of a version whose manifest or files are not what the index and
/// the manifest say: an object that is missing, or of another size or
/// digest.
pub const MISMATCH_FILES: &str = "mismatch-files";
/// The note of a version whose manifest or `droplet.yaml` cannot be used
/// though its digest is right: not what the format says, or naming another
/// droplet or version than the index does.
pub const MALFORMED: &str = "malformed";
/// The note of a partial droplet whose version the catalogue does not serve
/// as it was: nothing is offered to repair it.
pub const UNAVAILABLE: &str = "catalog-unavailable";

/// What a load needs to know.
#[derive(Debug, Clone, Copy)]
pub struct LoadRequest<'a> {
    /// The store the objects are read from.
    pub store: &'a Store,
    /// What the reader found in it, now.
    pub read: &'a CatalogRead,
    /// The edition of the machine.
    pub edition: Edition,
    /// The droplets applied now: a stale catalogue repairs only these, and a
    /// partial one is repaired at its own version.
    pub applied: &'a [AppliedDroplet],
    /// The withdrawals the package ships (see
    /// [`crate::core::discovery::read_shipped_withdrawals`]).
    pub shipped: &'a [Retained],
    /// Whether the catalogue may only repair what is applied, as a stale
    /// index does, though its index is verified. Set when the list of
    /// withdrawals the package ships could not be read: that list is the one
    /// the server cannot empty, so without it nothing new is taken from the
    /// catalogue, and what is applied can still be repaired.
    pub hold_back: bool,
}

/// What a load gives.
#[derive(Debug, Clone)]
pub struct Loaded {
    /// The candidates, in the order of the index: each read from the store
    /// and checked, with the access to its payloads.
    pub droplets: Vec<DiscoveredDroplet>,
    /// What else the catalogue says, to be set on the discovery by
    /// [`super::merge::merge`].
    pub layer: CatalogLayer,
}

/// The withdrawals in force: the ones the package ships, the ones the
/// pointer of the store keeps, and the ones of the index read (signed by its
/// own signer), each kept once. A withdrawal only ever holds a version back,
/// so taking all of them can never make a version eligible.
pub fn withdrawals_in_force(shipped: &[Retained], read: &CatalogRead) -> Vec<Retained> {
    let mut every = shipped.to_vec();
    every.extend(read.withdrawn.iter().cloned());
    if let Some(signed) = &read.signed {
        for withdrawal in &signed.index.withdrawn {
            every.push(Retained::from_index(&signed.signer, withdrawal));
        }
    }
    let mut kept: Vec<Retained> = Vec::with_capacity(every.len());
    for one in every {
        if !kept.contains(&one) {
            kept.push(one);
        }
    }
    kept
}

/// Turns the read of the store into candidates and a layer; see the module
/// documentation for the rules.
pub fn load(request: &LoadRequest<'_>) -> Loaded {
    let read = request.read;
    let mut layer = CatalogLayer {
        withdrawn: withdrawals_in_force(request.shipped, read),
        signer: read.pointer.as_ref().map(|pointer| pointer.anchor.clone()),
        ..CatalogLayer::default()
    };
    let mut droplets = Vec::new();
    let stale = match read.state {
        State::Verified => request.hold_back,
        State::Stale => true,
        State::Invalid | State::Absent | State::NoAnchor => return Loaded { droplets, layer },
    };
    let Some(signed) = &read.signed else {
        return Loaded { droplets, layer };
    };
    let Ok(Some(root)) = request.store.open() else {
        return Loaded { droplets, layer };
    };
    let root = Arc::new(root);

    // A withdrawal of a local signer holds back only the droplets of that
    // signer's own index, so only the ones that reach this origin count.
    let origin = Origin::Catalog(signed.signer.clone());
    let held: Vec<Withdrawal> = layer
        .withdrawn
        .iter()
        .filter(|kept| kept.reaches(&origin))
        .map(Retained::to_withdrawal)
        .collect();

    for entry in &signed.index.droplets {
        let record = request.applied.iter().find(|rec| rec.name == entry.name);
        let choice = choose(entry, request.edition, &held, record, stale);
        let mut note = choice.note;
        if let Some(version) = &choice.version {
            match candidate(request.store, &root, &entry.name, version) {
                Ok(found) => {
                    if stale {
                        layer.repair_only.insert(entry.name.clone());
                    }
                    if record.is_some_and(|rec| laid_down_from(rec, &found)) {
                        layer.laid_down.insert(entry.name.clone());
                    }
                    droplets.push(found);
                }
                Err(word) => note = Some(word),
            }
        }
        if let Some(word) = note {
            layer.notes.insert(entry.name.clone(), word);
        }
    }
    Loaded { droplets, layer }
}

/// The digests the cleanup of the store must keep for what is applied from
/// the catalogue, so that a droplet left partial can still be repaired from
/// its own copy once the index moved on: the manifest each such record pins,
/// and every file that manifest lists.
///
/// Records of another origin, and records that pin nothing (an older engine
/// wrote them), keep nothing. A manifest the store no longer holds, or that
/// cannot be read, keeps only its own digest: the files it listed are not
/// known. Nothing here fails and nothing is checked: the digests only say
/// what the cleanup may not remove, never what the engine may trust.
pub fn pinned_objects(store: &Store, applied: &[AppliedDroplet]) -> Vec<Digest> {
    let pins: Vec<Digest> = applied
        .iter()
        .filter(|record| record.origin() == RecordOrigin::Catalog)
        .filter_map(|record| record.source_sha256.as_deref())
        .filter_map(|pin| Digest::parse(pin).ok())
        .collect();
    let mut kept = pins.clone();
    let Ok(Some(root)) = store.open() else {
        return kept;
    };
    for pin in &pins {
        let held = store.read_object(&root, pin, MAX_MANIFEST_BYTES as u64);
        if let Some(manifest) = held.ok().flatten().and_then(|b| parse_manifest(&b).ok()) {
            kept.extend(manifest.files.into_iter().map(|file| file.sha256));
        }
    }
    kept
}

/// Whether `found` is the very copy `rec` was laid down from: the record
/// came from the catalogue, at that version, and, when it pins the manifest
/// it was read through, through that manifest.
fn laid_down_from(rec: &AppliedDroplet, found: &DiscoveredDroplet) -> bool {
    rec.origin() == RecordOrigin::Catalog
        && rec.version == found.droplet.version.as_u32()
        && rec
            .source_sha256
            .as_deref()
            .is_none_or(|pin| found.source_sha256() == Some(pin))
}

/// The version of one droplet to read, and why another was passed over.
struct Choice {
    version: Option<VersionEntry>,
    /// The word of the first version passed over, or of the reason nothing
    /// is offered.
    note: Option<&'static str>,
}

/// Which version of `entry` this machine takes, given the withdrawals that
/// reach it and what is applied of that droplet.
///
/// A record counts only when it was laid down from the catalogue and carries
/// the pin of its manifest. With a stale index, only such a record is served,
/// at its own version and its own manifest. With a verified one, a partial
/// record is held to that same version and manifest too; any other droplet
/// takes the version [`select_version`] gives.
fn choose(
    entry: &IndexDroplet,
    edition: Edition,
    held: &[Withdrawal],
    record: Option<&AppliedDroplet>,
    stale: bool,
) -> Choice {
    let pinned =
        record.filter(|rec| rec.origin() == RecordOrigin::Catalog && rec.source_sha256.is_some());
    if stale {
        return match pinned {
            Some(rec) => only_as_applied(entry, rec, edition, held, None),
            None => Choice {
                version: None,
                note: None,
            },
        };
    }
    match pinned.filter(|rec| rec.status == DropletStatus::Partial) {
        Some(rec) => only_as_applied(entry, rec, edition, held, Some(UNAVAILABLE)),
        None => whole(entry, edition, held),
    }
}

/// The selection over every version `entry` lists.
fn whole(entry: &IndexDroplet, edition: Edition, held: &[Withdrawal]) -> Choice {
    let selection = select_version(entry, edition, held);
    Choice {
        version: selection.chosen.cloned(),
        note: selection
            .skipped
            .first()
            .map(|skipped| skipped.why.as_str()),
    }
}

/// The selection over the one version `rec` was laid down from, when
/// `entry` still lists it with the manifest the record pins; `unlisted` is
/// the note when it does not.
fn only_as_applied(
    entry: &IndexDroplet,
    rec: &AppliedDroplet,
    edition: Edition,
    held: &[Withdrawal],
    unlisted: Option<&'static str>,
) -> Choice {
    let same = entry.versions.iter().find(|version| {
        version.version == rec.version
            && Some(version.manifest.as_str()) == rec.source_sha256.as_deref()
    });
    let Some(same) = same else {
        return Choice {
            version: None,
            note: unlisted,
        };
    };
    let alone = IndexDroplet {
        name: entry.name.clone(),
        versions: vec![same.clone()],
    };
    whole(&alone, edition, held)
}

/// Reads `version` of the droplet `name` from the store and checks it, from
/// its manifest down to every file the manifest lists. The error is the note
/// that says what failed.
fn candidate(
    store: &Store,
    root: &Arc<File>,
    name: &DropletName,
    version: &VersionEntry,
) -> Result<DiscoveredDroplet, &'static str> {
    let manifest_bytes = match store.read_object(root, &version.manifest, MAX_MANIFEST_BYTES as u64)
    {
        Ok(Some(bytes)) if Digest::of(&bytes) == version.manifest => bytes,
        _ => return Err(MISMATCH_FILES),
    };
    let manifest = parse_manifest(&manifest_bytes).map_err(|_| MALFORMED)?;
    if manifest.name != *name || manifest.version != version.version {
        return Err(MALFORMED);
    }
    let access = PayloadAccess::from_store(store, root, &manifest, &version.manifest)
        .map_err(|_| MALFORMED)?;
    let yaml = access.yaml_bytes().map_err(|_| MISMATCH_FILES)?;
    let path = store.root().join(OBJECTS_DIR).join(access.yaml_sha256());
    let (droplet, _) = parse_droplet(yaml, &path).map_err(|_| MALFORMED)?;
    if droplet.name != *name || droplet.version.as_u32() != version.version {
        return Err(MALFORMED);
    }
    // What the droplet reads must be what the manifest lists: a droplet that
    // names a file of its own that the manifest does not list could never be
    // installed, and is refused here instead of in the middle of a run.
    let patches = droplet.patches.values().map(|patch| &patch.file);
    let copied = droplet.files.iter().map(|file| &file.source);
    let listed = |rel: &RelPath| manifest.files.iter().any(|file| file.path == *rel);
    if !patches.chain(copied).all(listed) {
        return Err(MALFORMED);
    }
    access.check_listed_files().map_err(|_| MISMATCH_FILES)?;
    Ok(DiscoveredDroplet {
        droplet,
        path,
        source: DropletSource::Catalog,
        access: Some(access),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::admit::test_support::{anchors, Bench, FakeGpgv};
    use crate::catalog::admit::{admit, FETCH_INDEX_FILE};
    use crate::catalog::anchors::{Anchors, Signer};
    use crate::catalog::build::test_support::{mkdirs, put, yaml, T0};
    use crate::catalog::index::{WithdrawalReason, MANIFEST_TYPE};
    use crate::catalog::reader::read_catalog;
    use crate::catalog::store::Outcome;
    use crate::core::droplet::DROPLET_FORMAT;
    use crate::engine::install::prepare;
    use hyprnux_settings_attest::documents::LocalAnchorName;
    use hyprnux_settings_attest::ids::{UnixTime, DAY_SECONDS};
    use hyprnux_settings_attest::{to_canonical, Timestamp};
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use tempfile::TempDir;

    fn name_of(text: &str) -> DropletName {
        DropletName::new(text.to_string()).unwrap()
    }

    fn pin(seed: &str) -> String {
        Digest::of(seed.as_bytes()).as_str().to_string()
    }

    fn entry(version: u32, seed: &str) -> VersionEntry {
        VersionEntry {
            version,
            format: 1,
            editions: vec![Edition::Community, Edition::Pro, Edition::Enterprise],
            published: Timestamp::from_unix_seconds(T0).unwrap(),
            manifest: Digest::of(seed.as_bytes()),
        }
    }

    fn droplet(name: &str, versions: Vec<VersionEntry>) -> IndexDroplet {
        IndexDroplet {
            name: name_of(name),
            versions,
        }
    }

    fn withdrawal(name: &str, below: Option<u32>) -> Withdrawal {
        Withdrawal {
            name: name_of(name),
            below,
            reason: WithdrawalReason::Broken,
            note: None,
            replaced_by: None,
        }
    }

    fn retained(signer: Signer, name: &str) -> Retained {
        Retained::from_index(&signer, &withdrawal(name, None))
    }

    fn record(
        name: &str,
        version: u32,
        repo: &str,
        pin: Option<&str>,
        status: DropletStatus,
    ) -> AppliedDroplet {
        AppliedDroplet {
            name: name_of(name),
            version,
            applied_at: "2026-12-07T09:30:00Z".parse().unwrap(),
            patches: Vec::new(),
            packages_added: Vec::new(),
            packages_listed: Vec::new(),
            repo: repo.to_string(),
            source_sha256: pin.map(str::to_string),
            files: Vec::new(),
            dirs: Vec::new(),
            status,
            run: String::new(),
        }
    }

    fn picked(choice: Choice) -> (Option<u32>, Option<&'static str>) {
        (choice.version.map(|found| found.version), choice.note)
    }

    // With nothing applied, the choice is the selection: the highest version
    // that is eligible, and the first one passed over says why.
    #[test]
    fn test_choose_takes_the_selection_and_notes_the_version_passed_over() {
        let newer = VersionEntry {
            format: DROPLET_FORMAT + 1,
            ..entry(3, "m3")
        };
        let cam = droplet("cam", vec![entry(1, "m1"), entry(2, "m2"), newer]);
        let choice = choose(&cam, Edition::Community, &[], None, false);
        assert_eq!(picked(choice), (Some(2), Some("needs-newer-engine")));

        let held = [withdrawal("cam", Some(3))];
        let choice = choose(&cam, Edition::Community, &held, None, false);
        assert_eq!(picked(choice), (None, Some("needs-newer-engine")));

        let plain = droplet("cam", vec![entry(1, "m1"), entry(2, "m2")]);
        let choice = choose(&plain, Edition::Community, &[], None, false);
        assert_eq!(picked(choice), (Some(2), None));
        let applied = record(
            "cam",
            1,
            "catalog",
            Some(&pin("m1")),
            DropletStatus::Applied,
        );
        let choice = choose(&plain, Edition::Community, &[], Some(&applied), false);
        assert_eq!(picked(choice), (Some(2), None));
    }

    // A droplet applied from the catalogue and left partial is repaired at
    // the version and the manifest it was laid down from, never moved up.
    #[test]
    fn test_choose_holds_a_partial_catalog_droplet_to_its_own_version() {
        let cam = droplet("cam", vec![entry(1, "m1"), entry(2, "m2")]);
        let partial = |version: u32, seed: &str| {
            record(
                "cam",
                version,
                "catalog",
                Some(&pin(seed)),
                DropletStatus::Partial,
            )
        };
        let choose_for = |record: &AppliedDroplet, held: &[Withdrawal]| {
            picked(choose(&cam, Edition::Community, held, Some(record), false))
        };

        assert_eq!(choose_for(&partial(1, "m1"), &[]), (Some(1), None));
        // The manifest is other bytes, or the version is not listed any more.
        assert_eq!(
            choose_for(&partial(1, "m9"), &[]),
            (None, Some(UNAVAILABLE))
        );
        assert_eq!(
            choose_for(&partial(5, "m5"), &[]),
            (None, Some(UNAVAILABLE))
        );
        // Served as it was, but withdrawn since.
        let held = [withdrawal("cam", Some(2))];
        assert_eq!(
            choose_for(&partial(1, "m1"), &held),
            (None, Some("withdrawn"))
        );

        // Only a pinned record of the catalogue is held: a partial droplet of
        // the package, or one with no pin, takes the selection.
        let packaged = record("cam", 1, "system", Some(&pin("m1")), DropletStatus::Partial);
        assert_eq!(choose_for(&packaged, &[]), (Some(2), None));
        let unpinned = record("cam", 1, "catalog", None, DropletStatus::Partial);
        assert_eq!(choose_for(&unpinned, &[]), (Some(2), None));
    }

    // A stale index serves only what is applied from it, at the same version
    // and the same manifest: no other droplet and no other version.
    #[test]
    fn test_choose_with_a_stale_index_repairs_only_the_pinned_version() {
        let cam = droplet("cam", vec![entry(1, "m1"), entry(2, "m2")]);
        let stale_for = |record: Option<&AppliedDroplet>, held: &[Withdrawal]| {
            picked(choose(&cam, Edition::Community, held, record, true))
        };
        let applied = |repo: &str, seed: Option<&str>| {
            let pin = seed.map(pin);
            record("cam", 1, repo, pin.as_deref(), DropletStatus::Applied)
        };

        assert_eq!(
            stale_for(Some(&applied("catalog", Some("m1"))), &[]),
            (Some(1), None)
        );
        assert_eq!(stale_for(None, &[]), (None, None));
        assert_eq!(
            stale_for(Some(&applied("catalog", Some("m9"))), &[]),
            (None, None)
        );
        assert_eq!(
            stale_for(Some(&applied("catalog", None)), &[]),
            (None, None)
        );
        assert_eq!(
            stale_for(Some(&applied("system", Some("m1"))), &[]),
            (None, None)
        );
        // A withdrawn version is not repaired from a stale index either.
        let held = [withdrawal("cam", Some(2))];
        let withdrawn = applied("catalog", Some("m1"));
        assert_eq!(
            stale_for(Some(&withdrawn), &held),
            (None, Some("withdrawn"))
        );
    }

    // The withdrawals of the package, of the pointer and of the index read
    // are one list, each kept once, in the order they were given.
    #[test]
    fn test_withdrawals_in_force_are_one_list_without_repeats() {
        let first = retained(Signer::Hyprnux, "a");
        let second = retained(Signer::Hyprnux, "b");
        let third = retained(Signer::parse("local:dev").unwrap(), "b");
        let read = CatalogRead {
            state: State::Absent,
            reason: None,
            detail: None,
            signed: None,
            pointer: None,
            withdrawn: vec![second.clone(), third.clone()],
        };
        let shipped = [first.clone(), second.clone()];
        assert_eq!(
            withdrawals_in_force(&shipped, &read),
            vec![first, second, third]
        );
    }

    // The text of a droplet with a patch file and one copied file.
    fn with_payloads(name: &str, version: u32) -> String {
        format!(
            "{}patches:\n  /etc/hyprnux/hyprland.d/40-droplet-{name}.lua:\n    mode: append\n    \
             file: patch.lua\nfiles:\n  - source: files/tuning.yaml\n    \
             target: /etc/libcamera/ipa/tuning.yaml\n",
            yaml(name, version, &[])
        )
    }

    // Ships `cam` with its two payload files at `version` in the publisher's
    // folder; `thing` is the droplet the bench stages itself.
    fn ship_cam(bench: &Bench, version: u32) {
        let root = bench.publisher.as_path();
        let text = with_payloads("cam", version);
        put(root, "droplets/cam/droplet.yaml", text.as_bytes());
        put(root, "droplets/cam/patch.lua", b"-- patch\n");
        put(root, "droplets/cam/files/tuning.yaml", b"a: 1\n");
    }

    // Admits what is staged, `at` seconds after the first time of the tests,
    // as the official signer.
    fn admit_staged(bench: &Bench, at: i64) {
        let anchors = anchors(0);
        let runner = FakeGpgv::official();
        let request = bench.request(&runner, &anchors, T0 + at + 60, &[]);
        let report = admit(&request).unwrap();
        assert_eq!(report.outcome, Outcome::Admitted, "{report:?}");
    }

    // Stages `thing` at `version` with the withdrawals in `withdrawn`, and
    // admits it with the droplets shipped before.
    fn admit_official(bench: &Bench, version: u32, withdrawn: &str) {
        bench.stage(version, 0, withdrawn);
        admit_staged(bench, 0);
    }

    fn read_at(bench: &Bench, now: i64) -> CatalogRead {
        let runner = FakeGpgv::official();
        read_catalog(&bench.store, &runner, &anchors(0), UnixTime(now), None)
    }

    fn load_with(
        bench: &Bench,
        read: &CatalogRead,
        applied: &[AppliedDroplet],
        shipped: &[Retained],
    ) -> Loaded {
        load(&LoadRequest {
            store: &bench.store,
            read,
            edition: Edition::Community,
            applied,
            shipped,
            hold_back: false,
        })
    }

    fn names_of(loaded: &Loaded) -> Vec<String> {
        let names = loaded.droplets.iter().map(|d| d.droplet.name.to_string());
        names.collect()
    }

    fn manifest_pin(read: &CatalogRead, name: &str) -> String {
        let signed = read.signed.as_ref().unwrap();
        let listed = signed.index.droplet(&name_of(name)).unwrap();
        listed.versions[0].manifest.as_str().to_string()
    }

    // A verified catalogue gives a candidate for each droplet, read from the
    // store with the pin of its manifest, and a layer that holds the signer
    // and nothing else.
    #[test]
    fn test_a_verified_catalog_gives_checked_candidates_with_their_pin() {
        let bench = Bench::new("catalog-load-");
        ship_cam(&bench, 2);
        admit_official(&bench, 3, "");
        let read = read_at(&bench, T0 + 120);
        assert_eq!(read.state, State::Verified);
        let found = load_with(&bench, &read, &[], &[]);

        let seen: Vec<(String, u32)> = found
            .droplets
            .iter()
            .map(|d| (d.droplet.name.to_string(), d.droplet.version.as_u32()))
            .collect();
        assert_eq!(seen, vec![("cam".to_string(), 2), ("thing".to_string(), 3)]);
        let objects = bench.store.root().join(OBJECTS_DIR);
        for candidate in &found.droplets {
            assert_eq!(candidate.source, DropletSource::Catalog);
            assert!(candidate.applies());
            assert_eq!(candidate.origin(), "catalog");
            let expected = manifest_pin(&read, candidate.droplet.name.as_str());
            assert_eq!(candidate.source_sha256(), Some(expected.as_str()));
            assert!(candidate.path.starts_with(&objects), "{:?}", candidate.path);
        }
        let only_the_signer = CatalogLayer {
            signer: Some(Signer::Hyprnux),
            ..CatalogLayer::default()
        };
        assert_eq!(found.layer, only_the_signer);
    }

    // The access of a candidate reads from the store, and the install takes
    // its payloads and its pin from there with no change of its own.
    #[test]
    fn test_a_catalog_candidate_is_prepared_with_its_pin_and_its_store_files() {
        let bench = Bench::new("catalog-load-");
        ship_cam(&bench, 2);
        admit_official(&bench, 3, "");
        let read = read_at(&bench, T0 + 120);
        let found = load_with(&bench, &read, &[], &[]);
        let cam = &found.droplets[0];
        assert_eq!(cam.droplet.name.as_str(), "cam");

        let tuning = RelPath::new("files/tuning.yaml".to_string()).unwrap();
        let payload = cam.access.as_ref().unwrap().read(&tuning).unwrap();
        assert_eq!(payload.bytes, b"a: 1\n");

        let writes = prepare(&[cam]).unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].repo, "catalog");
        let expected = manifest_pin(&read, "cam");
        assert_eq!(writes[0].source_sha256.as_deref(), Some(expected.as_str()));
        assert_eq!(writes[0].patches[0].content, b"-- patch\n");
        assert_eq!(writes[0].files[0].content, b"a: 1\n");
    }

    // Withdrawals take a version away whoever published them: the one of the
    // index, the one the pointer kept, the one the package ships. The list in
    // force has each once.
    #[test]
    fn test_withdrawn_versions_are_not_offered_and_the_list_has_no_repeats() {
        let bench = Bench::new("catalog-load-");
        ship_cam(&bench, 2);
        admit_official(&bench, 3, "- name: thing\n  reason: broken\n");
        let read = read_at(&bench, T0 + 120);
        assert_eq!(read.state, State::Verified);
        let shipped = [
            retained(Signer::Hyprnux, "cam"),
            retained(Signer::Hyprnux, "thing"),
        ];
        let found = load_with(&bench, &read, &[], &shipped);
        assert!(found.droplets.is_empty());
        assert_eq!(found.layer.withdrawn, shipped);
        assert_eq!(found.layer.notes.len(), 2);
        assert_eq!(found.layer.notes[&name_of("cam")], "withdrawn");
        assert_eq!(found.layer.notes[&name_of("thing")], "withdrawn");

        // With only the index's own withdrawal, the other droplet stays.
        let found = load_with(&bench, &read, &[], &[]);
        assert_eq!(names_of(&found), vec!["cam"]);
        assert_eq!(found.layer.withdrawn.len(), 1);
        assert_eq!(found.layer.notes[&name_of("thing")], "withdrawn");
    }

    // A withdrawal of a local signer reaches the droplets of that signer's
    // own catalogue and no other; the official one reaches every droplet.
    #[test]
    fn test_a_local_signers_withdrawal_holds_back_only_its_own_catalog() {
        let bench = Bench::new("catalog-load-");
        bench.stage(1, 0, "");
        let anchors = anchors(0);
        let runner = FakeGpgv::developer();
        let request = bench.request_local(&runner, &anchors, T0 + 60, &[]);
        assert_eq!(admit(&request).unwrap().outcome, Outcome::Admitted);
        let dev = LocalAnchorName::parse("dev").unwrap();
        let read = read_catalog(
            &bench.store,
            &runner,
            &anchors,
            UnixTime(T0 + 120),
            Some(&dev),
        );
        assert_eq!(read.state, State::Verified);
        let signer = |text: &str| Signer::parse(text).unwrap();

        let other = [retained(signer("local:other"), "thing")];
        assert_eq!(names_of(&load_with(&bench, &read, &[], &other)), ["thing"]);
        let own = [retained(signer("local:dev"), "thing")];
        assert!(load_with(&bench, &read, &[], &own).droplets.is_empty());
        let official = [retained(Signer::Hyprnux, "thing")];
        assert!(load_with(&bench, &read, &[], &official).droplets.is_empty());
    }

    // A version not published for the edition is passed over with that
    // reason, and nothing is read for it.
    #[test]
    fn test_a_version_not_published_for_the_edition_is_noted() {
        let bench = Bench::new("catalog-load-");
        admit_official(&bench, 3, "");
        let read = read_at(&bench, T0 + 120);
        let found = load(&LoadRequest {
            store: &bench.store,
            read: &read,
            edition: Edition::Pro,
            applied: &[],
            shipped: &[],
            hold_back: false,
        });
        assert!(found.droplets.is_empty());
        assert_eq!(found.layer.notes[&name_of("thing")], "not-in-edition");
    }

    // A version of a higher format than this engine reads is a note, never
    // an error: its yaml is not read at all.
    #[test]
    fn test_a_higher_format_is_noted_as_needing_a_newer_engine() {
        let bench = Bench::new("catalog-load-");
        ship_cam(&bench, 2);
        bench.stage(3, 0, "");
        let path = bench.fetch_path(FETCH_INDEX_FILE);
        let text = fs::read(path).unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&text).unwrap();
        value["droplets"][1]["versions"][0]["format"] = json!(DROPLET_FORMAT + 1);
        let bytes = to_canonical(&value).unwrap();
        put(bench.fetch.root(), FETCH_INDEX_FILE, &bytes);
        admit_staged(&bench, 0);

        let read = read_at(&bench, T0 + 120);
        let found = load_with(&bench, &read, &[], &[]);
        assert_eq!(names_of(&found), vec!["cam"]);
        assert_eq!(found.layer.notes.len(), 1);
        assert_eq!(found.layer.notes[&name_of("thing")], "needs-newer-engine");
    }

    // A catalogue that is not verified gives no candidate, in any of the
    // ways it can fail; the withdrawals hold all the same.
    #[test]
    fn test_a_catalog_that_cannot_be_trusted_gives_no_candidate() {
        let bench = Bench::new("catalog-load-");
        let shipped = [retained(Signer::Hyprnux, "cam")];
        let absent = read_at(&bench, T0 + 120);
        assert_eq!(absent.state, State::Absent);
        let found = load_with(&bench, &absent, &[], &shipped);
        assert!(found.droplets.is_empty());
        assert_eq!(found.layer.withdrawn, shipped);

        admit_official(&bench, 3, "- name: thing\n  reason: broken\n");
        let runner = FakeGpgv::refusing();
        let invalid = read_catalog(&bench.store, &runner, &anchors(0), UnixTime(T0 + 120), None);
        assert_eq!(invalid.state, State::Invalid);
        let found = load_with(&bench, &invalid, &[], &shipped);
        assert!(found.droplets.is_empty());
        // The one the pointer kept, and the one of the package.
        assert_eq!(found.layer.withdrawn.len(), 2);

        let none = Anchors {
            anchors: Vec::new(),
            floor: 0,
            ignored: Vec::new(),
        };
        let runner = FakeGpgv::official();
        let unanchored = read_catalog(&bench.store, &runner, &none, UnixTime(T0 + 120), None);
        assert_eq!(unanchored.state, State::NoAnchor);
        assert!(load_with(&bench, &unanchored, &[], &[]).droplets.is_empty());

        // A read that says verified, and a store that is gone since.
        let verified = read_at(&bench, T0 + 120);
        fs::remove_dir_all(bench.store.root()).unwrap();
        let found = load_with(&bench, &verified, &[], &[]);
        assert!(found.droplets.is_empty());
        assert_eq!(found.layer.withdrawn.len(), 1);
    }

    // A stale index offers no new droplet: only the one applied from it, at
    // its own version and manifest, marked repair-only.
    #[test]
    fn test_a_stale_catalog_only_repairs_what_is_applied_from_it() {
        let bench = Bench::new("catalog-load-");
        ship_cam(&bench, 2);
        admit_official(&bench, 3, "");
        let read = read_at(&bench, T0 + 50 * DAY_SECONDS);
        assert_eq!(read.state, State::Stale);
        let status = DropletStatus::Applied;
        let thing_pin = manifest_pin(&read, "thing");
        let applied = [record("thing", 3, "catalog", Some(&thing_pin), status)];

        let found = load_with(&bench, &read, &applied, &[]);
        assert_eq!(names_of(&found), vec!["thing"]);
        assert!(found.droplets[0].applies());
        assert_eq!(found.droplets[0].source_sha256(), Some(thing_pin.as_str()));
        assert_eq!(found.layer.repair_only.len(), 1);
        assert!(found.layer.repair_only.contains(&name_of("thing")));
        assert!(found.layer.notes.is_empty());

        // Nothing applied from the catalogue: nothing is offered.
        assert!(load_with(&bench, &read, &[], &[]).droplets.is_empty());
        let other_bytes = [record("thing", 3, "catalog", Some(&pin("x")), status)];
        let found = load_with(&bench, &read, &other_bytes, &[]);
        assert!(found.droplets.is_empty() && found.layer.repair_only.is_empty());
        let packaged = [record("thing", 3, "system", Some(&thing_pin), status)];
        assert!(load_with(&bench, &read, &packaged, &[]).droplets.is_empty());
    }

    // With the package's own list of withdrawals unreadable, a verified index
    // is held back like a stale one: nothing new is taken from it, and what is
    // applied from it can still be repaired.
    #[test]
    fn test_a_verified_catalog_is_held_back_to_repairs_when_asked() {
        let bench = Bench::new("catalog-load-");
        ship_cam(&bench, 2);
        admit_official(&bench, 3, "");
        let read = read_at(&bench, T0 + 120);
        assert_eq!(read.state, State::Verified);
        let thing_pin = manifest_pin(&read, "thing");
        let status = DropletStatus::Applied;
        let applied = [record("thing", 3, "catalog", Some(&thing_pin), status)];
        let held = |applied: &[AppliedDroplet]| {
            load(&LoadRequest {
                store: &bench.store,
                read: &read,
                edition: Edition::Community,
                applied,
                shipped: &[],
                hold_back: true,
            })
        };

        let found = held(&applied);
        assert_eq!(names_of(&found), vec!["thing"]);
        assert_eq!(found.droplets[0].source_sha256(), Some(thing_pin.as_str()));
        assert!(found.layer.repair_only.contains(&name_of("thing")));
        assert_eq!(found.layer.repair_only.len(), 1);

        // Nothing applied from the catalogue: nothing new is offered, `cam`
        // included, while the same read without the hold offers both.
        assert!(held(&[]).droplets.is_empty());
        assert_eq!(names_of(&load_with(&bench, &read, &[], &[])).len(), 2);
    }

    // A partial droplet is offered at the version it was laid down at; when
    // the catalogue does not serve those bytes any more, nothing is.
    #[test]
    fn test_a_partial_catalog_droplet_is_offered_only_as_it_was_laid_down() {
        let bench = Bench::new("catalog-load-");
        admit_official(&bench, 3, "");
        let read = read_at(&bench, T0 + 120);
        let status = DropletStatus::Partial;
        let thing_pin = manifest_pin(&read, "thing");

        let same = [record("thing", 3, "catalog", Some(&thing_pin), status)];
        let found = load_with(&bench, &read, &same, &[]);
        assert_eq!(names_of(&found), vec!["thing"]);
        assert!(found.layer.repair_only.is_empty());

        let moved = [record("thing", 3, "catalog", Some(&pin("x")), status)];
        let found = load_with(&bench, &read, &moved, &[]);
        assert!(found.droplets.is_empty());
        assert_eq!(found.layer.notes[&name_of("thing")], UNAVAILABLE);
    }

    fn laid_down_count(bench: &Bench, read: &CatalogRead, applied: &[AppliedDroplet]) -> usize {
        load_with(bench, read, applied, &[]).layer.laid_down.len()
    }

    // A candidate is named as laid down only when it is the very copy a
    // record from the catalogue came from: the same version and, when the
    // record pins a manifest, the same manifest.
    #[test]
    fn test_a_candidate_is_laid_down_only_when_it_is_the_copy_of_the_record() {
        let bench = Bench::new("catalog-load-");
        admit_official(&bench, 3, "");
        let read = read_at(&bench, T0 + 120);
        let status = DropletStatus::Applied;
        let thing_pin = manifest_pin(&read, "thing");

        let exact = [record("thing", 3, "catalog", Some(&thing_pin), status)];
        assert_eq!(laid_down_count(&bench, &read, &exact), 1);
        let unpinned = [record("thing", 3, "catalog", None, status)];
        assert_eq!(laid_down_count(&bench, &read, &unpinned), 1);
        let other_bytes = [record("thing", 3, "catalog", Some(&pin("x")), status)];
        assert_eq!(laid_down_count(&bench, &read, &other_bytes), 0);
        let older = [record("thing", 2, "catalog", Some(&thing_pin), status)];
        assert_eq!(laid_down_count(&bench, &read, &older), 0);
        let packaged = [record("thing", 3, "system", Some(&thing_pin), status)];
        assert_eq!(laid_down_count(&bench, &read, &packaged), 0);
        assert_eq!(laid_down_count(&bench, &read, &[]), 0);
    }

    // An object that is not what the manifest lists leaves its droplet out,
    // with its own note, and no other.
    #[test]
    fn test_a_changed_object_leaves_out_its_droplet_only() {
        let bench = Bench::new("catalog-load-");
        ship_cam(&bench, 2);
        admit_official(&bench, 3, "");
        let read = read_at(&bench, T0 + 120);
        let objects = bench.store.root().join(OBJECTS_DIR);
        let tuning = objects.join(Digest::of(b"a: 1\n").as_str());
        fs::write(&tuning, b"b: 2\n").unwrap();

        let found = load_with(&bench, &read, &[], &[]);
        assert_eq!(names_of(&found), vec!["thing"]);
        assert_eq!(found.layer.notes.len(), 1);
        assert_eq!(found.layer.notes[&name_of("cam")], MISMATCH_FILES);

        // The same when the object is gone, or when it is the manifest.
        fs::remove_file(&tuning).unwrap();
        let found = load_with(&bench, &read, &[], &[]);
        assert_eq!(found.layer.notes[&name_of("cam")], MISMATCH_FILES);
        let name = format!("objects/{}", Digest::of(b"a: 1\n"));
        put(bench.store.root(), &name, b"a: 1\n");
        assert!(load_with(&bench, &read, &[], &[]).layer.notes.is_empty());
        let manifest = objects.join(manifest_pin(&read, "thing"));
        fs::write(&manifest, b"{}").unwrap();
        let found = load_with(&bench, &read, &[], &[]);
        assert_eq!(names_of(&found), vec!["cam"]);
        assert_eq!(found.layer.notes[&name_of("thing")], MISMATCH_FILES);
    }

    // The cleanup keeps, for each record laid down from the catalogue that
    // pins a manifest, that manifest and the files it lists; a record of
    // another origin or without a pin keeps nothing.
    #[test]
    fn test_the_objects_of_what_is_applied_from_the_catalog_are_pinned() {
        let bench = Bench::new("catalog-load-");
        ship_cam(&bench, 2);
        admit_official(&bench, 3, "");
        let read = read_at(&bench, T0 + 120);
        let cam_pin = manifest_pin(&read, "cam");
        let thing_pin = manifest_pin(&read, "thing");
        let status = DropletStatus::Partial;
        let applied = [
            record("cam", 3, "catalog", Some(&cam_pin), status),
            record("thing", 3, "catalog", None, status),
            record("other", 3, "system", Some(&thing_pin), status),
        ];

        let objects = bench.store.root().join(OBJECTS_DIR);
        let listed = parse_manifest(&fs::read(objects.join(&cam_pin)).unwrap()).unwrap();
        let kept = pinned_objects(&bench.store, &applied);
        let cam_manifest = Digest::parse(&cam_pin).unwrap();
        assert_eq!(kept.len(), 1 + listed.files.len());
        assert_eq!(kept[0], cam_manifest);
        assert!(kept.contains(&Digest::of(b"a: 1\n")));
        assert!(kept.contains(&Digest::of(b"-- patch\n")));
        assert!(!kept.contains(&Digest::parse(&thing_pin).unwrap()));
        assert!(pinned_objects(&bench.store, &applied[1..]).is_empty());

        // A manifest the store lost keeps its own digest and nothing else,
        // and a store that is not there keeps the digests the records pin.
        fs::remove_file(objects.join(&cam_pin)).unwrap();
        assert_eq!(pinned_objects(&bench.store, &applied), vec![cam_manifest]);
        let nowhere = Store::new(bench.tmp.path().join("nowhere"), bench.uid);
        assert_eq!(pinned_objects(&nowhere, &applied).len(), 1);
    }

    /// A store of its own with an `objects` folder, for the manifests and the
    /// files a test writes by hand: what admission would never let in.
    struct Objects {
        _tmp: TempDir,
        store: Store,
        root: Arc<File>,
    }

    impl Objects {
        fn new() -> Self {
            let tmp = crate::test_dirs::scratch("catalog-load-");
            let uid = fs::metadata(tmp.path()).unwrap().uid();
            let store = Store::new(tmp.path().join("store"), uid);
            let root = Arc::new(store.ensure().unwrap());
            mkdirs(store.root(), "objects");
            Self {
                _tmp: tmp,
                store,
                root,
            }
        }

        /// Writes `bytes` as an object and gives its digest.
        fn add(&self, bytes: &[u8]) -> Digest {
            let digest = Digest::of(bytes);
            put(self.store.root(), &format!("objects/{digest}"), bytes);
            digest
        }

        /// Writes the manifest of `name` at `version` listing `files` (by
        /// path, in order), and the objects it lists, and reads the version
        /// as the loader does.
        fn read(
            &self,
            name: &str,
            version: u32,
            files: &[(&str, &str)],
            listed_as: (&str, u32),
        ) -> Result<DiscoveredDroplet, &'static str> {
            let listed: Vec<serde_json::Value> = files
                .iter()
                .map(|(path, text)| {
                    let digest = self.add(text.as_bytes());
                    json!({"path": path, "size": text.len(), "sha256": digest.as_str()})
                })
                .collect();
            let manifest = to_canonical(&json!({
                "type": MANIFEST_TYPE,
                "name": listed_as.0,
                "version": listed_as.1,
                "files": listed,
            }))
            .unwrap();
            let digest = self.add(&manifest);
            let found = VersionEntry {
                manifest: digest,
                ..entry(version, "unused")
            };
            candidate(&self.store, &self.root, &name_of(name), &found)
        }
    }

    // The checks on one version, one by one. A candidate comes out only when
    // the manifest, the yaml and the files all agree with the index.
    #[test]
    fn test_a_version_is_read_only_when_everything_agrees_with_the_index() {
        let objects = Objects::new();
        let good = yaml("cam", 1, &[]);
        let alone = [("droplet.yaml", good.as_str())];
        let found = objects.read("cam", 1, &alone, ("cam", 1)).unwrap();
        assert_eq!(found.droplet.name.as_str(), "cam");
        assert_eq!(found.source, DropletSource::Catalog);

        // The manifest names another droplet or version than the index does.
        let list = [("droplet.yaml", good.as_str())];
        assert_eq!(
            objects.read("cam", 1, &list, ("other", 1)).unwrap_err(),
            MALFORMED
        );
        assert_eq!(
            objects.read("cam", 1, &list, ("cam", 2)).unwrap_err(),
            MALFORMED
        );
        // The yaml names another droplet, or another version, than the manifest.
        let other = yaml("other", 1, &[]);
        let list = [("droplet.yaml", other.as_str())];
        assert_eq!(
            objects.read("cam", 1, &list, ("cam", 1)).unwrap_err(),
            MALFORMED
        );
        let newer = yaml("cam", 2, &[]);
        let list = [("droplet.yaml", newer.as_str())];
        assert_eq!(
            objects.read("cam", 1, &list, ("cam", 1)).unwrap_err(),
            MALFORMED
        );
        // The yaml is not a droplet.
        let list = [("droplet.yaml", "name: cam\n")];
        assert_eq!(
            objects.read("cam", 1, &list, ("cam", 1)).unwrap_err(),
            MALFORMED
        );
        // The droplet reads files that its manifest does not list.
        let wants = with_payloads("cam", 1);
        let list = [("droplet.yaml", wants.as_str())];
        assert_eq!(
            objects.read("cam", 1, &list, ("cam", 1)).unwrap_err(),
            MALFORMED
        );
        // With them listed, it reads.
        let list = [
            ("droplet.yaml", wants.as_str()),
            ("files/tuning.yaml", "a: 1\n"),
            ("patch.lua", "-- patch\n"),
        ];
        assert!(objects.read("cam", 1, &list, ("cam", 1)).is_ok());
    }

    // An object that cannot be found, and a manifest that is not one though
    // its digest is the one the index lists.
    #[test]
    fn test_a_missing_object_and_a_manifest_that_is_not_one() {
        let objects = Objects::new();
        let missing = VersionEntry {
            manifest: Digest::of(b"never written"),
            ..entry(1, "unused")
        };
        let result = candidate(&objects.store, &objects.root, &name_of("cam"), &missing);
        assert_eq!(result.unwrap_err(), MISMATCH_FILES);

        let digest = objects.add(b"this is not a manifest");
        let garbage = VersionEntry {
            manifest: digest,
            ..entry(1, "unused")
        };
        let result = candidate(&objects.store, &objects.root, &name_of("cam"), &garbage);
        assert_eq!(result.unwrap_err(), MALFORMED);
    }
}

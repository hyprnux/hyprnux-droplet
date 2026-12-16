//! The catalogue of the machine laid over what the sources found.
//!
//! Every command that plans, lists or shows droplets, and the window, does
//! the same three things right after it has read the sources: it reads the
//! store ([`read_catalog`]), turns what the store holds into candidates
//! ([`load`]), and joins them to the droplets found ([`merge`]). This module
//! is that one call, so that no command has a variant of its own.
//!
//! [`overlay`] reads nothing it is not given: the store, the runner of the
//! signature check, the anchors, the local anchor the configuration chooses,
//! the clock, the edition, the records of what is applied and the withdrawals
//! the package ships all come from the caller, which is how the tests give
//! their own. [`lay_over_system`] gives it the ones of the running system.
//!
//! Nothing here fails. A store that is absent, unreadable, stale, invalid or
//! without an anchor, and a droplet that cannot be read from it, each leave
//! the engine with the droplets of the package, droplet by droplet; the
//! state of the catalogue says why for the commands that show it. Nothing is
//! written, and the only process that can start is the check of the
//! signature.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use hyprnux_policy::attestation::GpgvRunner;
use hyprnux_settings_attest::documents::LocalAnchorName;
use hyprnux_settings_attest::ids::UnixTime;

use super::anchors::Anchors;
use super::check::{load_anchors, AnchorSource, SystemGpgv};
use super::config::ConfigStore;
use super::load::{load, LoadRequest};
use super::merge::merge;
use super::reader::{read_catalog, CatalogRead};
use super::store::{Retained, Store};
use crate::core::discovery::{
    read_shipped_withdrawals, running_as_root, Discovery, SourceSpec, Trust,
};
use crate::core::edition::Edition;
use crate::core::inventory::{catalog_block, CatalogBlock};
use crate::engine::state::AppliedDroplet;

/// What an overlay is given.
pub struct OverlayRequest<'a> {
    /// The store the catalogue is read from.
    pub store: &'a Store,
    /// Runs the check of the signature: the system one in production.
    pub runner: &'a dyn GpgvRunner,
    /// The anchors the index is checked against, read now.
    pub anchors: &'a Anchors,
    /// The local anchor the configuration chooses for a developer's
    /// catalogue, when it names one: a series signed by any other local
    /// anchor is not read, so that a series admitted while the developer's
    /// catalogue was on stops serving once it is turned off or renamed.
    pub chosen: Option<&'a LocalAnchorName>,
    /// The time now: the core reads no clock of its own here.
    pub now: UnixTime,
    /// The edition of the machine.
    pub edition: Edition,
    /// What the state records as applied: a stale index repairs only these,
    /// and a droplet applied from the catalogue is held to its own copy.
    pub applied: &'a [AppliedDroplet],
    /// The withdrawals the package ships.
    pub shipped: &'a [Retained],
    /// Whether the catalogue may only repair what is applied, though its
    /// index is verified: set when the list of withdrawals the package ships
    /// could not be read (see [`LoadRequest::hold_back`]).
    pub hold_back: bool,
}

/// The discovery with the catalogue laid over it, and what the store said.
#[derive(Debug, Clone)]
pub struct Overlaid {
    pub discovery: Discovery,
    /// The read of the store, for the one that shows the state of the
    /// catalogue.
    pub read: CatalogRead,
}

/// Lays the catalogue of `request` over `found`, by the rules of
/// [`super::load`] and [`super::merge`]. Never fails: with nothing usable in
/// the store the droplets found come back as they were, but for the
/// withdrawals the package ships, which hold whatever the store says.
pub fn overlay(found: Discovery, request: &OverlayRequest<'_>) -> Overlaid {
    let read = read_catalog(
        request.store,
        request.runner,
        request.anchors,
        request.now,
        request.chosen,
    );
    let loaded = load(&LoadRequest {
        store: request.store,
        read: &read,
        edition: request.edition,
        applied: request.applied,
        shipped: request.shipped,
        hold_back: request.hold_back,
    });
    Overlaid {
        discovery: merge(found, loaded),
        read,
    }
}

/// [`overlay`] with what the running system gives: the store of the system,
/// its anchors, the clock, `gpgv`, and the withdrawals the system source
/// ships beside its droplets. A withdrawal file that is refused is one issue
/// on the discovery and no withdrawal.
///
/// A clock that cannot be read is the time zero: an index issued after it is
/// then stale, which keeps the repairs and refuses everything new. A
/// configuration that cannot be read chooses no local anchor, so that a
/// series of the developer's is not believed on a guess.
pub fn lay_over_system(
    mut found: Discovery,
    edition: Edition,
    applied: &[AppliedDroplet],
) -> Overlaid {
    let source = SourceSpec::system(Path::new("/"), Trust::root_only());
    let source = if running_as_root() {
        source.chained()
    } else {
        source
    };
    let (shipped, issue) = read_shipped_withdrawals(&[source]);
    // The list the package ships is the second channel of withdrawals, the one
    // a stolen signing key cannot empty. While it cannot be read, a catalogue
    // that withdraws nothing could not be told from one that was emptied, so
    // it is held back to repairs; the droplets of the package are untouched.
    let hold_back = issue.is_some();
    found.issues.extend(issue);
    let store = Store::system();
    let anchors = load_anchors(&AnchorSource::System);
    let config = ConfigStore::system().load().unwrap_or_default();
    overlay(
        found,
        &OverlayRequest {
            store: &store,
            runner: &SystemGpgv,
            anchors: &anchors,
            chosen: config.developer.signer(),
            now: clock(),
            edition,
            applied,
            shipped: &shipped,
            hold_back,
        },
    )
}

/// What the inventory says of the catalogue of this machine, for the `read`
/// of the same run: the last admission and the configuration are read now,
/// from the system store and the system file. A store or a file that cannot
/// be read leaves the status unknown or the configuration at its defaults,
/// and says so nowhere else: this is a view, never a decision. `None` when
/// there is nothing to show (see [`catalog_block`]).
pub fn system_block(read: &CatalogRead) -> Option<CatalogBlock> {
    let store = Store::system();
    let status = store
        .open()
        .ok()
        .flatten()
        .and_then(|root| store.read_status(&root).ok().flatten());
    let config = ConfigStore::system().load().unwrap_or_default();
    catalog_block(read, status.as_ref(), &config)
}

/// The time now, in whole seconds.
fn clock() -> UnixTime {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_secs()).ok())
        .unwrap_or(0);
    UnixTime(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::admit::test_support::{admitted, anchors, Bench, FakeGpgv};
    use crate::catalog::build::test_support::{yaml, T0};
    use crate::catalog::verify::State as IndexState;
    use crate::core::discovery::{parse_droplet, CatalogLayer, DiscoveredDroplet, DropletSource};
    use crate::core::hardware::{CpuInfo, DmiInfo, Hardware, PciDevice};
    use crate::core::system::SystemFacts;
    use crate::core::types::{DropletName, PciClass, PciDeviceId, PciVendorId};
    use crate::engine::plan::{plan, DropletAction, Plan};
    use crate::engine::state::{DropletStatus, State};
    use hyprnux_settings_attest::ids::DAY_SECONDS;
    use std::path::PathBuf;

    /// How the store reads in a case of the matrix.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Index {
        Verified,
        Stale,
        Invalid,
        Absent,
        NoAnchor,
    }

    /// A machine with a PCI device of vendor 8086, which the droplet `thing`
    /// of the bench looks for.
    fn machine() -> Hardware {
        Hardware {
            pci_devices: vec![PciDevice {
                slot: "0000:00:02.0".to_string(),
                vendor: PciVendorId::new("8086".to_string()).unwrap(),
                device: PciDeviceId::new("a0f0".to_string()).unwrap(),
                class: PciClass::new("0300".to_string()).unwrap(),
            }],
            acpi_devices: Vec::new(),
            fingerprint_reader: false,
            dmi: DmiInfo {
                sys_vendor: String::new(),
                product_name: String::new(),
                product_version: String::new(),
                product_family: String::new(),
                bios_version: String::new(),
            },
            cpu: CpuInfo {
                vendor_id: String::new(),
                family: 0,
                model: 0,
                model_name: String::new(),
            },
        }
    }

    fn facts() -> SystemFacts {
        SystemFacts {
            kernels: Ok(Vec::new()),
            packages: Ok(Default::default()),
            notes: Vec::new(),
        }
    }

    /// The copy of `thing` the package ships, at `version`.
    fn packaged(version: u32) -> DiscoveredDroplet {
        let path = PathBuf::from("/usr/share/hyprnux/droplets/thing/droplet.yaml");
        let (droplet, _) = parse_droplet(yaml("thing", version, &[]).into_bytes(), &path).unwrap();
        DiscoveredDroplet {
            droplet,
            path,
            source: DropletSource::System,
            access: None,
        }
    }

    fn thing() -> DropletName {
        DropletName::new("thing".to_string()).unwrap()
    }

    /// The record of `thing` at version 3, laid down from the catalogue with
    /// `pin` (none for a record an older engine wrote).
    fn record(status: DropletStatus, pin: Option<&str>) -> AppliedDroplet {
        AppliedDroplet {
            name: thing(),
            version: 3,
            applied_at: "2026-12-07T09:30:00Z".parse().unwrap(),
            patches: Vec::new(),
            packages_added: Vec::new(),
            packages_listed: Vec::new(),
            repo: "catalog".to_string(),
            source_sha256: pin.map(str::to_string),
            files: Vec::new(),
            dirs: Vec::new(),
            status,
            run: String::new(),
        }
    }

    /// The digest of the manifest of `thing` in the index held, which the
    /// official signer's fake accepts.
    fn manifest_pin(bench: &Bench) -> String {
        let read = read_catalog(
            &bench.store,
            &FakeGpgv::official(),
            &anchors(0),
            UnixTime(T0 + 120),
            None,
        );
        let signed = read.signed.unwrap();
        let listed = signed.index.droplet(&thing()).unwrap();
        listed.versions[0].manifest.as_str().to_string()
    }

    /// The plan of the machine with `record` in its state, the package
    /// shipping `thing` at `package` and the store read as `index` says. The
    /// store holds `thing` at version 3, except for `Index::Absent`.
    fn planned(
        index: Index,
        record: impl FnOnce(&str) -> AppliedDroplet,
        package: u32,
    ) -> (Plan, Overlaid) {
        let bench = Bench::new("catalog-overlay-");
        let pin = if index == Index::Absent {
            "1".repeat(64)
        } else {
            admitted(&bench, 3, 0, &[]);
            manifest_pin(&bench)
        };
        let mut state = State::new();
        state.add_droplet(record(&pin));

        let (runner, held, now) = match index {
            Index::Verified | Index::Absent => (FakeGpgv::official(), anchors(0), T0 + 120),
            Index::Stale => (FakeGpgv::official(), anchors(0), T0 + 50 * DAY_SECONDS),
            Index::Invalid => (FakeGpgv::refusing(), anchors(0), T0 + 120),
            Index::NoAnchor => (FakeGpgv::official(), Anchors::default(), T0 + 120),
        };
        let found = Discovery {
            droplets: vec![packaged(package)],
            ..Discovery::default()
        };
        let overlaid = overlay(
            found,
            &OverlayRequest {
                store: &bench.store,
                runner: &runner,
                anchors: &held,
                chosen: None,
                now: UnixTime(now),
                edition: Edition::Community,
                applied: &state.applied_droplets,
                shipped: &[],
                hold_back: false,
            },
        );
        let run = plan(
            &overlaid.discovery,
            &machine(),
            &facts(),
            &state,
            Edition::Community,
        )
        .unwrap();
        (run, overlaid)
    }

    /// The steps of a plan as the action, the source, the version and the
    /// version recorded.
    fn steps_of(run: &Plan) -> Vec<(DropletAction, String, u32, Option<u32>)> {
        run.steps
            .iter()
            .map(|s| (s.action, s.source.clone(), s.version, s.from_version))
            .collect()
    }

    // The matrix of the design: the state of the index, the status of the
    // record laid down from the catalogue, and the version the package ships
    // next to it. With a catalogue that serves the record (verified or
    // stale), its own copy is the one in force at any package version: an
    // applied droplet has no step and a partial one is repaired from the
    // catalogue. With any other state the package copy wins, and the plan
    // gives the droplet no step at all and says it is unavailable.
    #[test]
    fn test_the_plan_of_a_record_from_the_catalog_in_every_state() {
        let indexes = [
            Index::Verified,
            Index::Stale,
            Index::Invalid,
            Index::Absent,
            Index::NoAnchor,
        ];
        for index in indexes {
            for status in [DropletStatus::Applied, DropletStatus::Partial] {
                for package in [2, 3, 4] {
                    let (run, _) = planned(index, |pin| record(status, Some(pin)), package);
                    let case = format!("{index:?} {status:?} package v{package}");
                    let steps = steps_of(&run);
                    match (index, status) {
                        (Index::Verified | Index::Stale, DropletStatus::Applied) => {
                            assert!(steps.is_empty(), "{case}: {steps:?}");
                            assert_eq!(run.already_applied, ["thing"], "{case}");
                            assert!(run.catalog_unavailable.is_empty(), "{case}");
                        }
                        (Index::Verified | Index::Stale, DropletStatus::Partial) => {
                            let repair = (DropletAction::Repair, "catalog".to_string(), 3, Some(3));
                            assert_eq!(steps, [repair], "{case}");
                            assert!(run.already_applied.is_empty(), "{case}");
                            assert!(run.catalog_unavailable.is_empty(), "{case}");
                        }
                        _ => {
                            assert!(steps.is_empty(), "{case}: {steps:?}");
                            assert!(run.already_applied.is_empty(), "{case}");
                            assert_eq!(run.catalog_unavailable, ["thing"], "{case}");
                        }
                    }
                }
            }
        }
    }

    // A record that pins no manifest is repaired only under a verified index
    // and at an equal version: a stale index serves no copy of it, and an
    // index that moved on to another version leaves it as it is.
    #[test]
    fn test_a_record_without_a_pin_is_repaired_only_under_a_verified_index() {
        let partial = |_: &str| record(DropletStatus::Partial, None);
        let (run, _) = planned(Index::Verified, partial, 2);
        let repair = (DropletAction::Repair, "catalog".to_string(), 3, Some(3));
        assert_eq!(steps_of(&run), [repair]);

        for index in [Index::Stale, Index::Invalid, Index::Absent, Index::NoAnchor] {
            let (run, _) = planned(index, partial, 2);
            assert!(run.steps.is_empty(), "{index:?}");
            assert_eq!(run.catalog_unavailable, ["thing"], "{index:?}");
        }

        // The package at the version of the record, and no catalogue: the
        // package copy is not the record's, so nothing is done with it.
        let (run, _) = planned(Index::Absent, partial, 3);
        assert!(run.steps.is_empty());
        assert_eq!(run.catalog_unavailable, ["thing"]);
    }

    // A droplet the catalogue never laid down is moved by the copy in force
    // as before: whatever the state of the catalogue, the package copy that
    // is newer than the record upgrades it, and nothing is held back.
    #[test]
    fn test_a_record_of_the_package_is_planned_as_before_in_every_state() {
        let of_package = |_: &str| {
            let mut found = record(DropletStatus::Applied, None);
            found.repo = "system".to_string();
            found.version = 2;
            found
        };
        let upgrade = (DropletAction::Upgrade, "system".to_string(), 3, Some(2));
        let indexes = [
            Index::Verified,
            Index::Stale,
            Index::Invalid,
            Index::Absent,
            Index::NoAnchor,
        ];
        for index in indexes {
            let (run, overlaid) = planned(index, of_package, 3);
            assert_eq!(steps_of(&run), std::slice::from_ref(&upgrade), "{index:?}");
            assert!(run.catalog_unavailable.is_empty(), "{index:?}");
            assert!(overlaid.discovery.package_copies.is_empty(), "{index:?}");
        }
    }

    // A droplet laid down from a series that a local anchor signed is
    // repaired from it only while the configuration chooses that anchor. With
    // the developer's catalogue off, or naming another anchor, the series is
    // not read, the droplet has no candidate and no step, and the plan lists
    // it as unavailable.
    #[test]
    fn test_a_local_series_serves_only_while_its_anchor_is_chosen() {
        let bench = Bench::new("catalog-overlay-");
        bench.stage(3, 0, "");
        let runner = FakeGpgv::developer();
        let held = anchors(0);
        let request = bench.request_local(&runner, &held, T0 + 60, &[]);
        crate::catalog::admit::admit(&request).unwrap();
        let dev = LocalAnchorName::parse("dev").unwrap();
        let other = LocalAnchorName::parse("other").unwrap();
        let now = UnixTime(T0 + 120);
        let read = read_catalog(&bench.store, &runner, &held, now, Some(&dev));
        let signed = read.signed.unwrap();
        let listed = signed.index.droplet(&thing()).unwrap();
        let pin = listed.versions[0].manifest.as_str().to_string();

        for (chosen, serves) in [(Some(&dev), true), (None, false), (Some(&other), false)] {
            let mut state = State::new();
            state.add_droplet(record(DropletStatus::Partial, Some(pin.as_str())));
            let found = Discovery {
                droplets: vec![packaged(2)],
                ..Discovery::default()
            };
            let overlaid = overlay(
                found,
                &OverlayRequest {
                    store: &bench.store,
                    runner: &runner,
                    anchors: &held,
                    chosen,
                    now,
                    edition: Edition::Community,
                    applied: &state.applied_droplets,
                    shipped: &[],
                    hold_back: false,
                },
            );
            let run = plan(
                &overlaid.discovery,
                &machine(),
                &facts(),
                &state,
                Edition::Community,
            )
            .unwrap();
            let case = format!("{chosen:?}");
            if serves {
                assert_eq!(overlaid.read.state, IndexState::Verified, "{case}");
                let repair = (DropletAction::Repair, "catalog".to_string(), 3, Some(3));
                assert_eq!(steps_of(&run), [repair], "{case}");
                assert!(run.catalog_unavailable.is_empty(), "{case}");
            } else {
                assert_eq!(overlaid.read.state, IndexState::Invalid, "{case}");
                assert_eq!(overlaid.read.reason, Some("local-not-chosen"), "{case}");
                assert!(overlaid.discovery.catalog.laid_down.is_empty(), "{case}");
                assert!(run.steps.is_empty(), "{case}: {:?}", run.steps);
                assert_eq!(run.catalog_unavailable, ["thing"], "{case}");
            }
        }
    }

    // An index that no longer lists the version applied, only an older one,
    // never takes a record laid down from the catalogue down to it, whatever
    // the package ships next to it: no step, and the plan says the droplet is
    // unavailable.
    #[test]
    fn test_an_index_that_lost_the_version_applied_gives_no_downgrade() {
        let record_at_4 = |pin: &str| {
            let mut found = record(DropletStatus::Applied, Some(pin));
            found.version = 4;
            found
        };
        for index in [Index::Verified, Index::Stale] {
            for package in [2, 4, 5] {
                let (run, _) = planned(index, record_at_4, package);
                let case = format!("{index:?} package v{package}");
                assert!(run.steps.is_empty(), "{case}: {:?}", run.steps);
                assert!(run.already_applied.is_empty(), "{case}");
                assert_eq!(run.catalog_unavailable, ["thing"], "{case}");
            }
        }
    }

    // A copy of the same version as the whole record but of another manifest
    // than the one it pins is not the copy it came from: it repairs nothing,
    // and the plan lists the droplet as unavailable.
    #[test]
    fn test_a_copy_of_another_manifest_is_not_the_one_the_record_came_from() {
        let other_pin = "1".repeat(64);
        let record_of_other = |_: &str| record(DropletStatus::Applied, Some(other_pin.as_str()));
        let (run, overlaid) = planned(Index::Verified, record_of_other, 2);
        assert_eq!(overlaid.read.state, IndexState::Verified);
        assert!(overlaid.discovery.catalog.laid_down.is_empty());
        assert!(run.steps.is_empty(), "{:?}", run.steps);
        assert!(run.already_applied.is_empty());
        assert_eq!(run.catalog_unavailable, ["thing"]);
    }

    // A withdrawal in force that names the version applied is the one way
    // down: the index offers no copy of that version, the package copy is
    // held back as well, and the droplet is neither lowered nor listed as
    // unavailable, since it never reaches the plan.
    #[test]
    fn test_a_withdrawal_of_the_version_applied_leaves_the_droplet_out() {
        let bench = Bench::new("catalog-overlay-");
        bench.stage(3, 0, "- name: thing\n  below: 5\n  reason: broken\n");
        let runner = FakeGpgv::official();
        let held = anchors(0);
        let request = bench.request(&runner, &held, T0 + 60, &[]);
        crate::catalog::admit::admit(&request).unwrap();
        let pin = manifest_pin(&bench);
        let mut state = State::new();
        let mut applied = record(DropletStatus::Applied, Some(pin.as_str()));
        applied.version = 4;
        state.add_droplet(applied);
        let found = Discovery {
            droplets: vec![packaged(2)],
            ..Discovery::default()
        };
        let overlaid = overlay(
            found,
            &OverlayRequest {
                store: &bench.store,
                runner: &runner,
                anchors: &held,
                chosen: None,
                now: UnixTime(T0 + 120),
                edition: Edition::Community,
                applied: &state.applied_droplets,
                shipped: &[],
                hold_back: false,
            },
        );
        let run = plan(
            &overlaid.discovery,
            &machine(),
            &facts(),
            &state,
            Edition::Community,
        )
        .unwrap();

        assert_eq!(overlaid.read.state, IndexState::Verified);
        assert_eq!(overlaid.discovery.catalog.withdrawn.len(), 1);
        assert_eq!(overlaid.discovery.catalog.notes[&thing()], "withdrawn");
        assert!(run.steps.is_empty(), "{:?}", run.steps);
        assert!(run.already_applied.is_empty());
        assert!(run.catalog_unavailable.is_empty());
    }

    // With nothing usable in the store, the discovery comes back as it was
    // and the read says why.
    #[test]
    fn test_nothing_usable_in_the_store_leaves_the_discovery_as_it_was() {
        let bench = Bench::new("catalog-overlay-");
        let found = Discovery {
            droplets: vec![packaged(2)],
            ..Discovery::default()
        };
        let overlaid = overlay(
            found,
            &OverlayRequest {
                store: &bench.store,
                runner: &FakeGpgv::official(),
                anchors: &anchors(0),
                chosen: None,
                now: UnixTime(T0 + 120),
                edition: Edition::Community,
                applied: &[],
                shipped: &[],
                hold_back: false,
            },
        );
        let seen: Vec<_> = overlaid
            .discovery
            .droplets
            .iter()
            .map(|d| d.source.label())
            .collect();
        assert_eq!(seen, ["system"]);
        assert!(overlaid.discovery.issues.is_empty());
        assert!(overlaid.discovery.package_copies.is_empty());
        assert_eq!(overlaid.discovery.catalog, CatalogLayer::default());
        assert_eq!(overlaid.read.state, IndexState::Absent);
    }
}

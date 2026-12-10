//! The catalogue of the machine laid over what the sources found.
//!
//! Every command that plans, lists or shows droplets, and the window, does
//! the same three things right after it has read the sources: it reads the
//! store ([`read_catalog`]), turns what the store holds into candidates
//! ([`load`]), and joins them to the droplets found ([`merge`]). This module
//! is that one call, so that no command has a variant of its own.
//!
//! [`overlay`] reads nothing it is not given: the store, the runner of the
//! signature check, the anchors, the clock, the edition, the records of what
//! is applied and the withdrawals the package ships all come from the
//! caller, which is how the tests give their own. [`lay_over_system`] gives
//! it the ones of the running system.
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
    /// The time now: the core reads no clock of its own here.
    pub now: UnixTime,
    /// The edition of the machine.
    pub edition: Edition,
    /// What the state records as applied: a stale index repairs only these,
    /// and a droplet applied from the catalogue is held to its own copy.
    pub applied: &'a [AppliedDroplet],
    /// The withdrawals the package ships.
    pub shipped: &'a [Retained],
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
    let read = read_catalog(request.store, request.runner, request.anchors, request.now);
    let loaded = load(&LoadRequest {
        store: request.store,
        read: &read,
        edition: request.edition,
        applied: request.applied,
        shipped: request.shipped,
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
/// then stale, which keeps the repairs and refuses everything new.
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
    found.issues.extend(issue);
    let store = Store::system();
    let anchors = load_anchors(&AnchorSource::System);
    overlay(
        found,
        &OverlayRequest {
            store: &store,
            runner: &SystemGpgv,
            anchors: &anchors,
            now: clock(),
            edition,
            applied,
            shipped: &shipped,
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
                now: UnixTime(now),
                edition: Edition::Community,
                applied: &state.applied_droplets,
                shipped: &[],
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
                now: UnixTime(T0 + 120),
                edition: Edition::Community,
                applied: &[],
                shipped: &[],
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

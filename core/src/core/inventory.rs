//! The inventory: what the machine has and what each droplet would do about
//! it, as one typed value whose JSON is the contract with the Settings pages
//! (`inventory --json`, schema 1).
//!
//! [`assemble`] is a pure function. It takes what the caller has already
//! read (edition, hardware, device scan, discovered droplets, system facts,
//! state) and reads nothing itself, so the tests need neither root nor a real
//! machine. It reuses the resolver the dry run uses, so a droplet the
//! inventory calls `available` is a droplet `install` would apply.
//!
//! Every closed list of the contract is a Rust enum renamed to its exact
//! snake_case word, and every struct lists its fields in the order the JSON
//! shows them. Nothing here is a free `json!` value: a field cannot appear,
//! vanish or change type without a compile error or a failing test.
//!
//! Privacy: the machine block holds the maker and the model only, never the
//! BIOS, the CPU, a serial number or a UUID. Blocked droplets are reported by
//! code only, never by the engine's free text or its paths.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;

use super::compat::{droplet_compat, runs_pacman_install, CompatCode};
use super::devices::{clean_text, Bus, DeviceScan, PciIds, ScannedDevice};
use super::discovery::{CatalogLayer, DiscoveredDroplet, Discovery, DropletSource};
use super::droplet::Droplet;
use super::edition::Edition;
use super::family::Family;
use super::hardware::{dmi_text, DmiInfo, Hardware};
use super::resolver::{self, ExclusionReason, ResolutionResult};
use super::selector::Selector;
use super::system::{BlockReason, SystemFacts, SystemUpdates};
use super::types::DropletName;
use crate::catalog::config::CatalogConfig;
use crate::catalog::index::WithdrawalReason;
use crate::catalog::reader::CatalogRead;
use crate::catalog::select::Skip;
use crate::catalog::store::{CatalogStatus, Origin, Outcome};
use crate::catalog::verify::State as IndexState;
use crate::engine::disable::undo_plan;
use crate::engine::plan::is_catalog_unavailable;
use crate::engine::state::{AppliedDroplet, DropletStatus, RecordOrigin, State};
use crate::error::DropletError;

/// The schema this version writes. Settings accepts this value only, so a
/// change of meaning, a renamed key or a new value in a closed list that has
/// no fallback must raise it.
pub const INVENTORY_SCHEMA: u32 = 1;

/// The whole inventory. The `catalog` key is there only when the machine has
/// a catalogue store or a record of a look at one ([`catalog_block`]):
/// Settings reads its absence as "no catalog".
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Inventory {
    pub schema: u32,
    pub edition: &'static str,
    /// True when the resolver refused the droplet set (a conflict or a
    /// missing requirement): the droplet states are then the plain
    /// selector-and-edition match, and Install is greyed out.
    pub resolution_error: bool,
    pub machine: Machine,
    pub devices: Vec<DeviceRow>,
    pub droplets: Vec<DropletRow>,
    pub last_run: Option<LastRun>,
    /// What the catalogue is and when it was last looked at. Absent from the
    /// JSON when `None`. [`assemble`] leaves it `None`: it reads nothing, so
    /// the caller that read the store sets it (see [`catalog_block`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog: Option<CatalogBlock>,
}

/// The model of the computer, for a title and a copied report. Each text is
/// `None` when the firmware left it empty or filled in a placeholder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Machine {
    pub vendor: Option<String>,
    pub model: Option<String>,
    pub version: Option<String>,
    pub family: Option<String>,
}

/// One piece of hardware the Settings pages show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeviceRow {
    /// `pci:<slot>`, `usb:<sysfs name>` or `acpi:<hid>`.
    pub id: String,
    /// `None` only for a device that a droplet without a family links to.
    pub family: Option<Family>,
    pub name: String,
    pub bus: Bus,
    pub hw_id: String,
    pub driver: Option<String>,
    pub state: DeviceState,
    /// The strongest droplet linked to this device, if any.
    pub droplet: Option<String>,
    pub droplet_state: Option<DropletState>,
}

/// What the system does about a device, in the order the rules apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceState {
    /// A linked droplet is applied whole.
    Applied,
    /// A linked droplet is available or partial: it comes before the kernel
    /// driver, since a camera can have its driver and still lack its stack.
    Available,
    /// A kernel driver (or libfprint for a fingerprint reader) holds it.
    KernelDriver,
    /// Nothing handles it.
    Unsupported,
}

/// What a droplet is on this machine, declared in the order the droplet list
/// is sorted: the variant order is the sort order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DropletState {
    /// Recorded in the state with something left to repair.
    Partial,
    /// Recorded in the state, whole.
    Applied,
    /// Matches this machine and `install` would apply it.
    Available,
    /// Matches this machine but a system check refuses it.
    Blocked,
    /// Matches this machine but not this edition.
    OtherEdition,
}

impl DropletState {
    /// True for a droplet the state records, whole or partial.
    const fn is_recorded(self) -> bool {
        matches!(self, DropletState::Partial | DropletState::Applied)
    }

    /// How strongly a droplet claims a device: applied, then partial, then
    /// available, then blocked, then other edition. Lower is stronger.
    const fn strength(self) -> u8 {
        match self {
            DropletState::Applied => 0,
            DropletState::Partial => 1,
            DropletState::Available => 2,
            DropletState::Blocked => 3,
            DropletState::OtherEdition => 4,
        }
    }
}

/// One droplet of the machine's list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DropletRow {
    pub name: String,
    pub state: DropletState,
    pub family: Option<Family>,
    pub source: SourceKind,
    /// True while a source `install` applies still ships the droplet. False
    /// when only the state knows it (or only a source `install` never
    /// applies): Settings then offers Remove only.
    pub shipped: bool,
    /// The withdrawal that holds back the version of this row (the one
    /// applied, or else the one in force), `null` when there is none. A
    /// withdrawn droplet that is applied keeps working and is never removed
    /// by itself.
    pub withdrawn: Option<Withdrawn>,
    /// True when the droplet was applied from the catalogue and the catalogue
    /// does not serve that copy now: the plan gives it no step and leaves
    /// what is applied alone.
    pub catalog_unavailable: bool,
    /// True when the catalogue and the package ship the same version of the
    /// droplet with different files. Absent from the JSON when false.
    #[serde(skip_serializing_if = "is_false")]
    pub differs: bool,
    pub description: String,
    pub blocked: Vec<BlockCode>,
    /// Why an applied or partial droplet may not work on this machine's
    /// kernels, from [`droplet_compat`]. Absent from the JSON when empty:
    /// Settings reads an absent key as nothing to report.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub compat: Vec<CompatCode>,
    pub editions: Vec<Edition>,
    pub targets: Vec<Target>,
    /// The `id` of every device row this droplet is linked to.
    pub device_ids: Vec<String>,
    pub requires: Vec<String>,
    /// Applied or partial droplets that require this one.
    pub required_by: Vec<String>,
    pub changes: Changes,
}

/// Where a droplet comes from, for the choice of its description text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// Shipped by the system package.
    System,
    /// A local folder.
    Local,
    /// A verified catalog: a droplet read from it, or a record of the state
    /// that was applied from it.
    Catalog,
}

/// Serde's test for a flag that is written only when it is set.
fn is_false(flag: &bool) -> bool {
    !*flag
}

/// The state of the catalogue, as read now: the five states of the
/// verification, each in snake_case. `stale` is worked out at each read from
/// the expiry date of the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogState {
    /// Signed by an anchor and within its dates.
    Verified,
    /// Signed, but expired or issued in the future.
    Stale,
    /// Present, but it does not verify.
    Invalid,
    /// Never admitted.
    Absent,
    /// No anchor is installed.
    NoAnchor,
}

impl CatalogState {
    /// The word of one verification state. Exhaustive on purpose: a state the
    /// verification gains must get its word here before the crate compiles.
    pub const fn of(state: IndexState) -> Self {
        match state {
            IndexState::Verified => Self::Verified,
            IndexState::Stale => Self::Stale,
            IndexState::Invalid => Self::Invalid,
            IndexState::Absent => Self::Absent,
            IndexState::NoAnchor => Self::NoAnchor,
        }
    }
}

/// What the last look at the catalogue came to: the words of the admission
/// (`admitted`, `unchanged`, `fetch_failed`...) with `never_checked` for a
/// machine where none has run. The admission writes them with hyphens in its
/// own files; this contract writes them in snake_case like every other list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckResult {
    /// No admission has run yet.
    NeverChecked,
    Admitted,
    Unchanged,
    Unreachable,
    HttpError,
    TooLarge,
    BadSignature,
    Off,
    FetchFailed,
    Invalid,
    NoAnchor,
    Stale,
    Clock,
    LocalNotChosen,
    BelowFloor,
    BadFiles,
    StoreFull,
    StoreError,
}

impl CheckResult {
    /// The word of one admission outcome. Exhaustive on purpose, like
    /// [`CatalogState::of`].
    pub const fn of(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Admitted => Self::Admitted,
            Outcome::Unchanged => Self::Unchanged,
            Outcome::Unreachable => Self::Unreachable,
            Outcome::HttpError => Self::HttpError,
            Outcome::TooLarge => Self::TooLarge,
            Outcome::BadSignature => Self::BadSignature,
            Outcome::Off => Self::Off,
            Outcome::FetchFailed => Self::FetchFailed,
            Outcome::Invalid => Self::Invalid,
            Outcome::NoAnchor => Self::NoAnchor,
            Outcome::Stale => Self::Stale,
            Outcome::Clock => Self::Clock,
            Outcome::LocalNotChosen => Self::LocalNotChosen,
            Outcome::BelowFloor => Self::BelowFloor,
            Outcome::BadFiles => Self::BadFiles,
            Outcome::StoreFull => Self::StoreFull,
            Outcome::StoreError => Self::StoreError,
        }
    }
}

/// The last look at the catalogue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LastCheck {
    /// When the admission looked, RFC 3339, UTC, whole seconds; `None` when
    /// it never did.
    pub at: Option<String>,
    pub result: CheckResult,
}

/// The `catalog` block of `inventory --json`: what the Settings pages show
/// about the catalogue. Only the inventory carries it; `status --json` does
/// not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CatalogBlock {
    pub state: CatalogState,
    /// Why an invalid index was refused, from the closed list of the
    /// verification, in snake_case; `None` in every other state.
    pub reason: Option<String>,
    /// Who signed the index: `hyprnux` or `local:<name>`; `None` when no
    /// index is held.
    pub signer: Option<String>,
    /// Where the catalogue is fetched from, as configured.
    pub source: String,
    /// Whether the automatic search is on.
    pub auto: bool,
    /// The series of the index held; `None` when none is.
    pub serial: Option<u64>,
    /// When that index was issued, RFC 3339, UTC, whole seconds.
    pub issued: Option<String>,
    /// When that index expires, in the same form.
    pub expires: Option<String>,
    /// How many droplets that index lists.
    pub known: Option<usize>,
    pub last_check: LastCheck,
}

/// The `catalog` block of the inventory, from what the reader found now, the
/// status of the last admission and the configuration. `None` when there is
/// nothing to show: no catalogue was ever admitted and no look at one is
/// recorded, so that a machine without a catalogue has the output it always
/// had.
///
/// The signer and the series are the ones of the pointer, which names the
/// index the store holds even when that index no longer verifies; the dates
/// and the count are the index's own, so they are there only when its
/// signature checked. The reason is shown only for an `invalid` state, in
/// snake_case.
pub fn catalog_block(
    read: &CatalogRead,
    last: Option<&CatalogStatus>,
    config: &CatalogConfig,
) -> Option<CatalogBlock> {
    if read.state == IndexState::Absent && last.is_none() {
        return None;
    }
    let held = read.pointer.as_ref();
    let index = read.signed.as_ref().map(|signed| &signed.index);
    let reason = match read.state {
        IndexState::Invalid => read.reason.map(|word| word.replace('-', "_")),
        _ => None,
    };
    Some(CatalogBlock {
        state: CatalogState::of(read.state),
        reason,
        signer: held.map(|pointer| pointer.anchor.to_string()),
        source: config.source.as_str().to_string(),
        auto: config.auto,
        serial: held.map(|pointer| pointer.serial),
        issued: index.map(|index| index.issued.as_str().to_string()),
        expires: index.map(|index| index.expires.as_str().to_string()),
        known: index.map(|index| index.droplets.len()),
        last_check: LastCheck {
            at: last.map(|status| status.last_check.clone()),
            result: last.map_or(CheckResult::NeverChecked, |status| {
                CheckResult::of(status.outcome)
            }),
        },
    })
}

/// Why a version of a droplet was withdrawn, by the package or by the catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Withdrawn {
    pub reason: WithdrawnReason,
    pub note: Option<String>,
    pub replaced_by: Option<String>,
}

/// The closed list of withdrawal reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WithdrawnReason {
    Malicious,
    Vulnerable,
    Superseded,
    Broken,
    Other,
}

impl WithdrawnReason {
    /// The word of one reason of the index. Exhaustive on purpose, like
    /// [`CatalogState::of`].
    const fn of(reason: WithdrawalReason) -> Self {
        match reason {
            WithdrawalReason::Malicious => Self::Malicious,
            WithdrawalReason::Vulnerable => Self::Vulnerable,
            WithdrawalReason::Superseded => Self::Superseded,
            WithdrawalReason::Broken => Self::Broken,
            WithdrawalReason::Other => Self::Other,
        }
    }
}

/// Why a droplet that matches the machine cannot be applied: one closed code
/// per kind of check, never the engine's text, a module name or a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockCode {
    KernelTooOld,
    NoBootKernel,
    KernelsUnreadable,
    ModuleIndexUnreadable,
    ModuleMasked,
    ModuleMissing,
    ExternalModule,
    PackagePresent,
    PackagesUnreadable,
    /// System updates are pending and an install would run `pacman -S`.
    SystemUpdateNeeded,
    /// A catalogue droplet whose requirements or conflicts cannot be met
    /// alongside the droplets already kept; set aside alone, never an error.
    CatalogUnresolvable,
    /// It requires a droplet that is withdrawn, directly or through another.
    RequiresWithdrawn,
    /// The package or the catalogue withdrew it, and it is not applied.
    Withdrawn,
    /// It is withdrawn and the version the catalogue offers in its place asks
    /// for a newer engine than this one: it comes after `withdrawn`.
    NeedsNewerEngine,
}

impl BlockCode {
    /// The code of one reason. Exhaustive on purpose: a new reason in the
    /// engine must get its code here before the crate compiles.
    fn of(reason: &BlockReason) -> Self {
        match reason {
            BlockReason::NoBootKernel => BlockCode::NoBootKernel,
            BlockReason::KernelsUnreadable { .. } => BlockCode::KernelsUnreadable,
            BlockReason::ModuleIndexUnreadable { .. } => BlockCode::ModuleIndexUnreadable,
            BlockReason::ModuleMasked { .. } => BlockCode::ModuleMasked,
            BlockReason::ModuleMissing { .. } => BlockCode::ModuleMissing,
            BlockReason::ExternalModule { .. } => BlockCode::ExternalModule,
            BlockReason::PackagePresent { .. } => BlockCode::PackagePresent,
            BlockReason::PackagesUnreadable { .. } => BlockCode::PackagesUnreadable,
            BlockReason::SystemUpdateNeeded => BlockCode::SystemUpdateNeeded,
        }
    }
}

/// One thing a droplet looks for, from a leaf of its selectors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Target {
    pub kind: TargetKind,
    pub id: String,
}

/// The kinds of selector leaf that name hardware. A CPU leaf and a family
/// leaf name none and are left out: the contract has no fallback value for
/// a new kind, so a family leaf links a device through `device_ids` instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    /// `vendor:device`, or the vendor alone.
    Pci,
    /// `vendor:class`.
    PciClass,
    /// The ACPI hardware id.
    Acpi,
    /// A DMI text as written in the droplet file.
    Dmi,
}

/// What a droplet adds to the system, as three lists of plain strings.
/// Applied or partial: what the state recorded. Otherwise: what an install
/// would add.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Changes {
    pub packages: Vec<String>,
    pub files: Vec<String>,
    pub patches: Vec<String>,
}

/// The last run, as the row that offers Undo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LastRun {
    /// RFC 3339, UTC, whole seconds.
    pub at: String,
    /// In undo order, the last droplet applied first. Empty when the run
    /// cannot be undone.
    pub droplets: Vec<String>,
    pub undoable: bool,
    /// `None` when `undoable`.
    pub reason: Option<LastRunReason>,
}

/// Why the last run cannot be undone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LastRunReason {
    /// Nothing is left to undo (the last run was an undo, or every droplet
    /// it applied is gone).
    Nothing,
    /// The last run removed a droplet.
    LastWasRemove,
    /// The last run was the resume of a cut run.
    LastWasResume,
    /// An install recorded by an older version, which undo cannot group.
    LegacyEntry,
    /// Any other refusal.
    Other,
}

/// A droplet row under construction, with the droplet file it came from
/// (none when only the state knows it).
struct Entry<'a> {
    droplet: Option<&'a Droplet>,
    row: DropletRow,
}

/// A device row under construction, with the entries linked to it.
struct DeviceBuild {
    row: DeviceRow,
    linked: Vec<usize>,
}

/// Builds the inventory from what the caller has read. Reads nothing.
///
/// A droplet has a row when the state records it, or when it matches this
/// machine (available, blocked, or only wrong for the edition). A droplet for
/// other hardware, or set aside by a more specific one, has no row.
///
/// `updates` is what pacman said about pending system updates, asked by the
/// caller. With updates pending, a droplet the state does not record and
/// whose install would run `pacman -S` is blocked alone with
/// `system_update_needed`, like the install sets it aside. An answer that is
/// not `Pending` changes nothing, and neither does a refusal of the resolver.
pub fn assemble(
    edition: Edition,
    hardware: &Hardware,
    scan: &DeviceScan,
    discovery: &Discovery,
    system: &SystemFacts,
    state: &State,
    updates: SystemUpdates,
) -> Inventory {
    let mut resolution = resolver::resolve_discovered(discovery, hardware, Some(system), edition);
    let resolution_error = resolution.is_err();
    if let (Ok(result), SystemUpdates::Pending) = (&mut resolution, updates) {
        let aside: Vec<DropletName> = result
            .copies_in_force(discovery)
            .map(|found| &found.droplet)
            .filter(|d| {
                result.to_apply.contains(&d.name)
                    && state.get_droplet(&d.name).is_none()
                    && runs_pacman_install(d, system)
            })
            .map(|d| d.name.clone())
            .collect();
        resolver::block_alone(result, &aside, BlockReason::SystemUpdateNeeded);
    }
    let preview = discovery
        .droplets
        .iter()
        .all(|d| d.source == DropletSource::Dir);
    let installed = system.packages.as_ref().ok();

    let mut entries = droplet_entries(
        discovery,
        state,
        hardware,
        edition,
        &resolution,
        preview,
        installed,
    );

    let required_by = required_by_map(discovery, state);
    for entry in &mut entries {
        if let Some(names) = required_by.get(&entry.row.name) {
            entry.row.required_by = names.iter().cloned().collect();
        }
        // Only a droplet the machine has applied can have stopped working,
        // and only a droplet file says what it needs.
        if let Some(droplet) = entry.droplet.filter(|_| entry.row.state.is_recorded()) {
            entry.row.compat = droplet_compat(droplet, system);
        }
    }

    let mut builds = scanned_builds(scan, &entries);
    let on_pci: BTreeSet<usize> = builds
        .iter()
        .flat_map(|b| b.linked.iter().copied())
        .collect();
    builds.extend(acpi_builds(hardware, &entries, &on_pci));
    builds.sort_by(|a, b| {
        a.row
            .family
            .cmp(&b.row.family)
            .then_with(|| a.row.id.cmp(&b.row.id))
    });
    for build in &builds {
        for &index in &build.linked {
            entries[index].row.device_ids.push(build.row.id.clone());
        }
    }

    let mut droplets: Vec<DropletRow> = entries.into_iter().map(|e| e.row).collect();
    droplets.sort_by(|a, b| a.state.cmp(&b.state).then_with(|| a.name.cmp(&b.name)));

    Inventory {
        schema: INVENTORY_SCHEMA,
        edition: edition.as_str(),
        resolution_error,
        machine: machine(&hardware.dmi),
        devices: builds.into_iter().map(|b| b.row).collect(),
        droplets,
        last_run: last_run(state),
        catalog: None,
    }
}

/// The maker and the model, with firmware placeholders turned into `None`.
/// The firmware's texts are as untrusted as a device's: each goes through
/// [`clean_text`] first (no control character, no invisible format
/// character, a bounded length), because the text mode of the commands
/// prints them as they are.
fn machine(dmi: &DmiInfo) -> Machine {
    let text = |value: &str| dmi_text(&clean_text(value)).map(str::to_owned);
    Machine {
        vendor: text(&dmi.sys_vendor),
        model: text(&dmi.product_name),
        version: text(&dmi.product_version),
        family: text(&dmi.product_family),
    }
}

/// One entry per droplet that has a row: the shipped ones first, in
/// discovery order, then the ones only the state knows.
fn droplet_entries<'a>(
    discovery: &'a Discovery,
    state: &State,
    hardware: &Hardware,
    edition: Edition,
    resolution: &Result<ResolutionResult, DropletError>,
    preview: bool,
    installed: Option<&BTreeSet<String>>,
) -> Vec<Entry<'a>> {
    let layer = &discovery.catalog;
    let mut entries = Vec::new();
    for listed in &discovery.droplets {
        // The copy the plan would act on: the copy of the package stands
        // where the catalogue copy was not kept.
        let found = match resolution {
            Ok(result) => result
                .copy_in_force(discovery, &listed.droplet.name)
                .unwrap_or(listed),
            Err(_) => listed,
        };
        let record = state.get_droplet(&found.droplet.name);
        let (row_state, blocked) = match record {
            Some(record) => (recorded_state(record), Vec::new()),
            None => match classify(found, preview, hardware, edition, resolution, layer) {
                Some(verdict) => verdict,
                None => continue,
            },
        };
        let mut row = shipped_row(found, preview, record, row_state, blocked, installed);
        catalog_marks(&mut row, Some(found), record, layer);
        entries.push(Entry {
            droplet: Some(&found.droplet),
            row,
        });
    }
    let shipped: BTreeSet<&str> = discovery
        .droplets
        .iter()
        .map(|d| d.droplet.name.as_str())
        .collect();
    for record in &state.applied_droplets {
        if !shipped.contains(record.name.as_str()) {
            let mut row = state_only_row(record);
            catalog_marks(&mut row, None, Some(record), layer);
            entries.push(Entry { droplet: None, row });
        }
    }
    entries
}

/// What the catalogue adds to the row of a droplet: the withdrawal that holds
/// back its version, whether a droplet laid down from the catalogue has no
/// copy of it in force that the plan would act on, and whether the catalogue
/// and the package ship the same version in different files. `found` is the
/// copy in force, `None` for a droplet only the state knows.
///
/// A droplet applied from the catalogue shows `catalog` as its source
/// whatever copy is in force, since that is where it came from. Without a
/// catalogue the layer is empty and no record has that origin, so nothing is
/// changed.
fn catalog_marks(
    row: &mut DropletRow,
    found: Option<&DiscoveredDroplet>,
    record: Option<&AppliedDroplet>,
    layer: &CatalogLayer,
) {
    // The version a withdrawal is held against is the one applied, else the
    // one in force.
    let (name, version) = match (record, found) {
        (Some(record), _) => (&record.name, record.version),
        (None, Some(found)) => (&found.droplet.name, found.droplet.version.as_u32()),
        (None, None) => return,
    };
    let recorded_from_catalog = record.is_some_and(|r| r.origin() == RecordOrigin::Catalog);
    if recorded_from_catalog {
        row.source = SourceKind::Catalog;
    }
    row.catalog_unavailable = match (record, found) {
        (Some(record), Some(found)) => is_catalog_unavailable(record, found, layer),
        (Some(_), None) => recorded_from_catalog,
        (None, _) => false,
    };
    let from_catalog = match record {
        Some(_) => recorded_from_catalog,
        None => found.is_some_and(|f| f.source == DropletSource::Catalog),
    };
    let origin = match (&layer.signer, from_catalog) {
        (Some(signer), true) => Origin::Catalog(signer.clone()),
        _ => Origin::Package,
    };
    row.withdrawn = layer
        .withdrawn
        .iter()
        .find(|held| held.applies_to(name, version, &origin))
        .map(|held| Withdrawn {
            reason: WithdrawnReason::of(held.reason),
            note: held.note.clone(),
            replaced_by: held.replaced_by.as_ref().map(ToString::to_string),
        });
    row.differs = layer.differs.contains(name);
}

/// The state of a droplet the state records.
fn recorded_state(record: &AppliedDroplet) -> DropletState {
    match record.status {
        DropletStatus::Applied => DropletState::Applied,
        DropletStatus::Partial => DropletState::Partial,
    }
}

/// Whether `install` plans the droplets of this source: the system folder, a
/// local folder it applies, the verified catalogue (all three by
/// [`DiscoveredDroplet::applies`]), or a folder read alone as a preview. A
/// droplet of any other source is listed and never applied.
fn is_resolvable(found: &DiscoveredDroplet, preview: bool) -> bool {
    found.applies() || (preview && found.source == DropletSource::Dir)
}

/// The state of a droplet the state does not record: `None` when it has no
/// row (other hardware, a source `install` never applies, or set aside by a
/// more specific droplet).
///
/// When the resolver refused the set, the answer is the plain match: the
/// selectors and the edition, nothing else.
fn classify(
    found: &DiscoveredDroplet,
    preview: bool,
    hardware: &Hardware,
    edition: Edition,
    resolution: &Result<ResolutionResult, DropletError>,
    layer: &CatalogLayer,
) -> Option<(DropletState, Vec<BlockCode>)> {
    let droplet = &found.droplet;
    // A droplet from a source `install` never applies has no row.
    if !is_resolvable(found, preview) || !droplet.selectors.iter().all(|s| s.matches(hardware)) {
        return None;
    }
    if !droplet.matches_edition(edition) {
        return Some((DropletState::OtherEdition, Vec::new()));
    }
    let Ok(result) = resolution else {
        return Some((DropletState::Available, Vec::new()));
    };
    let name = &droplet.name;
    if result.to_apply.contains(name) {
        return Some((DropletState::Available, Vec::new()));
    }
    if let Some(blocked) = result.blocked.iter().find(|b| &b.name == name) {
        return Some((DropletState::Blocked, block_codes(&blocked.reasons)));
    }
    let codes = result
        .excluded
        .iter()
        .filter(|e| &e.name == name)
        .find_map(|e| excluded_codes(&e.reason, name, layer));
    codes.map(|codes| (DropletState::Blocked, codes))
}

/// The codes of a droplet the resolver set aside for a reason that blocks it:
/// a kernel that is too old, or a withdrawal. `None` for any other reason,
/// which gives the droplet no row.
///
/// A withdrawn droplet whose replacement in the catalogue asks for a newer
/// engine says so too, since updating the engine is what would give the
/// machine a version it may use.
fn excluded_codes(
    reason: &ExclusionReason,
    name: &DropletName,
    layer: &CatalogLayer,
) -> Option<Vec<BlockCode>> {
    match reason {
        ExclusionReason::KernelTooOld { .. } => Some(vec![BlockCode::KernelTooOld]),
        ExclusionReason::Withdrawn => {
            let mut codes = vec![BlockCode::Withdrawn];
            if layer.notes.get(name) == Some(&Skip::NeedsNewerEngine.as_str()) {
                codes.push(BlockCode::NeedsNewerEngine);
            }
            Some(codes)
        }
        ExclusionReason::RequiresWithdrawn => Some(vec![BlockCode::RequiresWithdrawn]),
        ExclusionReason::CatalogUnresolvable => Some(vec![BlockCode::CatalogUnresolvable]),
        _ => None,
    }
}

/// The codes of `reasons`, each once, in the order they first appear.
fn block_codes(reasons: &[BlockReason]) -> Vec<BlockCode> {
    let mut codes = Vec::new();
    for reason in reasons {
        let code = BlockCode::of(reason);
        if !codes.contains(&code) {
            codes.push(code);
        }
    }
    codes
}

/// The row of a droplet a source still ships. `shipped` is true only when
/// the source is one `install` applies: a droplet a recorded run came from
/// and that nothing delivers any more can only be removed.
fn shipped_row(
    found: &DiscoveredDroplet,
    preview: bool,
    record: Option<&AppliedDroplet>,
    state: DropletState,
    blocked: Vec<BlockCode>,
    installed: Option<&BTreeSet<String>>,
) -> DropletRow {
    let droplet = &found.droplet;
    DropletRow {
        name: droplet.name.to_string(),
        state,
        family: droplet.family,
        source: source_kind(&found.source),
        shipped: is_resolvable(found, preview),
        withdrawn: None,
        catalog_unavailable: false,
        differs: false,
        description: droplet.description.clone(),
        blocked,
        compat: Vec::new(),
        editions: Edition::ALL
            .into_iter()
            .filter(|e| droplet.matches_edition(*e))
            .collect(),
        targets: targets(droplet),
        device_ids: Vec::new(),
        requires: droplet.requires.iter().map(ToString::to_string).collect(),
        required_by: Vec::new(),
        changes: match record {
            Some(record) => recorded_changes(record),
            None => planned_changes(droplet, installed),
        },
    }
}

/// The minimal row of a droplet only the state knows: nothing is read about
/// it but what the record holds, and Settings can only offer to remove it.
fn state_only_row(record: &AppliedDroplet) -> DropletRow {
    DropletRow {
        name: record.name.to_string(),
        state: recorded_state(record),
        family: None,
        source: match record.origin() {
            RecordOrigin::Local(_) => SourceKind::Local,
            RecordOrigin::Catalog => SourceKind::Catalog,
            RecordOrigin::System | RecordOrigin::Other => SourceKind::System,
        },
        shipped: false,
        withdrawn: None,
        catalog_unavailable: false,
        differs: false,
        description: String::new(),
        blocked: Vec::new(),
        compat: Vec::new(),
        editions: Edition::ALL.to_vec(),
        targets: Vec::new(),
        device_ids: Vec::new(),
        requires: Vec::new(),
        required_by: Vec::new(),
        changes: recorded_changes(record),
    }
}

fn source_kind(source: &DropletSource) -> SourceKind {
    match source {
        DropletSource::System => SourceKind::System,
        DropletSource::Dir => SourceKind::Local,
        DropletSource::Catalog => SourceKind::Catalog,
    }
}

/// What the state recorded for an applied or partial droplet.
fn recorded_changes(record: &AppliedDroplet) -> Changes {
    Changes {
        packages: record
            .packages_added
            .iter()
            .map(ToString::to_string)
            .collect(),
        files: record
            .files
            .iter()
            .map(|f| f.target.to_string_lossy().into_owned())
            .collect(),
        patches: record
            .patches
            .iter()
            .map(|p| p.target.to_string_lossy().into_owned())
            .collect(),
    }
}

/// What an install would add: the packages not installed yet (all of them
/// when the package database could not be read), then the file and patch
/// targets.
fn planned_changes(droplet: &Droplet, installed: Option<&BTreeSet<String>>) -> Changes {
    Changes {
        packages: droplet
            .packages
            .install
            .iter()
            .map(ToString::to_string)
            .filter(|name| installed.is_none_or(|set| !set.contains(name)))
            .collect(),
        files: droplet.files.iter().map(|f| f.target.to_string()).collect(),
        patches: droplet.patches.keys().map(ToString::to_string).collect(),
    }
}

/// Every leaf of a selector, `or` flattened into its alternatives.
fn leaves<'a>(selector: &'a Selector, out: &mut Vec<&'a Selector>) {
    match selector {
        Selector::Or { or } => {
            for inner in or {
                leaves(inner, out);
            }
        }
        leaf => out.push(leaf),
    }
}

/// The hardware a droplet looks for. A negated PCI leaf, a CPU leaf and a
/// family leaf name no hardware and are left out. A PCI leaf with a device is
/// `vendor:device`; with only a class it is `pci_class` as `vendor:class`;
/// with neither, the vendor alone. A DMI leaf gives one target for each text
/// it sets.
fn targets(droplet: &Droplet) -> Vec<Target> {
    let mut found = Vec::new();
    for selector in &droplet.selectors {
        leaves(selector, &mut found);
    }
    let mut targets = Vec::new();
    for leaf in found {
        match leaf {
            Selector::Pci { not: true, .. }
            | Selector::Cpu { .. }
            | Selector::Or { .. }
            | Selector::Family(_) => {}
            Selector::Pci {
                vendor,
                device: Some(device),
                ..
            } => targets.push(Target {
                kind: TargetKind::Pci,
                id: format!("{vendor}:{device}"),
            }),
            Selector::Pci {
                vendor,
                class: Some(class),
                ..
            } => targets.push(Target {
                kind: TargetKind::PciClass,
                id: format!("{vendor}:{class}"),
            }),
            Selector::Pci { vendor, .. } => targets.push(Target {
                kind: TargetKind::Pci,
                id: vendor.to_string(),
            }),
            Selector::Dmi {
                sys_vendor,
                product_name,
                bios_version,
            } => {
                for text in [sys_vendor, product_name, bios_version]
                    .into_iter()
                    .flatten()
                {
                    targets.push(Target {
                        kind: TargetKind::Dmi,
                        id: text.clone(),
                    });
                }
            }
            Selector::Acpi(acpi) => targets.push(Target {
                kind: TargetKind::Acpi,
                id: acpi.hid.to_string(),
            }),
        }
    }
    targets
}

/// Whether a PCI leaf of `selector` (an `or` is searched) matches this one
/// device alone, by the same rule as the selector match on the whole
/// machine. A negated leaf never links a droplet to a device.
fn pci_leaf_matches(selector: &Selector, ids: &PciIds) -> bool {
    match selector {
        Selector::Pci {
            vendor,
            device,
            class,
            not,
        } => {
            !*not
                && ids.vendor == *vendor
                && device.as_ref().is_none_or(|d| ids.device == *d)
                && class
                    .as_ref()
                    .is_none_or(|c| ids.class.starts_with(c.as_str()))
        }
        Selector::Or { or } => or.iter().any(|inner| pci_leaf_matches(inner, ids)),
        Selector::Dmi { .. } | Selector::Cpu { .. } | Selector::Acpi(_) | Selector::Family(_) => {
            false
        }
    }
}

/// Whether a family leaf of `selector` (an `or` is searched) names this one
/// scanned device: a USB device the scan put in that family.
fn family_leaf_matches(selector: &Selector, device: &ScannedDevice) -> bool {
    match selector {
        Selector::Family(rule) => {
            device.bus == Bus::Usb && device.class_family == Some(rule.family.family())
        }
        Selector::Or { or } => or.iter().any(|inner| family_leaf_matches(inner, device)),
        Selector::Pci { .. } | Selector::Dmi { .. } | Selector::Cpu { .. } | Selector::Acpi(_) => {
            false
        }
    }
}

/// The hardware ids of the ACPI leaves of `droplet` that match a node of the
/// machine, each once, with the same status rule as the selector.
fn matching_acpi_hids(droplet: &Droplet, hardware: &Hardware) -> Vec<String> {
    let mut found = Vec::new();
    for selector in &droplet.selectors {
        leaves(selector, &mut found);
    }
    let mut hids: Vec<String> = Vec::new();
    for leaf in found {
        let Selector::Acpi(acpi) = leaf else { continue };
        let present = hardware
            .acpi_devices
            .iter()
            .any(|d| d.hid == acpi.hid && acpi.status.accepts(d.status));
        let hid = acpi.hid.to_string();
        if present && !hids.contains(&hid) {
            hids.push(hid);
        }
    }
    hids
}

/// The strongest of the `linked` entries: by state (applied first), then by
/// name, so the choice never depends on discovery order.
fn strongest(entries: &[Entry<'_>], linked: &[usize]) -> Option<usize> {
    linked.iter().copied().min_by(|&a, &b| {
        let (a, b) = (&entries[a].row, &entries[b].row);
        a.state
            .strength()
            .cmp(&b.state.strength())
            .then_with(|| a.name.cmp(&b.name))
    })
}

/// A device's state: a linked droplet that is applied, or available or
/// partial, comes before the kernel driver; blocked and other-edition
/// droplets change nothing.
fn device_state(chosen: Option<DropletState>, has_driver: bool) -> DeviceState {
    match chosen {
        Some(DropletState::Applied) => DeviceState::Applied,
        Some(DropletState::Partial | DropletState::Available) => DeviceState::Available,
        Some(DropletState::Blocked | DropletState::OtherEdition) | None => {
            if has_driver {
                DeviceState::KernelDriver
            } else {
                DeviceState::Unsupported
            }
        }
    }
}

/// The rows of the scanned devices. A PCI device is linked to every droplet
/// with a PCI leaf that matches it and a family that agrees with the class
/// table ([`families_agree`]); a device outside the six families that no
/// droplet claims is left out. A droplet's family names a device the class
/// table does not know. A USB device is linked only to the droplets with a
/// `type: family` leaf that names its family (a fingerprint reader); any
/// other USB device, a camera included, is linked to nothing.
fn scanned_builds(scan: &DeviceScan, entries: &[Entry<'_>]) -> Vec<DeviceBuild> {
    let mut builds = Vec::new();
    for device in &scan.devices {
        let linked: Vec<usize> = match &device.pci {
            Some(ids) => entries
                .iter()
                .enumerate()
                .filter(|(_, e)| {
                    e.droplet.is_some_and(|d| {
                        families_agree(d.family, device.class_family)
                            && d.selectors.iter().any(|s| pci_leaf_matches(s, ids))
                    })
                })
                .map(|(index, _)| index)
                .collect(),
            None => entries
                .iter()
                .enumerate()
                .filter(|(_, e)| {
                    e.droplet
                        .is_some_and(|d| d.selectors.iter().any(|s| family_leaf_matches(s, device)))
                })
                .map(|(index, _)| index)
                .collect(),
        };
        let chosen = strongest(entries, &linked).map(|index| &entries[index].row);
        if let Some(row) = scanned_row(device, chosen) {
            builds.push(DeviceBuild { row, linked });
        }
    }
    builds
}

/// Whether a droplet of family `droplet` may stand for a device the class
/// table puts in `class`. The infrared sensor's droplet selects the IPU6 by
/// its PCI id too, but the IPU6 is the colour camera's unit: the infrared
/// droplet gets the sensor's ACPI row instead. Unknown on either side agrees.
fn families_agree(droplet: Option<Family>, class: Option<Family>) -> bool {
    match (droplet, class) {
        (Some(droplet), Some(class)) => droplet == class,
        _ => true,
    }
}

/// The row of one scanned device given the droplet it is linked to, or
/// `None` when it has neither a family nor a droplet.
fn scanned_row(device: &ScannedDevice, chosen: Option<&DropletRow>) -> Option<DeviceRow> {
    let family = chosen.and_then(|r| r.family).or(device.class_family);
    if family.is_none() && chosen.is_none() {
        return None;
    }
    Some(DeviceRow {
        id: device.id.clone(),
        family,
        name: device.name.clone(),
        bus: device.bus,
        hw_id: device.hw_id.clone(),
        driver: device.driver.clone(),
        state: device_state(chosen.map(|r| r.state), device.driver.is_some()),
        droplet: chosen.map(|r| r.name.clone()),
        droplet_state: chosen.map(|r| r.state),
    })
}

/// One row for each ACPI node that a camera or infrared droplet looks for and
/// the machine has, when that droplet is linked to no PCI device. These
/// sensors have no PCI or USB device of their own, so the droplet is their
/// only evidence; the name comes from the family, never from a table of
/// sensors. A droplet already shown on its PCI device (`on_pci`, the colour
/// camera on its IPU6) adds no ACPI row: its ACPI leaves are the sensor and
/// the bridge behind that same device, not other devices.
fn acpi_builds(
    hardware: &Hardware,
    entries: &[Entry<'_>],
    on_pci: &BTreeSet<usize>,
) -> Vec<DeviceBuild> {
    let mut by_hid: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let Some(droplet) = entry.droplet else {
            continue;
        };
        if !matches!(droplet.family, Some(Family::Camera | Family::Infrared))
            || on_pci.contains(&index)
        {
            continue;
        }
        for hid in matching_acpi_hids(droplet, hardware) {
            by_hid.entry(hid).or_default().push(index);
        }
    }
    let mut builds = Vec::new();
    for (hid, linked) in by_hid {
        let Some(best) = strongest(entries, &linked) else {
            continue;
        };
        let chosen = &entries[best].row;
        let name = match chosen.family {
            Some(Family::Infrared) => format!("Built-in infrared camera ({hid})"),
            _ => format!("Built-in camera ({hid})"),
        };
        builds.push(DeviceBuild {
            row: DeviceRow {
                id: format!("acpi:{hid}"),
                family: chosen.family,
                name,
                bus: Bus::Acpi,
                hw_id: hid,
                driver: None,
                state: device_state(Some(chosen.state), false),
                droplet: Some(chosen.name.clone()),
                droplet_state: Some(chosen.state),
            },
            linked,
        });
    }
    builds
}

/// For each droplet name, the applied or partial droplets that require it.
/// A droplet only the state knows has no file to read its requirements from
/// and adds nothing.
fn required_by_map(discovery: &Discovery, state: &State) -> BTreeMap<String, BTreeSet<String>> {
    let shipped: HashMap<&str, &DiscoveredDroplet> = discovery
        .droplets
        .iter()
        .map(|d| (d.droplet.name.as_str(), d))
        .collect();
    let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for record in &state.applied_droplets {
        let Some(found) = shipped.get(record.name.as_str()) else {
            continue;
        };
        for required in &found.droplet.requires {
            map.entry(required.to_string())
                .or_default()
                .insert(record.name.to_string());
        }
    }
    map
}

/// The last run as the row that offers Undo, from the same `undo_plan` the
/// undo uses, so the row and the effect cannot disagree. `None` when there is
/// no history.
fn last_run(state: &State) -> Option<LastRun> {
    let last = state.history.last()?;
    Some(match undo_plan(state) {
        Ok(plan) => LastRun {
            at: stamp(plan.installed_at),
            droplets: plan.droplets.iter().map(ToString::to_string).collect(),
            undoable: true,
            reason: None,
        },
        Err(error) => LastRun {
            at: stamp(last.timestamp),
            droplets: Vec::new(),
            undoable: false,
            reason: Some(refusal_reason(&error, &last.operation)),
        },
    })
}

/// Why `undo_plan` refused. The kind of error and the operation of the last
/// entry decide; the message is never read.
fn refusal_reason(error: &DropletError, operation: &str) -> LastRunReason {
    match error {
        DropletError::NothingToUndo => LastRunReason::Nothing,
        DropletError::UndoRefused(_) => match operation {
            "disable" => LastRunReason::LastWasRemove,
            "resume" => LastRunReason::LastWasResume,
            // An install or rollback is refused only without a command id.
            "install" | "rollback" => LastRunReason::LegacyEntry,
            _ => LastRunReason::Other,
        },
        _ => LastRunReason::Other,
    }
}

/// RFC 3339 in UTC, whole seconds, a `Z` suffix.
fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::admit::test_support::{admitted, anchors, Bench, FakeGpgv};
    use crate::catalog::anchors::Signer;
    use crate::catalog::build::test_support::T0;
    use crate::catalog::index::Withdrawal;
    use crate::catalog::reader::read_catalog;
    use crate::catalog::store::Retained;
    use crate::core::hardware::{AcpiDevice, CpuInfo, PciDevice};
    use crate::core::system::{BootKernel, ModuleIndex};
    use crate::core::types::{AcpiHid, KernelVersion, PciClass, PciDeviceId, PciVendorId};
    use crate::engine::state::{AppliedFile, AppliedPatch, StateSnapshot};
    use hyprnux_settings_attest::ids::{UnixTime, DAY_SECONDS};
    use std::path::{Path, PathBuf};

    const ADDED_AT: &str = "2026-12-07T09:30:00Z";

    fn droplet(name: &str, extra: &str) -> Droplet {
        Droplet::from_yaml_str(
            &format!("name: {name}\nversion: 1\ndescription: \"{name} test\"\n{extra}"),
            Path::new("droplet.yaml"),
        )
        .unwrap()
    }

    fn pci_droplet(name: &str, device: &str, extra: &str) -> Droplet {
        droplet(
            name,
            &format!(
                "selectors:\n  - type: pci\n    vendor: \"8086\"\n    device: \"{device}\"\n{extra}"
            ),
        )
    }

    fn found(droplet: Droplet, source: DropletSource) -> DiscoveredDroplet {
        DiscoveredDroplet {
            path: PathBuf::from(format!("/droplets/{}/droplet.yaml", droplet.name)),
            droplet,
            source,
            access: None,
        }
    }

    fn discovery(droplets: Vec<Droplet>) -> Discovery {
        Discovery {
            droplets: droplets
                .into_iter()
                .map(|d| found(d, DropletSource::System))
                .collect(),
            issues: Vec::new(),
            ..Default::default()
        }
    }

    fn pci_hardware(devices: &[&str]) -> Hardware {
        Hardware {
            pci_devices: devices
                .iter()
                .enumerate()
                .map(|(i, device)| PciDevice {
                    slot: format!("0000:00:{i:02x}.0"),
                    vendor: PciVendorId::new("8086".to_string()).unwrap(),
                    device: PciDeviceId::new((*device).to_string()).unwrap(),
                    class: PciClass::new("0480".to_string()).unwrap(),
                })
                .collect(),
            acpi_devices: Vec::new(),
            fingerprint_reader: false,
            dmi: DmiInfo {
                sys_vendor: "Example Vendor".to_string(),
                product_name: "21XX0000".to_string(),
                product_version: "Example Laptop 1".to_string(),
                product_family: String::new(),
                bios_version: "X.Y.Z".to_string(),
            },
            cpu: CpuInfo {
                vendor_id: "ExampleCpuVendor".to_string(),
                family: 6,
                model: 1,
                model_name: "Example CPU Model".to_string(),
            },
        }
    }

    fn with_acpi(mut hardware: Hardware, hids: &[&str]) -> Hardware {
        hardware.acpi_devices = hids
            .iter()
            .map(|hid| AcpiDevice {
                hid: AcpiHid::new((*hid).to_string()).unwrap(),
                status: None,
            })
            .collect();
        hardware
    }

    fn facts(packages: &[&str]) -> SystemFacts {
        SystemFacts {
            kernels: Ok(Vec::new()),
            packages: Ok(packages.iter().map(|p| (*p).to_string()).collect()),
            notes: Vec::new(),
        }
    }

    fn pci_scan(
        slot: &str,
        device: &str,
        driver: Option<&str>,
        family: Option<Family>,
    ) -> ScannedDevice {
        ScannedDevice {
            id: format!("pci:{slot}"),
            bus: Bus::Pci,
            hw_id: format!("8086:{device}"),
            name: format!("Device {device}"),
            driver: driver.map(str::to_string),
            class_family: family,
            pci: Some(PciIds {
                vendor: PciVendorId::new("8086".to_string()).unwrap(),
                device: PciDeviceId::new(device.to_string()).unwrap(),
                class: PciClass::new("0480".to_string()).unwrap(),
            }),
        }
    }

    fn record(name: &str, status: DropletStatus) -> AppliedDroplet {
        AppliedDroplet {
            name: DropletName::new(name.to_string()).unwrap(),
            version: 1,
            applied_at: ADDED_AT.parse().unwrap(),
            patches: Vec::new(),
            packages_added: Vec::new(),
            packages_listed: Vec::new(),
            repo: "system".to_string(),
            source_sha256: None,
            files: Vec::new(),
            dirs: Vec::new(),
            status,
            run: String::new(),
        }
    }

    fn state_with(records: Vec<AppliedDroplet>) -> State {
        let mut state = State::new();
        state.applied_droplets = records;
        state
    }

    fn snapshot(operation: &str, droplets: &[&str], command: &str) -> StateSnapshot {
        StateSnapshot {
            timestamp: ADDED_AT.parse().unwrap(),
            operation: operation.to_string(),
            droplets: droplets.iter().map(|d| (*d).to_string()).collect(),
            command: command.to_string(),
        }
    }

    fn run(
        hardware: &Hardware,
        scan: &DeviceScan,
        discovery: &Discovery,
        system: &SystemFacts,
        state: &State,
    ) -> Inventory {
        run_with(
            hardware,
            scan,
            discovery,
            system,
            state,
            SystemUpdates::Unknown,
        )
    }

    fn run_with(
        hardware: &Hardware,
        scan: &DeviceScan,
        discovery: &Discovery,
        system: &SystemFacts,
        state: &State,
        updates: SystemUpdates,
    ) -> Inventory {
        assemble(
            Edition::Community,
            hardware,
            scan,
            discovery,
            system,
            state,
            updates,
        )
    }

    fn no_scan() -> DeviceScan {
        DeviceScan::default()
    }

    fn droplet_row<'a>(inventory: &'a Inventory, name: &str) -> &'a DropletRow {
        inventory
            .droplets
            .iter()
            .find(|d| d.name == name)
            .unwrap_or_else(|| panic!("no row for {name}"))
    }

    fn device_row<'a>(inventory: &'a Inventory, id: &str) -> &'a DeviceRow {
        inventory
            .devices
            .iter()
            .find(|d| d.id == id)
            .unwrap_or_else(|| panic!("no device {id}"))
    }

    // The JSON is the contract: its keys, their order and their spelling.
    #[test]
    fn test_empty_inventory_json() {
        let inventory = assemble(
            Edition::Pro,
            &pci_hardware(&[]),
            &no_scan(),
            &Discovery::default(),
            &facts(&[]),
            &State::new(),
            SystemUpdates::Unknown,
        );
        let machine = r#""machine":{"vendor":"Example Vendor","model":"21XX0000","version":"Example Laptop 1","family":null}"#;
        assert_eq!(
            serde_json::to_string(&inventory).unwrap(),
            format!(
                r#"{{"schema":1,"edition":"pro","resolution_error":false,{machine},"devices":[],"droplets":[],"last_run":null}}"#
            )
        );
    }

    #[test]
    fn test_droplet_row_json() {
        let discovery = discovery(vec![pci_droplet(
            "cam",
            "7d19",
            "family: camera\npackages:\n  install: [pkg-a]\n",
        )]);
        let inventory = run(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &discovery,
            &facts(&[]),
            &State::new(),
        );
        assert_eq!(
            serde_json::to_string(&inventory.droplets).unwrap(),
            concat!(
                r#"[{"name":"cam","state":"available","family":"camera","source":"system","#,
                r#""shipped":true,"withdrawn":null,"catalog_unavailable":false,"#,
                r#""description":"cam test","blocked":[],"editions":["community","pro","enterprise"],"#,
                r#""targets":[{"kind":"pci","id":"8086:7d19"}],"device_ids":[],"requires":[],"#,
                r#""required_by":[],"changes":{"packages":["pkg-a"],"files":[],"patches":[]}}]"#
            )
        );
    }

    // The model comes from the maker and the product; a placeholder or an
    // empty text is null; BIOS and CPU never appear.
    #[test]
    fn test_machine_drops_placeholders_and_hides_bios_and_cpu() {
        let mut hardware = pci_hardware(&[]);
        hardware.dmi.sys_vendor = " Example Vendor \n".to_string();
        hardware.dmi.product_version = "Default string".to_string();
        hardware.dmi.product_family = "   ".to_string();
        let inventory = run(
            &hardware,
            &no_scan(),
            &Discovery::default(),
            &facts(&[]),
            &State::new(),
        );
        assert_eq!(inventory.machine.vendor.as_deref(), Some("Example Vendor"));
        assert_eq!(inventory.machine.model.as_deref(), Some("21XX0000"));
        assert_eq!(inventory.machine.version, None);
        assert_eq!(inventory.machine.family, None);
        let json = serde_json::to_string(&inventory).unwrap();
        for hidden in [
            "X.Y.Z",
            "ExampleCpuVendor",
            "Example CPU Model",
            "bios",
            "cpu",
        ] {
            assert!(!json.contains(hidden), "{hidden} leaked into the inventory");
        }
    }

    // The firmware's texts are cleaned like a device's: a control character
    // and an invisible format character are dropped, a text that is only
    // invisible is empty, a placeholder hidden by one is still a placeholder,
    // and a long text is cut.
    #[test]
    fn test_machine_texts_are_cleaned_like_device_texts() {
        let mut hardware = pci_hardware(&[]);
        hardware.dmi.sys_vendor = "Exam\u{7}ple\u{2060} Vendor\u{202E}".to_string();
        hardware.dmi.product_name = "\u{2060}\u{FEFF}".to_string();
        hardware.dmi.product_version = "Default\u{200B} string".to_string();
        hardware.dmi.product_family = "f".repeat(300);
        let inventory = run(
            &hardware,
            &no_scan(),
            &Discovery::default(),
            &facts(&[]),
            &State::new(),
        );
        assert_eq!(inventory.machine.vendor.as_deref(), Some("Example Vendor"));
        assert_eq!(inventory.machine.model, None);
        assert_eq!(inventory.machine.version, None);
        let family = inventory.machine.family.clone().unwrap();
        assert_eq!(family.len(), 128);
        let json = serde_json::to_string(&inventory.machine).unwrap();
        assert!(json.contains("\"vendor\":\"Example Vendor\""), "{json}");
    }

    // One droplet per state, sorted partial, applied, available, blocked,
    // other_edition; a droplet for other hardware has no row.
    #[test]
    fn test_one_droplet_per_state_in_sort_order() {
        let discovery = discovery(vec![
            pci_droplet("d-other", "7d19", "conditions:\n  edition: [pro]\n"),
            pci_droplet("d-blocked", "7d19", "packages:\n  absent: [bad-pkg]\n"),
            pci_droplet("d-available", "7d19", ""),
            pci_droplet("d-applied", "7d19", ""),
            pci_droplet("d-partial", "7d19", ""),
            droplet(
                "d-elsewhere",
                "selectors:\n  - type: pci\n    vendor: \"10de\"\n",
            ),
        ]);
        let state = state_with(vec![
            record("d-applied", DropletStatus::Applied),
            record("d-partial", DropletStatus::Partial),
        ]);
        let inventory = run(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &discovery,
            &facts(&["bad-pkg"]),
            &state,
        );
        let rows: Vec<(&str, DropletState)> = inventory
            .droplets
            .iter()
            .map(|d| (d.name.as_str(), d.state))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("d-partial", DropletState::Partial),
                ("d-applied", DropletState::Applied),
                ("d-available", DropletState::Available),
                ("d-blocked", DropletState::Blocked),
                ("d-other", DropletState::OtherEdition),
            ]
        );
        assert!(!inventory.resolution_error);
        assert_eq!(
            droplet_row(&inventory, "d-blocked").blocked,
            vec![BlockCode::PackagePresent]
        );
        assert!(droplet_row(&inventory, "d-available").blocked.is_empty());
    }

    // Every engine reason has its closed code, once; a kernel that is too
    // old is its own code. Nothing but the code leaves the engine.
    #[test]
    fn test_blocked_codes_are_closed_words_only() {
        let discovery = discovery(vec![
            pci_droplet(
                "old-kernel",
                "7d19",
                "conditions:\n  kernel:\n    min: \"7.3\"\n",
            ),
            pci_droplet("has-bad", "7d19", "packages:\n  absent: [bad-pkg]\n"),
        ]);
        let inventory = run(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &discovery,
            &facts(&["bad-pkg"]),
            &State::new(),
        );
        let old = droplet_row(&inventory, "old-kernel");
        assert_eq!(old.state, DropletState::Blocked);
        assert_eq!(
            serde_json::to_value(&old.blocked).unwrap(),
            serde_json::json!(["kernel_too_old"])
        );
        assert_eq!(
            serde_json::to_value(&droplet_row(&inventory, "has-bad").blocked).unwrap(),
            serde_json::json!(["package_present"])
        );
    }

    #[test]
    fn test_unreadable_system_facts_give_unreadable_codes() {
        let discovery = discovery(vec![
            pci_droplet(
                "needs-kernel",
                "7d19",
                "conditions:\n  kernel:\n    min: \"7.3\"\n",
            ),
            pci_droplet("needs-packages", "7d19", "packages:\n  absent: [bad-pkg]\n"),
        ]);
        let system = SystemFacts {
            kernels: Err("too many kernels".to_string()),
            packages: Err("no database".to_string()),
            notes: Vec::new(),
        };
        let inventory = run(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &discovery,
            &system,
            &State::new(),
        );
        assert_eq!(
            droplet_row(&inventory, "needs-kernel").blocked,
            vec![BlockCode::KernelsUnreadable]
        );
        assert_eq!(
            droplet_row(&inventory, "needs-packages").blocked,
            vec![BlockCode::PackagesUnreadable]
        );
    }

    #[test]
    fn test_blocked_code_words() {
        let words = serde_json::to_value([
            BlockCode::KernelTooOld,
            BlockCode::NoBootKernel,
            BlockCode::KernelsUnreadable,
            BlockCode::ModuleIndexUnreadable,
            BlockCode::ModuleMasked,
            BlockCode::ModuleMissing,
            BlockCode::ExternalModule,
            BlockCode::PackagePresent,
            BlockCode::PackagesUnreadable,
            BlockCode::SystemUpdateNeeded,
            BlockCode::CatalogUnresolvable,
            BlockCode::RequiresWithdrawn,
            BlockCode::Withdrawn,
            BlockCode::NeedsNewerEngine,
        ])
        .unwrap();
        assert_eq!(
            words,
            serde_json::json!([
                "kernel_too_old",
                "no_boot_kernel",
                "kernels_unreadable",
                "module_index_unreadable",
                "module_masked",
                "module_missing",
                "external_module",
                "package_present",
                "packages_unreadable",
                "system_update_needed",
                "catalog_unresolvable",
                "requires_withdrawn",
                "withdrawn",
                "needs_newer_engine"
            ])
        );
    }

    // Every state of the verification and every outcome of the admission gets
    // its own word, the store's word with hyphens turned to underscores.
    #[test]
    fn test_catalog_words_follow_the_store_words() {
        for state in [
            IndexState::Verified,
            IndexState::Stale,
            IndexState::Invalid,
            IndexState::Absent,
            IndexState::NoAnchor,
        ] {
            assert_eq!(
                serde_json::to_value(CatalogState::of(state)).unwrap(),
                serde_json::json!(state.as_str().replace('-', "_"))
            );
        }
        for outcome in [
            Outcome::Admitted,
            Outcome::Unchanged,
            Outcome::Unreachable,
            Outcome::HttpError,
            Outcome::TooLarge,
            Outcome::BadSignature,
            Outcome::Off,
            Outcome::FetchFailed,
            Outcome::Invalid,
            Outcome::NoAnchor,
            Outcome::Stale,
            Outcome::Clock,
            Outcome::LocalNotChosen,
            Outcome::BelowFloor,
            Outcome::BadFiles,
            Outcome::StoreFull,
            Outcome::StoreError,
        ] {
            assert_eq!(
                serde_json::to_value(CheckResult::of(outcome)).unwrap(),
                serde_json::json!(outcome.as_str().replace('-', "_"))
            );
        }
        assert_eq!(
            serde_json::to_value(CheckResult::NeverChecked).unwrap(),
            serde_json::json!("never_checked")
        );
    }

    // The block lists its keys in the order of the contract: a held index
    // fills them all, a machine that never fetched leaves null in them.
    #[test]
    fn test_catalog_block_json() {
        let verified = CatalogBlock {
            state: CatalogState::Verified,
            reason: None,
            signer: Some("hyprnux".to_string()),
            source: "https://example.invalid/catalog/v1/".to_string(),
            auto: true,
            serial: Some(1_796_630_400),
            issued: Some("2026-12-07T10:00:00Z".to_string()),
            expires: Some("2027-01-21T10:00:00Z".to_string()),
            known: Some(12),
            last_check: LastCheck {
                at: Some("2026-12-07T11:00:00Z".to_string()),
                result: CheckResult::Admitted,
            },
        };
        assert_eq!(
            serde_json::to_string(&verified).unwrap(),
            concat!(
                r#"{"state":"verified","reason":null,"signer":"hyprnux","#,
                r#""source":"https://example.invalid/catalog/v1/","auto":true,"#,
                r#""serial":1796630400,"issued":"2026-12-07T10:00:00Z","#,
                r#""expires":"2027-01-21T10:00:00Z","known":12,"#,
                r#""last_check":{"at":"2026-12-07T11:00:00Z","result":"admitted"}}"#
            )
        );

        let never = CatalogBlock {
            state: CatalogState::NoAnchor,
            reason: None,
            signer: None,
            source: "https://example.invalid/catalog/v1/".to_string(),
            auto: false,
            serial: None,
            issued: None,
            expires: None,
            known: None,
            last_check: LastCheck {
                at: None,
                result: CheckResult::NeverChecked,
            },
        };
        assert_eq!(
            serde_json::to_string(&never).unwrap(),
            concat!(
                r#"{"state":"no_anchor","reason":null,"signer":null,"#,
                r#""source":"https://example.invalid/catalog/v1/","auto":false,"#,
                r#""serial":null,"issued":null,"expires":null,"known":null,"#,
                r#""last_check":{"at":null,"result":"never_checked"}}"#
            )
        );
    }

    // New keys appear only with a value: an inventory with no catalogue block
    // and a row that does not differ serialise exactly as before.
    #[test]
    fn test_catalog_block_and_differs_are_written_only_when_set() {
        let discovery = discovery(vec![pci_droplet("cam", "7d19", "")]);
        let mut inventory = run(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &discovery,
            &facts(&[]),
            &State::new(),
        );
        let plain = serde_json::to_value(&inventory).unwrap();
        assert!(plain.get("catalog").is_none());
        assert!(plain["droplets"][0].get("differs").is_none());

        inventory.catalog = Some(CatalogBlock {
            state: CatalogState::Absent,
            reason: None,
            signer: None,
            source: "https://example.invalid/catalog/v1/".to_string(),
            auto: true,
            serial: None,
            issued: None,
            expires: None,
            known: None,
            last_check: LastCheck {
                at: None,
                result: CheckResult::NeverChecked,
            },
        });
        inventory.droplets[0].differs = true;
        let set = serde_json::to_value(&inventory).unwrap();
        assert_eq!(set["catalog"]["state"], "absent");
        assert_eq!(set["droplets"][0]["differs"], true);
        assert_eq!(set["schema"], INVENTORY_SCHEMA);
    }

    // A conflict makes the resolver refuse everything: the inventory still
    // answers, by plain match, and says so.
    #[test]
    fn test_resolution_error_falls_back_to_plain_match() {
        let discovery = discovery(vec![
            pci_droplet("a-one", "7d19", "conflicts: [a-two]\n"),
            pci_droplet("a-two", "7d19", ""),
            pci_droplet("a-blocked", "7d19", "packages:\n  absent: [bad-pkg]\n"),
            pci_droplet("a-other", "7d19", "conditions:\n  edition: [enterprise]\n"),
            pci_droplet("a-applied", "7d19", ""),
        ]);
        let state = state_with(vec![record("a-applied", DropletStatus::Applied)]);
        let inventory = run(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &discovery,
            &facts(&["bad-pkg"]),
            &state,
        );
        assert!(inventory.resolution_error);
        let states: Vec<(&str, DropletState)> = inventory
            .droplets
            .iter()
            .map(|d| (d.name.as_str(), d.state))
            .collect();
        assert_eq!(
            states,
            vec![
                ("a-applied", DropletState::Applied),
                ("a-blocked", DropletState::Available),
                ("a-one", DropletState::Available),
                ("a-two", DropletState::Available),
                ("a-other", DropletState::OtherEdition),
            ]
        );
        assert!(serde_json::to_string(&inventory)
            .unwrap()
            .contains("\"resolution_error\":true"));
    }

    // A droplet with a PCI leaf for this device, in an `or` or alone, links;
    // a negated leaf, another vendor and a longer class do not.
    #[test]
    fn test_pci_leaf_matches_one_device() {
        let ids = PciIds {
            vendor: PciVendorId::new("8086".to_string()).unwrap(),
            device: PciDeviceId::new("7d19".to_string()).unwrap(),
            class: PciClass::new("0480".to_string()).unwrap(),
        };
        let leaf = |yaml: &str| -> Selector { serde_yaml::from_str(yaml).unwrap() };
        assert!(pci_leaf_matches(
            &leaf("type: pci\nvendor: \"8086\"\ndevice: \"7d19\"\n"),
            &ids
        ));
        assert!(pci_leaf_matches(
            &leaf("type: pci\nvendor: \"8086\"\nclass: \"0480\"\n"),
            &ids
        ));
        assert!(pci_leaf_matches(
            &leaf(
                "type: or\nor:\n  - type: pci\n    vendor: \"10de\"\n  - type: pci\n    vendor: \"8086\"\n    device: \"7d19\"\n"
            ),
            &ids
        ));
        assert!(!pci_leaf_matches(
            &leaf("type: pci\nvendor: \"8086\"\ndevice: \"7d19\"\nnot: true\n"),
            &ids
        ));
        assert!(!pci_leaf_matches(
            &leaf("type: pci\nvendor: \"8086\"\ndevice: \"a75d\"\n"),
            &ids
        ));
        assert!(!pci_leaf_matches(
            &leaf("type: pci\nvendor: \"10de\"\n"),
            &ids
        ));
        assert!(!pci_leaf_matches(
            &leaf("type: pci\nvendor: \"8086\"\nclass: \"0300\"\n"),
            &ids
        ));
        assert!(!pci_leaf_matches(
            &leaf("type: acpi\nhid: OVTI08F4\n"),
            &ids
        ));
    }

    // An applied droplet beats the kernel driver; so does an available one
    // (the camera has its driver but not its stack); a blocked one does not.
    #[test]
    fn test_device_state_order_applied_wins_over_driver() {
        let discovery = discovery(vec![
            pci_droplet("a-applied", "7d19", "family: camera\n"),
            pci_droplet("b-available", "a75d", "family: camera\n"),
            pci_droplet("e-blocked", "4e19", "packages:\n  absent: [bad-pkg]\n"),
        ]);
        let state = state_with(vec![record("a-applied", DropletStatus::Applied)]);
        let scan = DeviceScan {
            devices: vec![
                pci_scan(
                    "0000:00:00.0",
                    "7d19",
                    Some("intel-ipu6"),
                    Some(Family::Camera),
                ),
                pci_scan(
                    "0000:00:01.0",
                    "a75d",
                    Some("intel-ipu6"),
                    Some(Family::Camera),
                ),
                pci_scan("0000:00:02.0", "462e", Some("other"), Some(Family::Camera)),
                pci_scan("0000:00:03.0", "465d", None, Some(Family::Camera)),
                pci_scan("0000:00:04.0", "4e19", Some("other"), Some(Family::Camera)),
                pci_scan("0000:00:05.0", "9a19", Some("other"), None),
            ],
        };
        let inventory = run(
            &pci_hardware(&["7d19", "a75d", "4e19"]),
            &scan,
            &discovery,
            &facts(&["bad-pkg"]),
            &state,
        );
        let state_of = |slot: &str| device_row(&inventory, &format!("pci:{slot}")).state;
        assert_eq!(state_of("0000:00:00.0"), DeviceState::Applied);
        assert_eq!(state_of("0000:00:01.0"), DeviceState::Available);
        assert_eq!(state_of("0000:00:02.0"), DeviceState::KernelDriver);
        assert_eq!(state_of("0000:00:03.0"), DeviceState::Unsupported);
        let blocked = device_row(&inventory, "pci:0000:00:04.0");
        assert_eq!(blocked.state, DeviceState::KernelDriver);
        assert_eq!(blocked.droplet.as_deref(), Some("e-blocked"));
        assert_eq!(blocked.droplet_state, Some(DropletState::Blocked));
        // No family and no linked droplet: no row.
        assert_eq!(inventory.devices.len(), 5);
        assert!(inventory.devices.iter().all(|d| d.id != "pci:0000:00:05.0"));
    }

    // A droplet's family wins over the class table; a device is sorted by
    // family, then by id.
    #[test]
    fn test_droplet_family_wins_and_devices_sort_by_family_then_id() {
        // The class table does not know 0000:00:01.0: the droplet's family
        // names it.
        let discovery = discovery(vec![pci_droplet("ir", "7d19", "family: infrared\n")]);
        let scan = DeviceScan {
            devices: vec![
                pci_scan("0000:00:09.0", "aaaa", Some("snd"), Some(Family::Audio)),
                pci_scan("0000:00:02.0", "bbbb", Some("i915"), Some(Family::Graphics)),
                pci_scan("0000:00:01.0", "7d19", None, None),
                pci_scan("0000:00:00.0", "cccc", Some("i915"), Some(Family::Graphics)),
            ],
        };
        let inventory = run(
            &pci_hardware(&["7d19"]),
            &scan,
            &discovery,
            &facts(&[]),
            &State::new(),
        );
        let order: Vec<(&str, Option<Family>)> = inventory
            .devices
            .iter()
            .map(|d| (d.id.as_str(), d.family))
            .collect();
        assert_eq!(
            order,
            vec![
                ("pci:0000:00:01.0", Some(Family::Infrared)),
                ("pci:0000:00:00.0", Some(Family::Graphics)),
                ("pci:0000:00:02.0", Some(Family::Graphics)),
                ("pci:0000:00:09.0", Some(Family::Audio)),
            ]
        );
    }

    // Several droplets on one device: the strongest state, then the name.
    #[test]
    fn test_strongest_droplet_links_to_the_device() {
        let discovery = discovery(vec![
            pci_droplet("zz-partial", "7d19", "family: camera\n"),
            pci_droplet("aa-available", "7d19", "family: camera\n"),
            pci_droplet("bb-available", "7d19", "family: camera\n"),
            // Another family than the class table's: never linked here.
            pci_droplet("ir-elsewhere", "7d19", "family: infrared\n"),
        ]);
        let scan = DeviceScan {
            devices: vec![pci_scan(
                "0000:00:00.0",
                "7d19",
                Some("intel-ipu6"),
                Some(Family::Camera),
            )],
        };
        let hardware = pci_hardware(&["7d19"]);

        let partial = state_with(vec![record("zz-partial", DropletStatus::Partial)]);
        let inventory = run(&hardware, &scan, &discovery, &facts(&[]), &partial);
        let device = device_row(&inventory, "pci:0000:00:00.0");
        assert_eq!(device.droplet.as_deref(), Some("zz-partial"));
        assert_eq!(device.droplet_state, Some(DropletState::Partial));
        assert_eq!(device.state, DeviceState::Available);
        assert_eq!(device.family, Some(Family::Camera));

        let inventory = run(&hardware, &scan, &discovery, &facts(&[]), &State::new());
        let device = device_row(&inventory, "pci:0000:00:00.0");
        assert_eq!(device.droplet.as_deref(), Some("aa-available"));
        assert_eq!(device.family, Some(Family::Camera));
        assert!(droplet_row(&inventory, "ir-elsewhere")
            .device_ids
            .is_empty());
        // Every linked droplet lists the device, not only the chosen one.
        for name in ["zz-partial", "aa-available", "bb-available"] {
            assert_eq!(
                droplet_row(&inventory, name).device_ids,
                vec!["pci:0000:00:00.0".to_string()]
            );
        }
    }

    // The infrared sensor has no PCI or USB device: an ACPI row appears from
    // the droplet's ACPI leaf, named after the family.
    #[test]
    fn test_infrared_acpi_row() {
        let discovery = discovery(vec![
            pci_droplet("camera-ipu6", "7d19", "family: camera\n"),
            droplet(
                "camera-hm1092-ir",
                "family: infrared\nrequires: [camera-ipu6]\nselectors:\n  - type: pci\n    vendor: \"8086\"\n    device: \"7d19\"\n  - type: acpi\n    hid: HIMX1092\n",
            ),
            droplet(
                "camera-ov08x40-cvs",
                "family: camera\nselectors:\n  - type: pci\n    vendor: \"8086\"\n    device: \"7d19\"\n  - type: acpi\n    hid: OVTI08F4\n  - type: acpi\n    hid: INTC10E0\n",
            ),
            droplet(
                "acpi-only-camera",
                "family: camera\nselectors:\n  - type: acpi\n    hid: OVTI02E1\n",
            ),
            droplet(
                "other-acpi",
                "family: camera\nselectors:\n  - type: acpi\n    hid: OVTI01A0\n",
            ),
        ]);
        let hardware = with_acpi(
            pci_hardware(&["7d19"]),
            &["HIMX1092", "OVTI08F4", "INTC10E0", "OVTI02E1"],
        );
        let scan = DeviceScan {
            devices: vec![pci_scan(
                "0000:00:05.0",
                "7d19",
                Some("intel-ipu6"),
                Some(Family::Camera),
            )],
        };
        let state = state_with(vec![record("camera-ipu6", DropletStatus::Applied)]);
        let inventory = run(&hardware, &scan, &discovery, &facts(&[]), &state);

        let ir = device_row(&inventory, "acpi:HIMX1092");
        assert_eq!(
            serde_json::to_string(ir).unwrap(),
            concat!(
                r#"{"id":"acpi:HIMX1092","family":"infrared","name":"Built-in infrared camera (HIMX1092)","#,
                r#""bus":"acpi","hw_id":"HIMX1092","driver":null,"state":"available","#,
                r#""droplet":"camera-hm1092-ir","droplet_state":"available"}"#
            )
        );
        // A camera droplet shown on its PCI device adds no ACPI row: its
        // sensor and its bridge are behind that same device.
        assert!(inventory.devices.iter().all(|d| d.id != "acpi:OVTI08F4"));
        assert!(inventory.devices.iter().all(|d| d.id != "acpi:INTC10E0"));
        assert_eq!(
            droplet_row(&inventory, "camera-ov08x40-cvs").device_ids,
            vec!["pci:0000:00:05.0".to_string()]
        );
        // A camera droplet with ACPI leaves only gets its sensor's row.
        let sensor = device_row(&inventory, "acpi:OVTI02E1");
        assert_eq!(sensor.name, "Built-in camera (OVTI02E1)");
        assert_eq!(sensor.family, Some(Family::Camera));
        assert_eq!(sensor.droplet.as_deref(), Some("acpi-only-camera"));
        // A node the machine lacks has no row.
        assert!(inventory.devices.iter().all(|d| d.id != "acpi:OVTI01A0"));
        // The infrared droplet is not linked to the IPU6, a camera unit.
        assert_eq!(
            droplet_row(&inventory, "camera-hm1092-ir").device_ids,
            vec!["acpi:HIMX1092".to_string()]
        );
        let ipu6 = device_row(&inventory, "pci:0000:00:05.0");
        assert_eq!(ipu6.family, Some(Family::Camera));
        assert_eq!(ipu6.droplet.as_deref(), Some("camera-ipu6"));
    }

    // An ACPI row needs a camera or infrared droplet: other families add none.
    #[test]
    fn test_acpi_row_needs_a_camera_or_infrared_droplet() {
        let discovery = discovery(vec![
            droplet(
                "no-family",
                "selectors:\n  - type: acpi\n    hid: OVTI08F4\n",
            ),
            droplet(
                "wifi-thing",
                "family: wifi\nselectors:\n  - type: acpi\n    hid: OVTI08F4\n",
            ),
        ]);
        let hardware = with_acpi(pci_hardware(&[]), &["OVTI08F4"]);
        let inventory = run(
            &hardware,
            &no_scan(),
            &discovery,
            &facts(&[]),
            &State::new(),
        );
        assert!(inventory.devices.is_empty());
        assert_eq!(inventory.droplets.len(), 2);
    }

    #[test]
    fn test_usb_device_without_a_family_droplet_is_not_linked_and_keeps_its_family() {
        let discovery = discovery(vec![pci_droplet("cam", "7d19", "family: camera\n")]);
        let scan = DeviceScan {
            devices: vec![
                ScannedDevice {
                    id: "usb:3-4".to_string(),
                    bus: Bus::Usb,
                    hw_id: "27c6:5110".to_string(),
                    name: "Example Reader".to_string(),
                    driver: Some("libfprint".to_string()),
                    class_family: Some(Family::Fingerprint),
                    pci: None,
                },
                ScannedDevice {
                    id: "usb:3-5".to_string(),
                    bus: Bus::Usb,
                    hw_id: "0bda:5678".to_string(),
                    name: "Example Camera".to_string(),
                    driver: None,
                    class_family: Some(Family::Camera),
                    pci: None,
                },
            ],
        };
        let inventory = run(
            &pci_hardware(&["7d19"]),
            &scan,
            &discovery,
            &facts(&[]),
            &State::new(),
        );
        let reader = device_row(&inventory, "usb:3-4");
        assert_eq!(reader.state, DeviceState::KernelDriver);
        assert_eq!(reader.droplet, None);
        assert_eq!(reader.droplet_state, None);
        assert_eq!(
            device_row(&inventory, "usb:3-5").state,
            DeviceState::Unsupported
        );
        assert!(droplet_row(&inventory, "cam").device_ids.is_empty());
    }

    fn usb_scan(id: &str, hw_id: &str, driver: Option<&str>, family: Family) -> ScannedDevice {
        ScannedDevice {
            id: format!("usb:{id}"),
            bus: Bus::Usb,
            hw_id: hw_id.to_string(),
            name: format!("Device {hw_id}"),
            driver: driver.map(str::to_string),
            class_family: Some(family),
            pci: None,
        }
    }

    fn reader_droplet(selectors: &str) -> Droplet {
        droplet("reader", &format!("family: fingerprint\n{selectors}"))
    }

    fn reader_machine() -> Hardware {
        let mut hardware = pci_hardware(&[]);
        hardware.fingerprint_reader = true;
        hardware
    }

    fn reader_scan() -> DeviceScan {
        DeviceScan {
            devices: vec![
                usb_scan("3-4", "27c6:634c", Some("libfprint"), Family::Fingerprint),
                usb_scan("3-5", "0bda:5678", Some("uvcvideo"), Family::Camera),
            ],
        }
    }

    const FAMILY_RULE: &str = "selectors:\n  - type: family\n    family: fingerprint\n";

    #[test]
    fn test_reader_is_linked_to_the_family_droplet() {
        let discovery = discovery(vec![reader_droplet(FAMILY_RULE)]);
        let inventory = run(
            &reader_machine(),
            &reader_scan(),
            &discovery,
            &facts(&[]),
            &State::new(),
        );

        let row = droplet_row(&inventory, "reader");
        assert_eq!(row.state, DropletState::Available);
        assert_eq!(row.device_ids, ["usb:3-4"]);
        assert!(row.targets.is_empty());

        let reader = device_row(&inventory, "usb:3-4");
        assert_eq!(reader.state, DeviceState::Available);
        assert_eq!(reader.droplet.as_deref(), Some("reader"));
        assert_eq!(reader.droplet_state, Some(DropletState::Available));

        // A USB camera is linked to nothing.
        let camera = device_row(&inventory, "usb:3-5");
        assert_eq!(camera.state, DeviceState::KernelDriver);
        assert_eq!(camera.droplet, None);
    }

    #[test]
    fn test_applied_family_droplet_makes_its_reader_applied() {
        let discovery = discovery(vec![reader_droplet(FAMILY_RULE)]);
        let state = state_with(vec![record("reader", DropletStatus::Applied)]);
        let inventory = run(
            &reader_machine(),
            &reader_scan(),
            &discovery,
            &facts(&["fprintd"]),
            &state,
        );

        let reader = device_row(&inventory, "usb:3-4");
        assert_eq!(reader.state, DeviceState::Applied);
        assert_eq!(reader.droplet_state, Some(DropletState::Applied));
        assert_eq!(droplet_row(&inventory, "reader").device_ids, ["usb:3-4"]);
    }

    #[test]
    fn test_family_leaf_inside_or_links_the_reader() {
        let discovery = discovery(vec![reader_droplet(
            "selectors:\n  - type: or\n    or:\n      - type: pci\n        vendor: \"10de\"\n      - type: family\n        family: fingerprint\n",
        )]);
        let inventory = run(
            &reader_machine(),
            &reader_scan(),
            &discovery,
            &facts(&[]),
            &State::new(),
        );

        let row = droplet_row(&inventory, "reader");
        assert_eq!(row.device_ids, ["usb:3-4"]);
        assert_eq!(row.targets.len(), 1, "only the PCI leaf names hardware");
    }

    #[test]
    fn test_family_droplet_without_a_reader_has_no_row_and_no_link() {
        let discovery = discovery(vec![reader_droplet(FAMILY_RULE)]);
        let scan = DeviceScan {
            devices: vec![usb_scan("3-5", "0bda:5678", None, Family::Camera)],
        };
        let inventory = run(
            &pci_hardware(&[]),
            &scan,
            &discovery,
            &facts(&[]),
            &State::new(),
        );
        assert!(inventory.droplets.is_empty());
        assert_eq!(
            device_row(&inventory, "usb:3-5").state,
            DeviceState::Unsupported
        );
    }

    #[test]
    fn test_required_by_lists_applied_and_partial_requirers() {
        let discovery = discovery(vec![
            pci_droplet("base", "7d19", ""),
            pci_droplet("dep-applied", "7d19", "requires: [base]\n"),
            pci_droplet("dep-partial", "7d19", "requires: [base]\n"),
            pci_droplet("dep-available", "7d19", "requires: [base]\n"),
        ]);
        let state = state_with(vec![
            record("base", DropletStatus::Applied),
            record("dep-partial", DropletStatus::Partial),
            record("dep-applied", DropletStatus::Applied),
        ]);
        let inventory = run(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &discovery,
            &facts(&[]),
            &state,
        );
        assert_eq!(
            droplet_row(&inventory, "base").required_by,
            vec!["dep-applied".to_string(), "dep-partial".to_string()]
        );
        assert_eq!(
            droplet_row(&inventory, "dep-available").requires,
            vec!["base".to_string()]
        );
        assert!(droplet_row(&inventory, "dep-applied")
            .required_by
            .is_empty());
    }

    // A droplet only the state knows gets a minimal row built from its
    // record; a `local:` origin is local, any other is system.
    #[test]
    fn test_state_only_droplet_is_not_shipped() {
        let mut gone = record("gone-droplet", DropletStatus::Partial);
        gone.repo = "local:/srv/droplets/gone-droplet".to_string();
        gone.packages_added =
            vec![crate::core::types::PackageName::new("pkg-x".to_string()).unwrap()];
        gone.files = vec![AppliedFile {
            target: PathBuf::from("/etc/x.conf"),
            mode: Default::default(),
            uid: 0,
            gid: 0,
            sha256: String::new(),
        }];
        gone.patches = vec![AppliedPatch {
            target: PathBuf::from("/etc/hyprnux/hyprland.d/40-droplet-gone-droplet.lua"),
            checksum: String::new(),
            created: true,
            mode: Default::default(),
            uid: 0,
            gid: 0,
            sha256: String::new(),
        }];
        let old = record("old-system", DropletStatus::Applied);
        let inventory = run(
            &pci_hardware(&[]),
            &no_scan(),
            &Discovery::default(),
            &facts(&[]),
            &state_with(vec![gone, old]),
        );

        let row = droplet_row(&inventory, "gone-droplet");
        assert!(!row.shipped);
        assert_eq!(row.state, DropletState::Partial);
        assert_eq!(row.source, SourceKind::Local);
        assert_eq!(row.description, "");
        assert_eq!(row.family, None);
        assert_eq!(row.editions, Edition::ALL.to_vec());
        assert!(row.targets.is_empty());
        assert!(row.device_ids.is_empty());
        assert!(row.requires.is_empty());
        assert!(row.blocked.is_empty());
        assert_eq!(row.withdrawn, None);
        assert!(!row.catalog_unavailable);
        assert_eq!(
            row.changes,
            Changes {
                packages: vec!["pkg-x".to_string()],
                files: vec!["/etc/x.conf".to_string()],
                patches: vec!["/etc/hyprnux/hyprland.d/40-droplet-gone-droplet.lua".to_string()],
            }
        );

        let system = droplet_row(&inventory, "old-system");
        assert!(!system.shipped);
        assert_eq!(system.source, SourceKind::System);
        assert_eq!(system.state, DropletState::Applied);
    }

    // A record whose origin is the catalogue shows as a catalogue droplet
    // when nothing else knows it; an origin that names no kind stays system.
    #[test]
    fn test_state_only_catalog_record_is_a_catalog_row() {
        let mut from_catalog = record("from-catalog", DropletStatus::Applied);
        from_catalog.repo = "catalog".to_string();
        let mut other = record("from-repo", DropletStatus::Applied);
        other.repo = "official".to_string();
        let inventory = run(
            &pci_hardware(&[]),
            &no_scan(),
            &Discovery::default(),
            &facts(&[]),
            &state_with(vec![from_catalog, other]),
        );

        assert_eq!(
            droplet_row(&inventory, "from-catalog").source,
            SourceKind::Catalog
        );
        assert_eq!(
            droplet_row(&inventory, "from-repo").source,
            SourceKind::System
        );
    }

    // Applied or partial: what the record holds. Otherwise: what an install
    // would add, less the packages already installed.
    #[test]
    fn test_changes_recorded_or_planned() {
        let extra = "packages:\n  install: [pkg-a, pkg-b]\npatches:\n  /etc/hyprnux/hyprland.d/40-droplet-NAME.lua:\n    mode: append\n    file: patches/hyprland.lua\n";
        let discovery = discovery(vec![
            pci_droplet("planned", "7d19", &extra.replace("NAME", "planned")),
            pci_droplet("recorded", "7d19", &extra.replace("NAME", "recorded")),
        ]);
        let mut recorded = record("recorded", DropletStatus::Applied);
        recorded.packages_added =
            vec![crate::core::types::PackageName::new("pkg-b".to_string()).unwrap()];
        let inventory = run(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &discovery,
            &facts(&["pkg-a"]),
            &state_with(vec![recorded]),
        );
        assert_eq!(
            droplet_row(&inventory, "planned").changes,
            Changes {
                packages: vec!["pkg-b".to_string()],
                files: Vec::new(),
                patches: vec!["/etc/hyprnux/hyprland.d/40-droplet-planned.lua".to_string()],
            }
        );
        // The record holds no patch and no file: the droplet file is not read.
        assert_eq!(
            droplet_row(&inventory, "recorded").changes,
            Changes {
                packages: vec!["pkg-b".to_string()],
                files: Vec::new(),
                patches: Vec::new(),
            }
        );
    }

    #[test]
    fn test_unreadable_package_database_lists_every_package_to_add() {
        let discovery = discovery(vec![pci_droplet(
            "cam",
            "7d19",
            "packages:\n  install: [pkg-a, pkg-b]\n",
        )]);
        let system = SystemFacts {
            kernels: Ok(Vec::new()),
            packages: Err("no database".to_string()),
            notes: Vec::new(),
        };
        let inventory = run(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &discovery,
            &system,
            &State::new(),
        );
        assert_eq!(
            droplet_row(&inventory, "cam").changes.packages,
            vec!["pkg-a".to_string(), "pkg-b".to_string()]
        );
    }

    #[test]
    fn test_targets_flatten_or_and_skip_not_and_cpu() {
        let droplet = droplet(
            "t",
            concat!(
                "selectors:\n",
                "  - type: or\n    or:\n",
                "      - type: pci\n        vendor: \"8086\"\n        device: \"7d19\"\n",
                "      - type: pci\n        vendor: \"8086\"\n        device: \"a75d\"\n",
                "  - type: acpi\n    hid: OVTI08F4\n",
                "  - type: dmi\n    sys_vendor: \"LENOVO\"\n    product_name: \"21XX*\"\n",
                "  - type: cpu\n    vendor: \"GenuineIntel\"\n",
                "  - type: pci\n    vendor: \"ffff\"\n    not: true\n",
                "  - type: pci\n    vendor: \"10de\"\n    class: \"0300\"\n",
                "  - type: pci\n    vendor: \"1002\"\n",
            ),
        );
        let target = |kind, id: &str| Target {
            kind,
            id: id.to_string(),
        };
        assert_eq!(
            targets(&droplet),
            vec![
                target(TargetKind::Pci, "8086:7d19"),
                target(TargetKind::Pci, "8086:a75d"),
                target(TargetKind::Acpi, "OVTI08F4"),
                target(TargetKind::Dmi, "LENOVO"),
                target(TargetKind::Dmi, "21XX*"),
                target(TargetKind::PciClass, "10de:0300"),
                target(TargetKind::Pci, "1002"),
            ]
        );
        assert_eq!(
            serde_json::to_value(TargetKind::PciClass).unwrap(),
            serde_json::json!("pci_class")
        );
    }

    #[test]
    fn test_editions_list_the_three_without_a_condition() {
        let discovery = discovery(vec![
            pci_droplet("any", "7d19", ""),
            pci_droplet(
                "paid",
                "7d19",
                "conditions:\n  edition: [enterprise, pro]\n",
            ),
        ]);
        let inventory = run(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &discovery,
            &facts(&[]),
            &State::new(),
        );
        assert_eq!(
            droplet_row(&inventory, "any").editions,
            Edition::ALL.to_vec()
        );
        assert_eq!(
            droplet_row(&inventory, "paid").editions,
            vec![Edition::Pro, Edition::Enterprise]
        );
    }

    // A local folder droplet that `install` applies is local and listed; a
    // local one `install` never applies has no row.
    #[test]
    fn test_local_source_rows() {
        let mut discovery = discovery(vec![
            pci_droplet("from-system", "7d19", ""),
            pci_droplet("from-dir", "7d19", ""),
        ]);
        discovery.droplets[1].source = DropletSource::Dir;
        let inventory = run(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &discovery,
            &facts(&[]),
            &State::new(),
        );
        assert_eq!(
            droplet_row(&inventory, "from-system").source,
            SourceKind::System
        );
        // A folder without an open payload is never applied: no row unless
        // the state records it.
        assert!(inventory.droplets.iter().all(|d| d.name != "from-dir"));

        let state = state_with(vec![record("from-dir", DropletStatus::Applied)]);
        let inventory = run(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &discovery,
            &facts(&[]),
            &state,
        );
        let row = droplet_row(&inventory, "from-dir");
        assert_eq!(row.source, SourceKind::Local);
        // Nothing delivers it any more: it can only be removed.
        assert!(!row.shipped);
        assert!(droplet_row(&inventory, "from-system").shipped);
    }

    #[test]
    fn test_last_run_is_null_without_history() {
        assert_eq!(last_run(&State::new()), None);
    }

    #[test]
    fn test_last_run_undoable_lists_droplets_in_undo_order() {
        let mut state = state_with(vec![
            record("camera-ipu6", DropletStatus::Applied),
            record("camera-ov08x40-cvs", DropletStatus::Applied),
        ]);
        state.history = vec![snapshot(
            "install",
            &["camera-ipu6", "camera-ov08x40-cvs"],
            "0123456789abcdef0123456789abcdef",
        )];
        let last = last_run(&state).unwrap();
        assert_eq!(
            serde_json::to_string(&last).unwrap(),
            concat!(
                r#"{"at":"2026-12-07T09:30:00Z","droplets":["camera-ov08x40-cvs","camera-ipu6"],"#,
                r#""undoable":true,"reason":null}"#
            )
        );
    }

    #[test]
    fn test_last_run_reasons() {
        let command = "0123456789abcdef0123456789abcdef";
        let reason_of = |state: &State| {
            let last = last_run(state).unwrap();
            assert!(!last.undoable);
            assert!(last.droplets.is_empty());
            assert_eq!(last.at, "2026-12-07T09:30:00Z");
            last.reason.unwrap()
        };
        let applied = || state_with(vec![record("a", DropletStatus::Applied)]);

        // The last run was an undo: nothing is left to undo.
        let mut state = applied();
        state.history = vec![
            snapshot("install", &["a"], command),
            snapshot("undo", &["a"], command),
        ];
        assert_eq!(reason_of(&state), LastRunReason::Nothing);

        // Every droplet of the install is already gone.
        let mut state = State::new();
        state.history = vec![snapshot("install", &["a"], command)];
        assert_eq!(reason_of(&state), LastRunReason::Nothing);

        let mut state = applied();
        state.history = vec![
            snapshot("install", &["a"], command),
            snapshot("disable", &["a"], ""),
        ];
        assert_eq!(reason_of(&state), LastRunReason::LastWasRemove);

        let mut state = applied();
        state.history = vec![
            snapshot("install", &["a"], command),
            snapshot("resume", &["a"], ""),
        ];
        assert_eq!(reason_of(&state), LastRunReason::LastWasResume);

        let mut state = applied();
        state.history = vec![snapshot("install", &["a"], "")];
        assert_eq!(reason_of(&state), LastRunReason::LegacyEntry);

        let mut state = applied();
        state.history = vec![snapshot("something-new", &["a"], "")];
        assert_eq!(reason_of(&state), LastRunReason::Other);
    }

    #[test]
    fn test_last_run_reason_words() {
        let words = serde_json::to_value([
            LastRunReason::Nothing,
            LastRunReason::LastWasRemove,
            LastRunReason::LastWasResume,
            LastRunReason::LegacyEntry,
            LastRunReason::Other,
        ])
        .unwrap();
        assert_eq!(
            words,
            serde_json::json!([
                "nothing",
                "last_was_remove",
                "last_was_resume",
                "legacy_entry",
                "other"
            ])
        );
    }

    #[test]
    fn test_closed_value_words() {
        assert_eq!(
            serde_json::to_value([
                DropletState::Partial,
                DropletState::Applied,
                DropletState::Available,
                DropletState::Blocked,
                DropletState::OtherEdition
            ])
            .unwrap(),
            serde_json::json!([
                "partial",
                "applied",
                "available",
                "blocked",
                "other_edition"
            ])
        );
        assert_eq!(
            serde_json::to_value([
                DeviceState::Applied,
                DeviceState::Available,
                DeviceState::KernelDriver,
                DeviceState::Unsupported
            ])
            .unwrap(),
            serde_json::json!(["applied", "available", "kernel_driver", "unsupported"])
        );
        assert_eq!(
            serde_json::to_value([SourceKind::System, SourceKind::Local, SourceKind::Catalog])
                .unwrap(),
            serde_json::json!(["system", "local", "catalog"])
        );
        assert_eq!(
            serde_json::to_value([
                WithdrawnReason::Malicious,
                WithdrawnReason::Vulnerable,
                WithdrawnReason::Superseded,
                WithdrawnReason::Broken,
                WithdrawnReason::Other
            ])
            .unwrap(),
            serde_json::json!(["malicious", "vulnerable", "superseded", "broken", "other"])
        );
    }

    // The same inputs give the same inventory, whatever the discovery order.
    #[test]
    fn test_assembly_is_deterministic() {
        let names = ["m-one", "a-two", "z-three", "b-four"];
        let forward = discovery(names.iter().map(|n| pci_droplet(n, "7d19", "")).collect());
        let backward = discovery(
            names
                .iter()
                .rev()
                .map(|n| pci_droplet(n, "7d19", ""))
                .collect(),
        );
        let hardware = pci_hardware(&["7d19"]);
        let a = run(&hardware, &no_scan(), &forward, &facts(&[]), &State::new());
        let b = run(&hardware, &no_scan(), &backward, &facts(&[]), &State::new());
        assert_eq!(a, b);
    }

    const BUILT: &str = "kernel:\n  dkms_built:\n    series: \"7.3\"\n    modules: [hm1092]\n";
    const DKMS_COPY: &str =
        "updates/dkms/hm1092.ko.zst: kernel/drivers/media/v4l2-core/v4l2-fwnode.ko.zst\n";

    /// One bootable kernel whose `modules.dep` is `dep`.
    fn facts_with_kernel(release: &str, dep: &str) -> SystemFacts {
        SystemFacts {
            kernels: Ok(vec![BootKernel {
                release: release.to_string(),
                version: KernelVersion::from_release(release),
                modules: Ok(ModuleIndex::parse(release, dep, "")),
            }]),
            packages: Ok(BTreeSet::new()),
            notes: Vec::new(),
        }
    }

    /// The inventory of one droplet `cam` for a device the machine has.
    fn compat_run(records: Vec<AppliedDroplet>, extra: &str, system: &SystemFacts) -> Inventory {
        run(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &discovery(vec![pci_droplet("cam", "7d19", extra)]),
            system,
            &state_with(records),
        )
    }

    // An applied droplet whose module no bootable kernel of the series holds
    // shows the code, right after `blocked` in the JSON.
    #[test]
    fn test_applied_droplet_with_a_module_not_built_shows_the_code() {
        let inventory = compat_run(
            vec![record("cam", DropletStatus::Applied)],
            BUILT,
            &facts_with_kernel("7.3.6-arch1-2", ""),
        );
        let row = droplet_row(&inventory, "cam");
        assert_eq!(row.state, DropletState::Applied);
        assert_eq!(row.compat, vec![CompatCode::ModuleNotBuilt]);
        let json = serde_json::to_string(row).unwrap();
        assert!(
            json.contains(r#""blocked":[],"compat":["module_not_built"],"editions""#),
            "{json}"
        );
    }

    // A droplet that is not applied has no compat key, even when the same
    // kernel would fail it: the install checks it then, not the inventory.
    #[test]
    fn test_droplet_not_applied_has_no_compat_key() {
        let inventory = compat_run(Vec::new(), BUILT, &facts_with_kernel("7.3.6-arch1-2", ""));
        let row = droplet_row(&inventory, "cam");
        assert_eq!(row.state, DropletState::Available);
        assert!(row.compat.is_empty());
        let json = serde_json::to_string(row).unwrap();
        assert!(!json.contains("compat"), "{json}");
    }

    // A partial droplet is checked like an applied one.
    #[test]
    fn test_partial_droplet_shows_its_codes() {
        let inventory = compat_run(
            vec![record("cam", DropletStatus::Partial)],
            BUILT,
            &facts_with_kernel("7.4.1-arch1-1", DKMS_COPY),
        );
        let row = droplet_row(&inventory, "cam");
        assert_eq!(row.state, DropletState::Partial);
        assert_eq!(row.compat, vec![CompatCode::KernelSeriesNotCovered]);
    }

    // Nothing to report: the module is built, the droplet asks for no module
    // or the state alone knows it. The key stays out of the JSON.
    #[test]
    fn test_nothing_wrong_means_no_compat_key() {
        let built = compat_run(
            vec![record("cam", DropletStatus::Applied)],
            BUILT,
            &facts_with_kernel("7.3.6-arch1-2", DKMS_COPY),
        );
        let plain = compat_run(
            vec![record("cam", DropletStatus::Applied)],
            "",
            &facts_with_kernel("7.3.6-arch1-2", ""),
        );
        let state_only = run(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &Discovery::default(),
            &facts_with_kernel("7.3.6-arch1-2", ""),
            &state_with(vec![record("cam", DropletStatus::Applied)]),
        );
        for inventory in [built, plain, state_only] {
            let row = droplet_row(&inventory, "cam");
            assert!(row.compat.is_empty());
            let json = serde_json::to_string(row).unwrap();
            assert!(!json.contains("compat"), "{json}");
        }
    }

    const ADDS: &str = "packages:\n  install: [pkg-a]\n";

    // With updates pending, a droplet that would add a package is blocked
    // alone with its own code, and a droplet with no package goes on.
    #[test]
    fn test_pending_updates_block_a_droplet_that_adds_packages() {
        let discovery = discovery(vec![
            pci_droplet("adds", "7d19", ADDS),
            pci_droplet("plain", "7d20", ""),
        ]);
        let inventory = run_with(
            &pci_hardware(&["7d19", "7d20"]),
            &no_scan(),
            &discovery,
            &facts(&[]),
            &State::new(),
            SystemUpdates::Pending,
        );
        let adds = droplet_row(&inventory, "adds");
        assert_eq!(adds.state, DropletState::Blocked);
        assert_eq!(adds.blocked, [BlockCode::SystemUpdateNeeded]);
        assert_eq!(
            serde_json::to_value(&adds.blocked).unwrap(),
            serde_json::json!(["system_update_needed"])
        );
        let plain = droplet_row(&inventory, "plain");
        assert_eq!(plain.state, DropletState::Available);
        assert!(plain.blocked.is_empty());
        assert!(!inventory.resolution_error);
    }

    // Nothing to add, nothing set aside.
    #[test]
    fn test_pending_updates_leave_a_droplet_with_every_package_installed_available() {
        let discovery = discovery(vec![pci_droplet("adds", "7d19", ADDS)]);
        let inventory = run_with(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &discovery,
            &facts(&["pkg-a"]),
            &State::new(),
            SystemUpdates::Pending,
        );
        let row = droplet_row(&inventory, "adds");
        assert_eq!(row.state, DropletState::Available);
        assert!(row.blocked.is_empty());
    }

    // A recorded droplet keeps its row and gets no code.
    #[test]
    fn test_pending_updates_leave_recorded_droplets_alone() {
        let discovery = discovery(vec![
            pci_droplet("whole", "7d19", ADDS),
            pci_droplet("cut", "7d20", ADDS),
        ]);
        let state = state_with(vec![
            record("whole", DropletStatus::Applied),
            record("cut", DropletStatus::Partial),
        ]);
        let inventory = run_with(
            &pci_hardware(&["7d19", "7d20"]),
            &no_scan(),
            &discovery,
            &facts(&[]),
            &state,
            SystemUpdates::Pending,
        );
        let whole = droplet_row(&inventory, "whole");
        assert_eq!(whole.state, DropletState::Applied);
        assert!(whole.blocked.is_empty());
        let cut = droplet_row(&inventory, "cut");
        assert_eq!(cut.state, DropletState::Partial);
        assert!(cut.blocked.is_empty());
    }

    // An answer that is not "pending" gives the inventory it gave before.
    #[test]
    fn test_up_to_date_and_unknown_change_nothing() {
        let discovery = discovery(vec![
            pci_droplet("adds", "7d19", ADDS),
            pci_droplet("plain", "7d20", ""),
        ]);
        let hardware = pci_hardware(&["7d19", "7d20"]);
        let ask = |updates: SystemUpdates| {
            run_with(
                &hardware,
                &no_scan(),
                &discovery,
                &facts(&[]),
                &State::new(),
                updates,
            )
        };
        let unknown = ask(SystemUpdates::Unknown);
        assert_eq!(ask(SystemUpdates::UpToDate), unknown);
        let adds = droplet_row(&unknown, "adds");
        assert_eq!(adds.state, DropletState::Available);
        assert!(adds.blocked.is_empty());
        assert_ne!(ask(SystemUpdates::Pending), unknown);
    }

    // A resolver refusal is the plain match: blocked stays empty, whatever
    // pacman said.
    #[test]
    fn test_resolution_error_with_pending_updates_has_no_code() {
        let discovery = discovery(vec![
            pci_droplet(
                "a-one",
                "7d19",
                "conflicts: [a-two]\npackages:\n  install: [pkg-a]\n",
            ),
            pci_droplet("a-two", "7d19", ADDS),
        ]);
        let inventory = run_with(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &discovery,
            &facts(&[]),
            &State::new(),
            SystemUpdates::Pending,
        );
        assert!(inventory.resolution_error);
        assert_eq!(inventory.droplets.len(), 2);
        for row in &inventory.droplets {
            assert_eq!(row.state, DropletState::Available, "{}", row.name);
            assert!(row.blocked.is_empty(), "{}", row.name);
        }
    }

    fn name_of(text: &str) -> DropletName {
        DropletName::new(text.to_string()).unwrap()
    }

    // The package withdraws `name`: every version, or the ones under `below`.
    fn withdrawal(name: &str, below: Option<u32>) -> Retained {
        Retained::from_index(
            &Signer::Hyprnux,
            &Withdrawal {
                name: name_of(name),
                below,
                reason: WithdrawalReason::Vulnerable,
                note: Some("a fix needs a new package".to_string()),
                replaced_by: Some(name_of("newer")),
            },
        )
    }

    fn withdrawing(droplets: Vec<Droplet>, held: Vec<Retained>) -> Discovery {
        let mut found = discovery(droplets);
        found.catalog.withdrawn = held;
        found
    }

    fn from_catalog(name: &str, status: DropletStatus) -> AppliedDroplet {
        let mut found = record(name, status);
        found.repo = "catalog".to_string();
        found
    }

    // A droplet that matches the machine and is withdrawn, and is not
    // applied, is blocked with `withdrawn` and says why. What requires it is
    // blocked with `requires_withdrawn`, and a droplet that has nothing to do
    // with it stays available: no refusal, no resolution error.
    #[test]
    fn test_a_withdrawn_droplet_and_what_requires_it_are_blocked_alone() {
        let found = withdrawing(
            vec![
                pci_droplet("base", "7d19", ""),
                pci_droplet("user", "7d20", "requires: [base]\n"),
                pci_droplet("free", "7d21", ""),
            ],
            vec![withdrawal("base", None)],
        );
        let hardware = pci_hardware(&["7d19", "7d20", "7d21"]);
        let inventory = run(&hardware, &no_scan(), &found, &facts(&[]), &State::new());
        assert!(!inventory.resolution_error);

        let base = droplet_row(&inventory, "base");
        assert_eq!(base.state, DropletState::Blocked);
        assert_eq!(base.blocked, [BlockCode::Withdrawn]);
        let why = base.withdrawn.as_ref().unwrap();
        assert_eq!(why.reason, WithdrawnReason::Vulnerable);
        assert_eq!(why.note.as_deref(), Some("a fix needs a new package"));
        assert_eq!(why.replaced_by.as_deref(), Some("newer"));
        let user = droplet_row(&inventory, "user");
        assert_eq!(user.state, DropletState::Blocked);
        assert_eq!(user.blocked, [BlockCode::RequiresWithdrawn]);
        assert_eq!(user.withdrawn, None);
        let free = droplet_row(&inventory, "free");
        assert_eq!(free.state, DropletState::Available);
        assert_eq!(free.withdrawn, None);
    }

    // A withdrawn droplet that is applied stays applied: its row carries the
    // withdrawal and nothing else changes, and what is applied of it keeps
    // its state. A withdrawal under a version does not reach a higher one.
    #[test]
    fn test_an_applied_withdrawn_droplet_keeps_its_state_and_shows_the_withdrawal() {
        let found = withdrawing(
            vec![
                pci_droplet("base", "7d19", ""),
                pci_droplet("other", "7d20", ""),
            ],
            vec![withdrawal("base", None), withdrawal("other", Some(1))],
        );
        let hardware = pci_hardware(&["7d19", "7d20"]);
        let state = state_with(vec![record("base", DropletStatus::Applied)]);
        let inventory = run(&hardware, &no_scan(), &found, &facts(&[]), &state);

        let base = droplet_row(&inventory, "base");
        assert_eq!(base.state, DropletState::Applied);
        assert!(base.blocked.is_empty());
        let why = base.withdrawn.as_ref().unwrap();
        assert_eq!(why.reason, WithdrawnReason::Vulnerable);
        // Version 1 is not under 1: the withdrawal of `other` misses it.
        let other = droplet_row(&inventory, "other");
        assert_eq!(other.state, DropletState::Available);
        assert_eq!(other.withdrawn, None);
    }

    // A droplet applied from the catalogue whose copy in force is the
    // package's, or that no source ships any more, says the catalogue does
    // not serve it. Both are shown as catalogue droplets. A record of the
    // package is never marked.
    #[test]
    fn test_a_record_from_the_catalog_without_its_copy_is_unavailable() {
        let found = discovery(vec![
            pci_droplet("shipped", "7d19", ""),
            pci_droplet("plain", "7d20", ""),
        ]);
        let state = state_with(vec![
            from_catalog("shipped", DropletStatus::Applied),
            from_catalog("gone", DropletStatus::Partial),
            record("plain", DropletStatus::Applied),
        ]);
        let hardware = pci_hardware(&["7d19", "7d20"]);
        let inventory = run(&hardware, &no_scan(), &found, &facts(&[]), &state);

        let shipped = droplet_row(&inventory, "shipped");
        assert!(shipped.catalog_unavailable);
        assert_eq!(shipped.source, SourceKind::Catalog);
        assert_eq!(shipped.state, DropletState::Applied);
        let gone = droplet_row(&inventory, "gone");
        assert!(gone.catalog_unavailable);
        assert_eq!(gone.source, SourceKind::Catalog);
        let plain = droplet_row(&inventory, "plain");
        assert!(!plain.catalog_unavailable);
        assert_eq!(plain.source, SourceKind::System);
    }

    // The names whose catalogue and package copies differ show it, and the
    // key is in the JSON only for them.
    #[test]
    fn test_a_droplet_whose_copies_differ_says_so() {
        let mut found = discovery(vec![
            pci_droplet("cam", "7d19", ""),
            pci_droplet("mic", "7d20", ""),
        ]);
        found.catalog.differs.insert(name_of("cam"));
        let hardware = pci_hardware(&["7d19", "7d20"]);
        let inventory = run(&hardware, &no_scan(), &found, &facts(&[]), &State::new());
        assert!(droplet_row(&inventory, "cam").differs);
        assert!(!droplet_row(&inventory, "mic").differs);
        let json = serde_json::to_value(&inventory).unwrap();
        let keyed: Vec<bool> = json["droplets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row.get("differs").is_some())
            .collect();
        assert_eq!(keyed.iter().filter(|set| **set).count(), 1);
    }

    // With a layer that has nothing in it, the rows are the ones there were
    // before the catalogue: nothing withdrawn, nothing unavailable.
    #[test]
    fn test_an_empty_catalog_layer_marks_no_row() {
        let found = discovery(vec![pci_droplet("cam", "7d19", "")]);
        let state = state_with(vec![record("old", DropletStatus::Applied)]);
        let inventory = run(
            &pci_hardware(&["7d19"]),
            &no_scan(),
            &found,
            &facts(&[]),
            &state,
        );
        for row in &inventory.droplets {
            assert_eq!(row.withdrawn, None, "{}", row.name);
            assert!(!row.catalog_unavailable, "{}", row.name);
            assert!(!row.differs, "{}", row.name);
        }
        assert!(inventory.catalog.is_none());
    }

    fn bare_read(state: IndexState) -> CatalogRead {
        CatalogRead {
            state,
            reason: None,
            detail: None,
            signed: None,
            pointer: None,
            withdrawn: Vec::new(),
        }
    }

    fn unreachable_at(stamp: &str) -> CatalogStatus {
        CatalogStatus {
            schema: 1,
            last_check: stamp.to_string(),
            outcome: Outcome::Unreachable,
            reason: None,
            anchor: None,
            serial: None,
        }
    }

    // A machine that never admitted a catalogue and never looked for one
    // has no block. One that looked, and found nothing, has one that says
    // when and how it came out, with the configuration.
    #[test]
    fn test_the_catalog_block_is_there_only_when_there_is_something_to_say() {
        let config = CatalogConfig::default();
        let absent = bare_read(IndexState::Absent);
        assert_eq!(catalog_block(&absent, None, &config), None);

        let status = unreachable_at("2026-12-07T11:00:00Z");
        let block = catalog_block(&absent, Some(&status), &config).unwrap();
        assert_eq!(block.state, CatalogState::Absent);
        assert_eq!(block.signer, None);
        assert_eq!(block.serial, None);
        assert_eq!(block.known, None);
        assert_eq!(block.source, config.source.as_str());
        assert!(block.auto);
        assert_eq!(block.last_check.at.as_deref(), Some("2026-12-07T11:00:00Z"));
        assert_eq!(block.last_check.result, CheckResult::Unreachable);
    }

    // A verified index fills the block: the signer and the series of the
    // pointer, the dates and the count of the index, and `never_checked`
    // while no admission has written a status. An index that does not verify
    // keeps the signer and the series, gives the reason in snake_case, and
    // no date.
    #[test]
    fn test_the_catalog_block_of_a_held_index() {
        let bench = Bench::new("inventory-catalog-");
        admitted(&bench, 3, 0, &[]);
        let config = CatalogConfig::default();
        let read = |runner: &FakeGpgv| {
            read_catalog(&bench.store, runner, &anchors(0), UnixTime(T0 + 120), None)
        };

        let held = read(&FakeGpgv::official());
        let verified = catalog_block(&held, None, &config).unwrap();
        assert_eq!(verified.state, CatalogState::Verified);
        assert_eq!(verified.reason, None);
        assert_eq!(verified.signer.as_deref(), Some("hyprnux"));
        assert_eq!(verified.serial, Some(u64::try_from(T0).unwrap()));
        assert_eq!(verified.known, Some(1));
        assert!(verified.issued.as_deref().unwrap().ends_with('Z'));
        assert!(verified.expires.as_deref().unwrap().ends_with('Z'));
        assert_eq!(verified.last_check.at, None);
        assert_eq!(verified.last_check.result, CheckResult::NeverChecked);

        let turned_down = read(&FakeGpgv::refusing());
        let refused = catalog_block(&turned_down, None, &config).unwrap();
        assert_eq!(refused.state, CatalogState::Invalid);
        assert_eq!(refused.reason.as_deref(), Some("signature"));
        assert_eq!(refused.signer.as_deref(), Some("hyprnux"));
        assert_eq!(refused.serial, verified.serial);
        assert_eq!(refused.issued, None);
        assert_eq!(refused.expires, None);
        assert_eq!(refused.known, None);

        let late = read_catalog(
            &bench.store,
            &FakeGpgv::official(),
            &anchors(0),
            UnixTime(T0 + 50 * DAY_SECONDS),
            None,
        );
        let stale = catalog_block(&late, None, &config).unwrap();
        assert_eq!(stale.state, CatalogState::Stale);
        assert_eq!(stale.reason, None);
        assert_eq!(stale.known, Some(1));
    }
}

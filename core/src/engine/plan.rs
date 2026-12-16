//! The plan of an install: one pure function, shared by `install --dry-run`
//! and the real `install`. The dry run prints it;
//! the real install applies its steps, in its order, and nothing else.
//!
//! It reads nothing itself: discovery, hardware, system facts, state and
//! edition are given, and so is what pacman says about pending system
//! updates, as a value ([`plan_with_updates`]): the plan still starts no
//! process. A non-system droplet is listed excluded, never a
//! step; a droplet whose checks do not pass is excluded or
//! blocked, never a step. With updates pending, a droplet whose install
//! would run `pacman -S` is set aside alone, blocked with
//! [`BlockReason::SystemUpdateNeeded`], and the others go on.
//!
//! A record laid down from the catalogue is only ever moved by the catalogue:
//! when the copy in force is not a catalogue copy, the droplet has no step
//! and is listed in [`Plan::catalog_unavailable`], and a catalogue copy that
//! is not the one the record came from repairs nothing. A catalogue copy
//! older than the record does not take it down either: a step down needs a
//! withdrawal in force that names the version applied, never just an index
//! that no longer lists it. A withdrawn droplet never reaches the plan, so it
//! is never installed, upgraded or removed by it.

use std::cmp::Ordering;
use std::collections::HashSet;

use crate::catalog::store::Origin;
use crate::core::compat::{repair_packages, runs_pacman_install};
use crate::core::discovery::{CatalogLayer, DiscoveredDroplet, Discovery, DropletSource};
use crate::core::droplet::Droplet;
use crate::core::edition::Edition;
use crate::core::hardware::Hardware;
use crate::core::resolver::{self, ExclusionReason, ResolutionResult};
use crate::core::system::{self, BlockReason, SystemFacts, SystemUpdates};
use crate::core::types::DropletName;
use crate::engine::state::{AppliedDroplet, DropletStatus, RecordOrigin, State};
use crate::error::DropletError;

/// One patch `install` applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchStep {
    pub target: String,
    pub mode: String,
    /// Patch file, relative to the droplet folder.
    pub file: String,
}

/// One `files:` entry `install` creates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStep {
    pub target: String,
    /// Four octal digits.
    pub mode: String,
    /// Source file, relative to the droplet folder.
    pub source: String,
}

/// What `install` does with one droplet. The state decides:
/// nothing recorded is an install; a record that is not whole is a repair;
/// a whole record of another version than the copy shipped is an upgrade or
/// a downgrade, whichever way the versions go (the shipped copy is the one
/// that counts; for a record laid down from the catalogue, the plan lets a
/// copy lower than the record through only when a withdrawal names the
/// version applied, see [`Plan::catalog_unavailable`]). A whole record of the
/// same version has no step, unless its DKMS module is not built for a
/// bootable kernel of its series and one of its `*-dkms` packages is
/// installed: that is a repair which installs those packages again and
/// touches nothing else (no patch, file or record).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropletAction {
    Install,
    Upgrade,
    Downgrade,
    Repair,
}

impl DropletAction {
    /// The word the plan prints: `install`, `upgrade`, `downgrade`, `repair`.
    pub fn as_str(self) -> &'static str {
        match self {
            DropletAction::Install => "install",
            DropletAction::Upgrade => "upgrade",
            DropletAction::Downgrade => "downgrade",
            DropletAction::Repair => "repair",
        }
    }

    /// The action for a droplet of `shipped` version given the state's
    /// record of it, with the version recorded (`None` for an install).
    /// `None`: nothing to do, the record is whole and at that version.
    pub fn for_record(
        recorded: Option<&AppliedDroplet>,
        shipped: u32,
    ) -> Option<(DropletAction, Option<u32>)> {
        let Some(record) = recorded else {
            return Some((DropletAction::Install, None));
        };
        let action = if record.status == DropletStatus::Partial {
            DropletAction::Repair
        } else if record.version < shipped {
            DropletAction::Upgrade
        } else if record.version > shipped {
            DropletAction::Downgrade
        } else {
            return None;
        };
        Some((action, Some(record.version)))
    }
}

/// What `install` does with one droplet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropletStep {
    pub name: String,
    pub version: u32,
    /// Install, upgrade, downgrade or repair.
    pub action: DropletAction,
    /// The version the state records, for everything but an install.
    pub from_version: Option<u32>,
    /// `system`, `local` (`--droplets-dir`) or `catalog`.
    pub source: String,
    /// `packages.install` not installed yet, in droplet order.
    pub packages_to_add: Vec<String>,
    /// `packages.install` already installed: never added again.
    pub packages_present: Vec<String>,
    /// Sorted by target.
    pub patches: Vec<PatchStep>,
    /// In droplet order.
    pub files: Vec<FileStep>,
    /// Bootable kernels the module checks ran on (empty without checks).
    pub checked_kernels: Vec<String>,
}

/// The whole plan.
#[derive(Debug, Clone)]
pub struct Plan {
    pub result: ResolutionResult,
    pub droplets: Vec<Droplet>,
    /// Droplets `install` applies, in order.
    pub steps: Vec<DropletStep>,
    /// Selected droplets whose record in the state is whole and of the
    /// shipped version, with their DKMS modules built, or not built but not
    /// repairable here: `install` skips them.
    pub already_applied: Vec<String>,
    /// False when the pacman database could not be read: every package is
    /// then listed as to add, and the real install refuses every droplet
    /// with packages.
    pub packages_known: bool,
    /// Droplets recorded as laid down from the catalogue whose copy in force
    /// is not a catalogue copy, or not the one the record came from, or is a
    /// catalogue copy older than the record that no withdrawal in force
    /// explains: they have no step, whatever the copy in force would call
    /// for, and are never removed. Empty without a catalogue.
    pub catalog_unavailable: Vec<String>,
}

/// What a record laid down from the catalogue lets the plan do about a
/// droplet, given the copy in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// Whatever the record and the copy call for.
    Open,
    /// Only a repair: the index is stale, so the catalogue copy is there to
    /// mend what is applied and to do nothing else.
    RepairOnly,
    /// No step: the catalogue does not serve what the record came from.
    Closed,
}

/// The gate for the droplet `found`, the copy in force, given its `recorded`
/// state.
///
/// A record laid down from the catalogue is held to the catalogue: a copy of
/// any other source gets no step from it (no downgrade, no repair, no
/// upgrade). A partial one is repaired only from the catalogue copy of the
/// same version and of the same manifest it pins; with no pin, only under a
/// verified index (not a stale one) at an equal version. A whole one is moved
/// up by a newer catalogue copy, and by none that is older: an index that
/// stopped listing the version applied does not take the machine down (see
/// [`moves_whole`]). A record of another origin is moved by any copy, as
/// always, and a stale index lets the catalogue copy repair and nothing else.
fn catalog_gate(
    recorded: Option<&AppliedDroplet>,
    found: &DiscoveredDroplet,
    layer: &CatalogLayer,
) -> Gate {
    let from_catalog = recorded.filter(|r| r.origin() == RecordOrigin::Catalog);
    if found.source != DropletSource::Catalog {
        return if from_catalog.is_some() {
            Gate::Closed
        } else {
            Gate::Open
        };
    }
    let repair_only = layer.repair_only.contains(&found.droplet.name);
    if let Some(record) = from_catalog {
        let held = match record.status {
            DropletStatus::Partial => mends_partial(record, found, repair_only),
            DropletStatus::Applied => moves_whole(record, found, layer),
        };
        if !held {
            return Gate::Closed;
        }
    }
    if repair_only {
        Gate::RepairOnly
    } else {
        Gate::Open
    }
}

/// Whether the copy `found` is the one `record` pins: the same manifest. A
/// record that pins none, which an older engine wrote, is matched by
/// `unpinned`.
fn is_pinned_copy(record: &AppliedDroplet, found: &DiscoveredDroplet, unpinned: bool) -> bool {
    match record.source_sha256.as_deref() {
        Some(pin) => found.source_sha256() == Some(pin),
        None => unpinned,
    }
}

/// Whether the catalogue copy `found` may repair the partial `record`: it is
/// the same copy (the manifest the record pins, or with no pin a verified
/// index, not a stale one) and the same version.
fn mends_partial(record: &AppliedDroplet, found: &DiscoveredDroplet, repair_only: bool) -> bool {
    is_pinned_copy(record, found, !repair_only) && record.version == found.droplet.version.as_u32()
}

/// Whether the catalogue copy `found` may move the whole `record` that was
/// laid down from the catalogue. A newer copy may, which is an upgrade. A copy
/// of the same version may only as the copy the record pins, so that nothing
/// is repaired from a manifest the record does not come from. An older copy
/// may not: the catalogue not offering the version applied any more says
/// nothing against it, and a step down comes only from a withdrawal in force
/// that names that version, never from the index alone.
fn moves_whole(record: &AppliedDroplet, found: &DiscoveredDroplet, layer: &CatalogLayer) -> bool {
    match found.droplet.version.as_u32().cmp(&record.version) {
        Ordering::Greater => true,
        Ordering::Equal => is_pinned_copy(record, found, true),
        Ordering::Less => applied_is_withdrawn(record, layer),
    }
}

/// Whether a withdrawal in force holds back the version `record` applied. The
/// record came from the catalogue, so a withdrawal of the signer of the
/// series the store holds reaches it, like the official ones do.
fn applied_is_withdrawn(record: &AppliedDroplet, layer: &CatalogLayer) -> bool {
    let origin = match &layer.signer {
        Some(signer) => Origin::Catalog(signer.clone()),
        None => Origin::Package,
    };
    layer
        .withdrawn
        .iter()
        .any(|held| held.applies_to(&record.name, record.version, &origin))
}

/// Whether the plan gives the droplet `found`, the copy in force, no step
/// because `recorded` was laid down from the catalogue and the catalogue does
/// not serve that copy now. The inventory says the same thing as the plan.
pub(crate) fn is_catalog_unavailable(
    recorded: &AppliedDroplet,
    found: &DiscoveredDroplet,
    layer: &CatalogLayer,
) -> bool {
    catalog_gate(Some(recorded), found, layer) == Gate::Closed
}

/// Builds the plan from what was read, with no answer about pending system
/// updates (`SystemUpdates::Unknown`): nothing is set aside for them. The
/// real install and its dry run give the answer through
/// [`plan_with_updates`]. Reads nothing itself.
pub fn plan(
    discovery: &Discovery,
    hardware: &Hardware,
    system: &SystemFacts,
    state: &State,
    edition: Edition,
) -> Result<Plan, DropletError> {
    plan_with_updates(
        discovery,
        hardware,
        system,
        state,
        edition,
        SystemUpdates::Unknown,
    )
}

/// Builds the plan from what was read and from `updates`, what pacman said
/// about pending system updates. With `Pending`, each droplet that has a
/// step whose install would run `pacman -S` (a package to add, or a DKMS
/// package to install again for a module not built) is set aside alone:
/// it has no step and is blocked with [`BlockReason::SystemUpdateNeeded`].
/// This is done after the resolution, so that a droplet that requires it
/// is not refused with it: one that has no package to add keeps its step.
/// A removal and an undo are not part of a plan. With any other answer the
/// plan is the one [`plan`] makes. Reads nothing itself.
pub fn plan_with_updates(
    discovery: &Discovery,
    hardware: &Hardware,
    system: &SystemFacts,
    state: &State,
    edition: Edition,
    updates: SystemUpdates,
) -> Result<Plan, DropletError> {
    // A non-system droplet is listed excluded, never a step.
    let mut result = resolver::resolve_discovered(discovery, hardware, Some(system), edition)?;
    // The droplets as resolved: the copy of the package stands where the
    // catalogue copy was not kept.
    let droplets = result
        .copies_in_force(discovery)
        .map(|d| d.droplet.clone())
        .collect();

    let mut steps = Vec::new();
    let mut already_applied = Vec::new();
    let mut catalog_unavailable = Vec::new();
    let mut aside: Vec<DropletName> = Vec::new();
    for name in &result.to_apply {
        let found = result.copy_in_force(discovery, name).ok_or_else(|| {
            DropletError::InstallRefused(format!("droplet '{name}' resolved but not discovered"))
        })?;
        // A droplet in the state is looked at again, by its status
        // and its version; only a whole record of the shipped version is
        // left alone, and not even that when its DKMS module is not built and
        // the droplet has an installed `-dkms` package: that is a repair by
        // reinstall alone. Any other compatibility code (a series no kernel
        // has, say) is no step: the machine cannot repair it.
        let recorded = state.get_droplet(name);
        let gate = catalog_gate(recorded, found, &discovery.catalog);
        if gate == Gate::Closed {
            catalog_unavailable.push(name.to_string());
            continue;
        }
        let shipped = found.droplet.version.as_u32();
        let (planned, reinstall) = match DropletAction::for_record(recorded, shipped) {
            Some(planned) => (Some(planned), None),
            None => match recorded.zip(repair_packages(&found.droplet, system)) {
                Some((record, again)) => (
                    Some((DropletAction::Repair, Some(record.version))),
                    Some(again),
                ),
                None => (None, None),
            },
        };
        let Some((action, from_version)) = planned else {
            already_applied.push(name.to_string());
            continue;
        };
        if gate == Gate::RepairOnly && action != DropletAction::Repair {
            continue;
        }
        if updates == SystemUpdates::Pending && runs_pacman_install(&found.droplet, system) {
            aside.push(name.clone());
            continue;
        }
        let mut built = step(found, system, action, from_version)?;
        if let Some(again) = reinstall {
            // Only the DKMS packages are installed again: no patch, file or
            // package added, and the step shows exactly that.
            built.patches.clear();
            built.files.clear();
            built.packages_to_add.clear();
            built.packages_present = names(&again);
        }
        steps.push(built);
    }
    resolver::block_alone(&mut result, &aside, BlockReason::SystemUpdateNeeded);

    Ok(Plan {
        result,
        droplets,
        steps,
        already_applied,
        packages_known: system.packages.is_ok(),
        catalog_unavailable,
    })
}

/// `install --only <name>`: `plan` narrowed to the step of
/// `name`, so that a caller applying droplets one by one (the first-boot
/// script) lets one droplet's failure block only the droplets that require
/// it, whatever its action: an install, an upgrade, a downgrade or a repair.
/// Refused, before anything is written, when `name` has no step
/// in this plan or when a droplet it requires is not applied whole: a
/// requirement recorded `partial` (a cut or failed install that left
/// something) does not count until it is repaired.
pub fn only(
    mut plan: Plan,
    name: &DropletName,
    state: &State,
    edition: Edition,
) -> Result<Plan, DropletError> {
    let Some(at) = plan.steps.iter().position(|s| s.name == name.as_str()) else {
        return Err(no_step_error(&plan, name, state, edition));
    };
    let droplet = plan
        .droplets
        .iter()
        .find(|d| &d.name == name)
        .ok_or_else(|| {
            DropletError::InstallRefused(format!("droplet '{name}' planned but not discovered"))
        })?;
    let missing = missing_requirements(droplet, state);
    if !missing.is_empty() {
        return Err(DropletError::InstallRefused(format!(
            "droplet '{name}' requires {}, not applied yet",
            missing.join(", ")
        )));
    }
    plan.steps = vec![plan.steps.swap_remove(at)];
    Ok(plan)
}

/// `install --upgrade-only`: `plan` narrowed to the upgrades of the droplets
/// the state holds applied whole, so that a machine that is past its first
/// boot gets the newer versions this system ships of what it already runs,
/// and nothing else. It never keeps an install (a droplet the state does not
/// record, which includes one the user disabled, since a disable removes its
/// record), a downgrade, or a repair (a record `partial` is for the user or
/// the first-boot run to mend). An upgrade whose droplet requires one that
/// is not applied whole is left out too: it could not be laid down. The plan's
/// order is kept, and nothing is refused: no upgrade left is an empty plan.
pub fn upgrades_only(mut plan: Plan, state: &State) -> Plan {
    let droplets = &plan.droplets;
    plan.steps.retain(|step| {
        let recorded_whole = state
            .applied_droplets
            .iter()
            .any(|d| d.name.as_str() == step.name && d.status == DropletStatus::Applied);
        let requirements_met = droplets
            .iter()
            .find(|d| d.name.as_str() == step.name)
            .is_some_and(|d| missing_requirements(d, state).is_empty());
        step.action == DropletAction::Upgrade && recorded_whole && requirements_met
    });
    plan
}

/// `install --only <name> --with-requirements`: `plan` narrowed to the step
/// of `name` and the steps of every droplet it requires, directly or through
/// another, that the state does not hold applied whole, in the plan's order.
/// A caller that applies one droplet and what it needs (the Settings app
/// through `op install`) cannot guess the order of the requirements, so the
/// plan gives it; the whole run is one install command, which `undo` then
/// reverts as one.
///
/// A requirement recorded `partial` is kept: its step is a repair, and the
/// droplet that requires it goes after it. A requirement applied whole is
/// left out, whatever the shipped version. Refused, before anything is
/// written, like [`only`], when `name` has no step while it is not applied
/// whole or while it was set aside for pending system updates (a repair or an
/// upgrade of a recorded droplet included), or when a requirement that is
/// not applied whole has no step (it does not match this machine, or it is
/// not found): the run could not make `name` work.
///
/// When `name` has no step because it is applied whole, the plan keeps only
/// the steps of its requirements that are not: a partial requirement is
/// repaired. With none, there is nothing to do: the plan returned has no
/// step, which is no error.
pub fn only_with_requirements(
    mut run: Plan,
    name: &DropletName,
    state: &State,
    edition: Edition,
) -> Result<Plan, DropletError> {
    // The requirements the state does not hold whole, found by walking every
    // requirement, in the order they are met. A droplet the plan does not
    // know has no requirements to follow here: it is refused below when it
    // is not applied whole.
    let mut reached: Vec<DropletName> = Vec::new();
    let mut seen: HashSet<DropletName> = HashSet::from([name.clone()]);
    let mut to_walk = vec![name.clone()];
    while let Some(current) = to_walk.pop() {
        let Some(droplet) = run.droplets.iter().find(|d| d.name == current) else {
            continue;
        };
        for requirement in &droplet.requires {
            if seen.insert(requirement.clone()) {
                to_walk.push(requirement.clone());
                if unmet_requirement(requirement, state).is_some() {
                    reached.push(requirement.clone());
                }
            }
        }
    }

    let has_step = |plan: &Plan, n: &str| plan.steps.iter().any(|s| s.name == n);
    if !has_step(&run, name.as_str()) {
        // Applied whole, `name` needs nothing more; what is left is the
        // repair of its requirements, if any is recorded `partial`. A droplet
        // set aside for pending updates is refused whatever its record: a
        // repair or an upgrade that was set aside must not end as if done.
        if unmet_requirement(name, state).is_some() || is_set_aside(&run, name) {
            return Err(no_step_error(&run, name, state, edition));
        }
    } else if !run.droplets.iter().any(|d| &d.name == name) {
        return Err(DropletError::InstallRefused(format!(
            "droplet '{name}' planned but not discovered"
        )));
    }
    if let Some(lost) = reached.iter().find(|r| !has_step(&run, r.as_str())) {
        return Err(no_step_error(&run, lost, state, edition));
    }
    run.steps
        .retain(|s| s.name == name.as_str() || reached.iter().any(|r| r.as_str() == s.name));
    Ok(run)
}

/// True when `plan` sets `name` aside alone for pending system updates.
fn is_set_aside(plan: &Plan, name: &DropletName) -> bool {
    plan.result.blocked.iter().any(|b| {
        &b.name == name && matches!(b.reasons.as_slice(), [BlockReason::SystemUpdateNeeded])
    })
}

/// The refusal for a droplet that has no step in `plan`, with the reason.
fn no_step_error(plan: &Plan, name: &DropletName, state: &State, edition: Edition) -> DropletError {
    DropletError::InstallRefused(format!(
        "droplet '{name}' is not to apply on this machine: {}",
        why_no_step(plan, name.as_str(), state, edition)
    ))
}

/// What `droplet` requires and the state does not hold applied whole, one
/// text for each: a requirement recorded `partial` does not count. Empty
/// when every requirement is applied.
pub(crate) fn missing_requirements(droplet: &Droplet, state: &State) -> Vec<String> {
    droplet
        .requires
        .iter()
        .filter_map(|r| unmet_requirement(r, state))
        .collect()
}

/// The text of `requirement` when the state does not hold it applied whole
/// (its name alone when it is not recorded, with the way out when it is
/// recorded `partial`), `None` when it counts.
pub(crate) fn unmet_requirement(requirement: &DropletName, state: &State) -> Option<String> {
    match state.get_droplet(requirement) {
        None => Some(requirement.to_string()),
        Some(d) if d.status != DropletStatus::Applied => Some(format!(
            "{requirement} (recorded partial: repair it first with \
             `hyprnux-droplet install --only {requirement}`)"
        )),
        Some(_) => None,
    }
}

/// Why `name` has no step in `plan`, in a few words.
fn why_no_step(plan: &Plan, name: &str, state: &State, edition: Edition) -> String {
    if plan.already_applied.iter().any(|n| n == name) {
        // A partial record has a step (a repair): only a whole record of
        // the shipped version is filed here.
        let version = state
            .applied_droplets
            .iter()
            .find(|d| d.name.as_str() == name)
            .map_or(String::new(), |d| format!(" at version {}", d.version));
        return format!("it is already applied{version}");
    }
    if plan.catalog_unavailable.iter().any(|n| n == name) {
        return "it was applied from the catalogue, which does not serve that copy now: \
                nothing is changed"
            .to_string();
    }
    if let Some(b) = plan.result.blocked.iter().find(|b| b.name.as_str() == name) {
        if matches!(b.reasons.as_slice(), [BlockReason::SystemUpdateNeeded]) {
            return format!("it is set aside: {}", BlockReason::SystemUpdateNeeded);
        }
        return format!("it is blocked ({:?})", b.reasons);
    }
    if let Some(e) = plan
        .result
        .excluded
        .iter()
        .find(|e| e.name.as_str() == name)
    {
        return match e.reason {
            ExclusionReason::Withdrawn => {
                "it is withdrawn: it is never installed or upgraded".to_string()
            }
            ExclusionReason::RequiresWithdrawn => {
                "it requires a droplet that is withdrawn".to_string()
            }
            _ => format!("it is excluded ({:?})", e.reason),
        };
    }
    if plan
        .droplets
        .iter()
        .any(|d| d.name.as_str() == name && !d.matches_edition(edition))
    {
        return format!("its conditions.edition does not list the {edition} edition");
    }
    "it does not match this machine's hardware or is not found".to_string()
}

fn step(
    found: &DiscoveredDroplet,
    system: &SystemFacts,
    action: DropletAction,
    from_version: Option<u32>,
) -> Result<DropletStep, DropletError> {
    let droplet = &found.droplet;

    let install = names(&droplet.packages.install);
    let (packages_present, packages_to_add): (Vec<String>, Vec<String>) = match &system.packages {
        Ok(installed) => install
            .into_iter()
            .partition(|p| installed.contains(p.as_str())),
        Err(_) => (Vec::new(), install),
    };

    let mut patches = Vec::new();
    for (target, config) in &droplet.patches {
        let mode = match serde_json::to_value(config.mode)? {
            serde_json::Value::String(mode) => mode,
            other => other.to_string(),
        };
        patches.push(PatchStep {
            target: target.to_string(),
            mode,
            file: config.file.to_string(),
        });
    }
    patches.sort_by(|a, b| a.target.cmp(&b.target));

    let files = droplet
        .files
        .iter()
        .map(|f| FileStep {
            target: f.target.to_string(),
            mode: f.mode.to_string(),
            source: f.source.to_string(),
        })
        .collect();

    let checks_modules = droplet.kernel.as_ref().is_some_and(|k| !k.is_empty());
    let checked_kernels = if checks_modules || droplet.kernel_min().is_some() {
        system::eligible_kernels(droplet, system)
            .into_iter()
            .map(|k| k.release.clone())
            .collect()
    } else {
        Vec::new()
    };

    Ok(DropletStep {
        name: droplet.name.to_string(),
        version: droplet.version.as_u32(),
        action,
        from_version,
        source: found.source.label(),
        packages_to_add,
        packages_present,
        patches,
        files,
        checked_kernels,
    })
}

/// The text form of each item.
pub fn names<T: ToString>(items: &[T]) -> Vec<String> {
    items.iter().map(ToString::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::anchors::Signer;
    use crate::catalog::index::WithdrawalReason;
    use crate::catalog::store::Retained;
    use crate::core::discovery::{DropletSource, Trust};
    use crate::core::hardware::{CpuInfo, DmiInfo};
    use crate::core::payload::PayloadAccess;
    use crate::core::system::{BootKernel, ModuleIndex};
    use crate::core::types::{DropletName, KernelVersion};
    use std::collections::BTreeSet;
    use std::fs::File;
    use std::path::{Path, PathBuf};

    fn droplet(name: &str, requires: &str) -> Droplet {
        Droplet::from_yaml_str(
            &format!(
                "name: {name}\nversion: 1\ndescription: \"test\"\n\
                 selectors:\n  - type: pci\n    vendor: \"8086\"\n{requires}"
            ),
            Path::new("droplet.yaml"),
        )
        .unwrap()
    }

    fn bare_step(name: &str) -> DropletStep {
        DropletStep {
            name: name.to_string(),
            version: 1,
            action: DropletAction::Install,
            from_version: None,
            source: "system".to_string(),
            packages_to_add: Vec::new(),
            packages_present: Vec::new(),
            patches: Vec::new(),
            files: Vec::new(),
            checked_kernels: Vec::new(),
        }
    }

    /// The face/colour case: `colour`, then `face`, then `gaze` which
    /// requires `face`; `old` already applied.
    fn camera_plan() -> Plan {
        Plan {
            result: ResolutionResult {
                to_apply: Vec::new(),
                excluded: Vec::new(),
                blocked: Vec::new(),
                warnings: Vec::new(),
                fell_back: Vec::new(),
            },
            droplets: vec![
                droplet("colour", ""),
                droplet("face", ""),
                droplet("gaze", "requires: [face]\n"),
            ],
            steps: vec![bare_step("colour"), bare_step("face"), bare_step("gaze")],
            already_applied: vec!["old".to_string()],
            packages_known: true,
            catalog_unavailable: Vec::new(),
        }
    }

    fn applied(name: &str) -> AppliedDroplet {
        applied_at(name, 1)
    }

    fn applied_at(name: &str, version: u32) -> AppliedDroplet {
        AppliedDroplet {
            name: DropletName::new(name.to_string()).unwrap(),
            version,
            applied_at: chrono::Utc::now(),
            patches: Vec::new(),
            packages_added: Vec::new(),
            packages_listed: Vec::new(),
            repo: "system".to_string(),
            source_sha256: None,
            files: Vec::new(),
            dirs: Vec::new(),
            status: Default::default(),
            run: String::new(),
        }
    }

    fn steps(plan: &Plan) -> Vec<&str> {
        plan.steps.iter().map(|s| s.name.as_str()).collect()
    }

    fn dn(name: &str) -> DropletName {
        DropletName::new(name.to_string()).unwrap()
    }

    // `--only` keeps the one step asked for, whatever its place,
    // and the rest of the plan as it was.
    #[test]
    fn test_only_keeps_the_one_step() {
        for name in ["colour", "face"] {
            let narrowed =
                only(camera_plan(), &dn(name), &State::new(), Edition::Community).unwrap();
            assert_eq!(steps(&narrowed), vec![name]);
            assert_eq!(narrowed.droplets.len(), 3);
            assert_eq!(narrowed.already_applied, vec!["old".to_string()]);
        }
    }

    // A droplet whose requirement is not applied (it failed, or
    // was never tried) is refused and names it; once it is applied, it goes.
    #[test]
    fn test_only_refuses_until_requirements_are_applied() {
        let error = only(
            camera_plan(),
            &dn("gaze"),
            &State::new(),
            Edition::Community,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("'gaze' requires face"), "{error}");
        assert!(error.contains("nothing is installed"), "{error}");

        let mut state = State::new();
        state.add_droplet(applied("face"));
        let narrowed = only(camera_plan(), &dn("gaze"), &state, Edition::Community).unwrap();
        assert_eq!(steps(&narrowed), vec!["gaze"]);
    }

    // A requirement recorded `partial` (a cut install
    // the next run rolled back, or a failed install whose removal failed)
    // is not applied: its dependant is refused and the reason says so.
    #[test]
    fn test_only_refuses_a_partial_requirement() {
        let mut state = State::new();
        let mut face = applied("face");
        face.status = DropletStatus::Partial;
        state.add_droplet(face);
        let error = only(camera_plan(), &dn("gaze"), &state, Edition::Community)
            .unwrap_err()
            .to_string();
        assert!(error.contains("'gaze' requires face"), "{error}");
        assert!(error.contains("recorded partial"), "{error}");
        // The way out is a repair, named exactly.
        assert!(
            error.contains("`hyprnux-droplet install --only face`"),
            "{error}"
        );
        assert!(!error.contains("disable it"), "{error}");
    }

    // The action follows the record: nothing recorded installs, a
    // partial record repairs, another version upgrades or downgrades, and a
    // whole record of the shipped version is left alone.
    #[test]
    fn test_action_follows_the_record() {
        let whole = |version| applied_at("cam", version);
        let mut partial = applied_at("cam", 6);
        partial.status = DropletStatus::Partial;
        assert_eq!(
            DropletAction::for_record(None, 6),
            Some((DropletAction::Install, None))
        );
        assert_eq!(DropletAction::for_record(Some(&whole(6)), 6), None);
        assert_eq!(
            DropletAction::for_record(Some(&whole(2)), 6),
            Some((DropletAction::Upgrade, Some(2)))
        );
        assert_eq!(
            DropletAction::for_record(Some(&whole(6)), 2),
            Some((DropletAction::Downgrade, Some(6)))
        );
        // A partial record is a repair at the same version and at another.
        for shipped in [2, 6, 9] {
            assert_eq!(
                DropletAction::for_record(Some(&partial), shipped),
                Some((DropletAction::Repair, Some(6)))
            );
        }
        for (action, word) in [
            (DropletAction::Install, "install"),
            (DropletAction::Upgrade, "upgrade"),
            (DropletAction::Downgrade, "downgrade"),
            (DropletAction::Repair, "repair"),
        ] {
            assert_eq!(action.as_str(), word);
        }
    }

    // `--only` takes a step whatever its action, and a droplet
    // that is whole at its shipped version says so, with that version.
    #[test]
    fn test_only_accepts_upgrade_downgrade_and_repair() {
        for (action, from) in [
            (DropletAction::Upgrade, Some(2)),
            (DropletAction::Downgrade, Some(9)),
            (DropletAction::Repair, Some(1)),
        ] {
            let mut plan = camera_plan();
            plan.steps[0].action = action;
            plan.steps[0].from_version = from;
            let narrowed = only(plan, &dn("colour"), &State::new(), Edition::Community).unwrap();
            assert_eq!(steps(&narrowed), vec!["colour"]);
            assert_eq!(narrowed.steps[0].action, action);
            assert_eq!(narrowed.steps[0].from_version, from);
        }

        let mut state = State::new();
        state.add_droplet(applied_at("old", 4));
        let error = only(camera_plan(), &dn("old"), &state, Edition::Community)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("it is already applied at version 4"),
            "{error}"
        );
    }

    // A droplet with no step is refused with the reason: already
    // applied, or not matching this machine.
    #[test]
    fn test_only_refuses_a_droplet_with_no_step() {
        for (name, why) in [
            ("old", "already applied"),
            ("nvidia", "does not match this machine"),
        ] {
            let error = only(camera_plan(), &dn(name), &State::new(), Edition::Community)
                .unwrap_err()
                .to_string();
            assert!(error.contains(&format!("'{name}'")), "{error}");
            assert!(error.contains(why), "{error}");
        }
    }

    // A droplet the edition leaves out says the edition,
    // not the hardware.
    #[test]
    fn test_only_names_the_edition_when_it_is_the_reason() {
        let mut plan = camera_plan();
        plan.droplets
            .push(droplet("pro-only", "conditions:\n  edition: [pro]\n"));
        let error = only(plan, &dn("pro-only"), &State::new(), Edition::Community)
            .unwrap_err()
            .to_string();
        assert!(error.contains("conditions.edition"), "{error}");
        assert!(error.contains("community"), "{error}");
        assert!(!error.contains("hardware"), "{error}");
    }

    /// A plan of `droplets` whose steps are `step_names`, in that order.
    fn plan_of(droplets: Vec<Droplet>, step_names: &[&str]) -> Plan {
        let mut plan = camera_plan();
        plan.droplets = droplets;
        plan.steps = step_names.iter().map(|n| bare_step(n)).collect();
        plan.already_applied = Vec::new();
        plan
    }

    // A requirement applied whole is left out of the narrowed plan, whatever
    // else the plan holds.
    #[test]
    fn test_only_with_requirements_leaves_out_a_whole_requirement() {
        let mut state = State::new();
        state.add_droplet(applied("face"));
        let narrowed =
            only_with_requirements(camera_plan(), &dn("gaze"), &state, Edition::Community).unwrap();
        assert_eq!(steps(&narrowed), vec!["gaze"]);
        assert_eq!(narrowed.droplets.len(), 3);
        assert_eq!(narrowed.already_applied, vec!["old".to_string()]);
    }

    // A requirement recorded `partial` is kept, to be repaired before the
    // droplet that needs it.
    #[test]
    fn test_only_with_requirements_keeps_a_partial_requirement() {
        let mut state = State::new();
        let mut face = applied("face");
        face.status = DropletStatus::Partial;
        state.add_droplet(face);
        let mut plan = camera_plan();
        plan.steps[1].action = DropletAction::Repair;
        plan.steps[1].from_version = Some(1);
        let narrowed =
            only_with_requirements(plan, &dn("gaze"), &state, Edition::Community).unwrap();
        assert_eq!(steps(&narrowed), vec!["face", "gaze"]);
        assert_eq!(narrowed.steps[0].action, DropletAction::Repair);
    }

    // A requirement nothing records is in, and the droplets the asked one
    // does not need are out.
    #[test]
    fn test_only_with_requirements_adds_a_missing_requirement() {
        let narrowed = only_with_requirements(
            camera_plan(),
            &dn("gaze"),
            &State::new(),
            Edition::Community,
        )
        .unwrap();
        assert_eq!(steps(&narrowed), vec!["face", "gaze"]);

        // A droplet with no requirement is narrowed to itself.
        let narrowed = only_with_requirements(
            camera_plan(),
            &dn("colour"),
            &State::new(),
            Edition::Community,
        )
        .unwrap();
        assert_eq!(steps(&narrowed), vec!["colour"]);
    }

    // The plan's order is kept, requirements met through another droplet
    // included, and a whole one in the middle of the chain is left out.
    #[test]
    fn test_only_with_requirements_keeps_the_plan_order() {
        let droplets = || {
            vec![
                droplet("a", ""),
                droplet("x", ""),
                droplet("b", "requires: [a]\n"),
                droplet("c", "requires: [b]\n"),
            ]
        };
        let narrowed = only_with_requirements(
            plan_of(droplets(), &["a", "x", "b", "c"]),
            &dn("c"),
            &State::new(),
            Edition::Community,
        )
        .unwrap();
        assert_eq!(steps(&narrowed), vec!["a", "b", "c"]);

        let mut state = State::new();
        state.add_droplet(applied("b"));
        let narrowed = only_with_requirements(
            plan_of(droplets(), &["a", "x", "b", "c"]),
            &dn("c"),
            &state,
            Edition::Community,
        )
        .unwrap();
        assert_eq!(steps(&narrowed), vec!["a", "c"]);
    }

    // A name with no step is refused with the reason, as `only` does, and so
    // is a requirement that is neither applied whole nor in the plan.
    #[test]
    fn test_only_with_requirements_refuses_what_it_cannot_apply() {
        let error = only_with_requirements(
            camera_plan(),
            &dn("nvidia"),
            &State::new(),
            Edition::Community,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("'nvidia'"), "{error}");
        assert!(error.contains("does not match this machine"), "{error}");

        // `old` is filed as applied by the plan, but the state does not
        // hold it, so there is nothing safe to do with it.
        let error =
            only_with_requirements(camera_plan(), &dn("old"), &State::new(), Edition::Community)
                .unwrap_err()
                .to_string();
        assert!(error.contains("'old'"), "{error}");

        let plan = plan_of(vec![droplet("gaze", "requires: [ghost]\n")], &["gaze"]);
        let error = only_with_requirements(plan, &dn("gaze"), &State::new(), Edition::Community)
            .unwrap_err()
            .to_string();
        assert!(error.contains("'ghost'"), "{error}");
        assert!(error.contains("does not match this machine"), "{error}");
    }

    // Everything applied whole is nothing to do: an empty plan, no error.
    // A requirement that is not whole, with no step, still refuses.
    #[test]
    fn test_only_with_requirements_gives_an_empty_plan_when_all_is_applied() {
        let droplets = || vec![droplet("face", ""), droplet("gaze", "requires: [face]\n")];
        let mut state = State::new();
        state.add_droplet(applied("face"));
        state.add_droplet(applied("gaze"));
        let mut plan = plan_of(droplets(), &[]);
        plan.already_applied = vec!["face".to_string(), "gaze".to_string()];
        let narrowed =
            only_with_requirements(plan, &dn("gaze"), &state, Edition::Community).unwrap();
        assert!(narrowed.steps.is_empty());
        assert_eq!(narrowed.droplets.len(), 2);

        let mut state = State::new();
        state.add_droplet(applied("gaze"));
        let mut face = applied("face");
        face.status = DropletStatus::Partial;
        state.add_droplet(face);
        let mut plan = plan_of(droplets(), &[]);
        plan.already_applied = vec!["gaze".to_string()];
        let error = only_with_requirements(plan, &dn("gaze"), &state, Edition::Community)
            .unwrap_err()
            .to_string();
        assert!(error.contains("'face'"), "{error}");

        // The same partial requirement with its repair planned: `gaze`, whole,
        // has no step, and the run is the repair of `face` alone.
        let mut plan = plan_of(droplets(), &["face"]);
        plan.already_applied = vec!["gaze".to_string()];
        plan.steps[0].action = DropletAction::Repair;
        let narrowed =
            only_with_requirements(plan, &dn("gaze"), &state, Edition::Community).unwrap();
        assert_eq!(steps(&narrowed), vec!["face"]);
    }

    /// Makes the step of `name` an `action` from version 1, the version
    /// `applied` records.
    fn set_action(plan: &mut Plan, name: &str, action: DropletAction) {
        let step = plan.steps.iter_mut().find(|s| s.name == name).unwrap();
        step.action = action;
        step.from_version = Some(1);
    }

    // The upgrade of a droplet applied whole is kept, and what the plan holds
    // besides the steps is left as it was.
    #[test]
    fn test_upgrades_only_keeps_the_upgrade_of_an_applied_droplet() {
        let mut state = State::new();
        state.add_droplet(applied("colour"));
        let mut plan = camera_plan();
        set_action(&mut plan, "colour", DropletAction::Upgrade);
        let narrowed = upgrades_only(plan, &state);
        assert_eq!(steps(&narrowed), vec!["colour"]);
        assert_eq!(narrowed.steps[0].action, DropletAction::Upgrade);
        assert_eq!(narrowed.droplets.len(), 3);
        assert_eq!(narrowed.already_applied, vec!["old".to_string()]);
    }

    // An install, a downgrade and a repair are never kept, even for a droplet
    // the state holds whole.
    #[test]
    fn test_upgrades_only_drops_install_downgrade_and_repair() {
        let mut state = State::new();
        for name in ["colour", "face", "gaze"] {
            state.add_droplet(applied(name));
        }
        let mut plan = camera_plan();
        set_action(&mut plan, "colour", DropletAction::Downgrade);
        set_action(&mut plan, "face", DropletAction::Repair);
        assert_eq!(plan.steps[2].action, DropletAction::Install);
        let narrowed = upgrades_only(plan, &state);
        assert!(narrowed.steps.is_empty(), "{:?}", steps(&narrowed));
    }

    // A droplet the state does not record (never applied, or disabled: a
    // disable removes the record) gets no step, whatever its action.
    #[test]
    fn test_upgrades_only_drops_a_droplet_the_state_does_not_record() {
        let mut plan = camera_plan();
        set_action(&mut plan, "colour", DropletAction::Upgrade);
        assert_eq!(steps(&plan), vec!["colour", "face", "gaze"]);
        let narrowed = upgrades_only(plan, &State::new());
        assert!(narrowed.steps.is_empty(), "{:?}", steps(&narrowed));
    }

    // A record that is not whole is a repair for another command, never an
    // upgrade, even if a step of that action were planned for it.
    #[test]
    fn test_upgrades_only_drops_a_partial_record() {
        let mut state = State::new();
        let mut colour = applied("colour");
        colour.status = DropletStatus::Partial;
        state.add_droplet(colour);
        for action in [DropletAction::Upgrade, DropletAction::Repair] {
            let mut plan = camera_plan();
            set_action(&mut plan, "colour", action);
            let narrowed = upgrades_only(plan, &state);
            assert!(narrowed.steps.is_empty(), "{action:?}");
        }
    }

    // An upgrade whose droplet requires one that is not applied whole is left
    // out: not recorded, or recorded partial. Applied whole, it is kept, and
    // so is the upgrade of the requirement itself, in the plan's order.
    #[test]
    fn test_upgrades_only_needs_every_requirement_applied() {
        let upgrade_both = || {
            let mut plan = camera_plan();
            set_action(&mut plan, "face", DropletAction::Upgrade);
            set_action(&mut plan, "gaze", DropletAction::Upgrade);
            plan
        };

        let mut state = State::new();
        state.add_droplet(applied("gaze"));
        let narrowed = upgrades_only(upgrade_both(), &state);
        assert!(narrowed.steps.is_empty(), "{:?}", steps(&narrowed));

        let mut face = applied("face");
        face.status = DropletStatus::Partial;
        state.add_droplet(face);
        let narrowed = upgrades_only(upgrade_both(), &state);
        assert!(narrowed.steps.is_empty(), "{:?}", steps(&narrowed));

        let mut state = State::new();
        state.add_droplet(applied("face"));
        state.add_droplet(applied("gaze"));
        let narrowed = upgrades_only(upgrade_both(), &state);
        assert_eq!(steps(&narrowed), vec!["face", "gaze"]);
    }

    // A step of a droplet the plan does not hold cannot be checked for its
    // requirements, so it is left out.
    #[test]
    fn test_upgrades_only_drops_a_step_without_its_droplet() {
        let mut state = State::new();
        state.add_droplet(applied("colour"));
        let mut plan = camera_plan();
        set_action(&mut plan, "colour", DropletAction::Upgrade);
        plan.droplets.retain(|d| d.name.as_str() != "colour");
        let narrowed = upgrades_only(plan, &state);
        assert!(narrowed.steps.is_empty(), "{:?}", steps(&narrowed));
    }

    /// What a DKMS module of `hm1092` looks like in a kernel's index.
    const BUILT_DEP: &str = "updates/dkms/hm1092.ko.zst:\n";

    /// A droplet that matches every machine and asks for `hm1092` built by
    /// its DKMS package, for series 7.3.
    fn dkms_droplet() -> Droplet {
        Droplet::from_yaml_str(
            "name: cam\nversion: 1\ndescription: \"test\"\n\
             selectors:\n  - type: pci\n    vendor: \"ffff\"\n    not: true\n\
             packages:\n  install: [t-camera-dkms]\n\
             kernel:\n  dkms_built:\n    series: \"7.3\"\n    modules: [hm1092]\n",
            Path::new("droplet.yaml"),
        )
        .unwrap()
    }

    fn found(droplet: Droplet) -> Discovery {
        Discovery {
            droplets: vec![DiscoveredDroplet {
                droplet,
                path: PathBuf::from("droplet.yaml"),
                source: DropletSource::System,
                access: None,
            }],
            issues: Vec::new(),
            ..Default::default()
        }
    }

    fn no_hardware() -> Hardware {
        Hardware {
            pci_devices: Vec::new(),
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

    /// One bootable kernel with `dep` as its `modules.dep`.
    fn kernel_facts(release: &str, dep: &str) -> SystemFacts {
        SystemFacts {
            kernels: Ok(vec![BootKernel {
                release: release.to_string(),
                version: KernelVersion::from_release(release),
                modules: Ok(ModuleIndex::parse(release, dep, "")),
            }]),
            packages: Ok(BTreeSet::from(["t-camera-dkms".to_string()])),
            notes: Vec::new(),
        }
    }

    /// The plan for `dkms_droplet` the state records applied whole at the
    /// shipped version, on a machine with `system`.
    fn plan_for_applied(system: &SystemFacts) -> Plan {
        plan_for(dkms_droplet(), system)
    }

    /// The plan for `droplet`, `cam`, the state records applied whole at
    /// the shipped version, on a machine with `system`.
    fn plan_for(droplet: Droplet, system: &SystemFacts) -> Plan {
        let mut state = State::new();
        state.add_droplet(applied("cam"));
        plan(
            &found(droplet),
            &no_hardware(),
            system,
            &state,
            Edition::Community,
        )
        .unwrap()
    }

    /// The patch and the file a whole droplet lays down.
    const PAYLOADS: &str = "patches:\n  /etc/hyprnux/hyprland.d/40-droplet-cam.lua:\n    \
                            mode: append\n    file: patches/p.lua\n\
                            files:\n  - source: files/x.yaml\n    \
                            target: /etc/libcamera/ipa/simple/x.yaml\n";

    /// A droplet with a patch, a file and `packages` as its install list,
    /// which asks `hm1092` built for series 7.3.
    fn stacked_droplet(packages: &str) -> Droplet {
        Droplet::from_yaml_str(
            &format!(
                "name: cam\nversion: 1\ndescription: \"test\"\n\
                 selectors:\n  - type: pci\n    vendor: \"ffff\"\n    not: true\n\
                 {PAYLOADS}packages:\n  install: [{packages}]\n\
                 kernel:\n  dkms_built:\n    series: \"7.3\"\n    modules: [hm1092]\n"
            ),
            Path::new("droplet.yaml"),
        )
        .unwrap()
    }

    /// `kernel_facts` with `names` as the installed packages.
    fn facts_with(release: &str, dep: &str, names: &[&str]) -> SystemFacts {
        let mut facts = kernel_facts(release, dep);
        facts.packages = Ok(names.iter().map(|n| n.to_string()).collect());
        facts
    }

    // An applied droplet whose module is not built for a kernel of its
    // series is a repair from its recorded version, not "already applied".
    #[test]
    fn test_plan_repairs_an_applied_droplet_whose_module_is_not_built() {
        let planned = plan_for_applied(&kernel_facts("7.3.6-arch1-2", ""));
        assert!(planned.already_applied.is_empty());
        assert_eq!(planned.steps.len(), 1);
        let step = &planned.steps[0];
        assert_eq!(step.name, "cam");
        assert_eq!(step.action, DropletAction::Repair);
        assert_eq!(step.from_version, Some(1));
        assert_eq!(step.version, 1);
        // The package is there already, so the step adds none of it.
        assert_eq!(step.packages_present, ["t-camera-dkms"]);
        assert!(step.packages_to_add.is_empty());
    }

    // The repair step is a reinstall of the `-dkms` packages alone: no
    // package to add, no patch, no file, whatever the droplet lays down.
    #[test]
    fn test_plan_repair_step_touches_only_the_dkms_packages() {
        let droplet = stacked_droplet("t-stack, t-camera-dkms");
        let system = facts_with("7.3.6-arch1-2", "", &["t-stack", "t-camera-dkms"]);
        let planned = plan_for(droplet, &system);
        assert!(planned.already_applied.is_empty());
        assert_eq!(planned.steps.len(), 1);
        let step = &planned.steps[0];
        assert_eq!(step.action, DropletAction::Repair);
        assert_eq!(step.from_version, Some(1));
        assert!(step.packages_to_add.is_empty());
        assert_eq!(step.packages_present, ["t-camera-dkms"]);
        assert!(step.patches.is_empty());
        assert!(step.files.is_empty());
    }

    // No step, and the droplet stays listed as applied, when there is no
    // `-dkms` package to install again, one is not installed, or the
    // installed packages cannot be read.
    #[test]
    fn test_plan_has_no_step_when_the_dkms_package_cannot_be_reinstalled() {
        let release = "7.3.6-arch1-2";
        let mut unread = facts_with(release, "", &[]);
        unread.packages = Err("database gone".to_string());
        let cases = [
            (
                stacked_droplet("t-stack, t-driver"),
                facts_with(release, "", &["t-stack", "t-driver"]),
            ),
            (
                stacked_droplet("t-stack, t-camera-dkms"),
                facts_with(release, "", &["t-stack"]),
            ),
            (
                stacked_droplet("t-camera-dkms, t-more-dkms"),
                facts_with(release, "", &["t-camera-dkms"]),
            ),
            (stacked_droplet("t-camera-dkms"), unread),
        ];
        for (droplet, system) in cases {
            let planned = plan_for(droplet, &system);
            assert!(planned.steps.is_empty(), "{:?}", planned.steps);
            assert_eq!(planned.already_applied, ["cam"]);
        }
    }

    // No step when the module is built, and none when no kernel is of the
    // series (not repairable on the machine) or the kernels cannot be read.
    #[test]
    fn test_plan_leaves_an_applied_droplet_alone_but_for_a_module_not_built() {
        let unreadable = SystemFacts {
            kernels: Err("too many kernels".to_string()),
            packages: Ok(BTreeSet::new()),
            notes: Vec::new(),
        };
        for system in [
            kernel_facts("7.3.6-arch1-2", BUILT_DEP),
            kernel_facts("7.4.1-arch1-1", ""),
            unreadable,
        ] {
            let planned = plan_for_applied(&system);
            assert!(planned.steps.is_empty(), "{:?}", planned.steps);
            assert_eq!(planned.already_applied, ["cam"]);
        }
    }

    // The repair is for a droplet the state records: one it does not
    // record is an install, built or not, and a droplet with no
    // `kernel.dkms_built` is never repaired for a module.
    #[test]
    fn test_plan_install_and_plain_droplets_are_not_changed() {
        let system = kernel_facts("7.3.6-arch1-2", "");
        let fresh = plan(
            &found(dkms_droplet()),
            &no_hardware(),
            &system,
            &State::new(),
            Edition::Community,
        )
        .unwrap();
        assert_eq!(fresh.steps.len(), 1);
        assert_eq!(fresh.steps[0].action, DropletAction::Install);
        assert_eq!(fresh.steps[0].from_version, None);

        let plain = Droplet::from_yaml_str(
            "name: cam\nversion: 1\ndescription: \"test\"\n\
             selectors:\n  - type: pci\n    vendor: \"ffff\"\n    not: true\n",
            Path::new("droplet.yaml"),
        )
        .unwrap();
        let mut state = State::new();
        state.add_droplet(applied("cam"));
        let planned = plan(
            &found(plain),
            &no_hardware(),
            &system,
            &state,
            Edition::Community,
        )
        .unwrap();
        assert!(planned.steps.is_empty());
        assert_eq!(planned.already_applied, ["cam"]);
    }

    /// A droplet that matches every machine, of version `version`, with
    /// `extra` after its selectors.
    fn pkg_droplet(name: &str, version: u32, extra: &str) -> Droplet {
        Droplet::from_yaml_str(
            &format!(
                "name: {name}\nversion: {version}\ndescription: \"test\"\n\
                 selectors:\n  - type: pci\n    vendor: \"ffff\"\n    not: true\n{extra}"
            ),
            Path::new("droplet.yaml"),
        )
        .unwrap()
    }

    const ADDS: &str = "packages:\n  install: [pkg-a]\n";
    const ADDS_TWO: &str = "packages:\n  install: [pkg-a, pkg-b]\n";

    fn discovery_of(droplets: Vec<Droplet>) -> Discovery {
        Discovery {
            droplets: droplets
                .into_iter()
                .map(|droplet| DiscoveredDroplet {
                    droplet,
                    path: PathBuf::from("droplet.yaml"),
                    source: DropletSource::System,
                    access: None,
                })
                .collect(),
            issues: Vec::new(),
            ..Default::default()
        }
    }

    /// No kernel facts, `installed` packages.
    fn installed_facts(installed: &[&str]) -> SystemFacts {
        SystemFacts {
            kernels: Ok(Vec::new()),
            packages: Ok(installed.iter().map(|p| p.to_string()).collect()),
            notes: Vec::new(),
        }
    }

    fn plan_updates(
        droplets: Vec<Droplet>,
        system: &SystemFacts,
        state: &State,
        updates: SystemUpdates,
    ) -> Plan {
        plan_with_updates(
            &discovery_of(droplets),
            &no_hardware(),
            system,
            state,
            Edition::Community,
            updates,
        )
        .unwrap()
    }

    /// The droplets set aside for pending updates, alone, by name.
    fn set_aside(plan: &Plan) -> Vec<resolver::BlockedDroplet> {
        plan.result
            .blocked
            .iter()
            .filter(|b| b.reasons == [BlockReason::SystemUpdateNeeded])
            .cloned()
            .collect()
    }

    fn aside_of(name: &str) -> resolver::BlockedDroplet {
        resolver::BlockedDroplet {
            name: dn(name),
            reasons: vec![BlockReason::SystemUpdateNeeded],
        }
    }

    // With updates pending, the droplet that would add a package is set
    // aside alone and the other one goes on.
    #[test]
    fn test_pending_updates_set_aside_a_droplet_that_adds_packages() {
        let planned = plan_updates(
            vec![pkg_droplet("cam", 1, ADDS), pkg_droplet("plain", 1, "")],
            &installed_facts(&[]),
            &State::new(),
            SystemUpdates::Pending,
        );
        assert_eq!(steps(&planned), vec!["plain"]);
        assert_eq!(planned.result.to_apply, [dn("plain")]);
        assert_eq!(planned.result.blocked, [aside_of("cam")]);
        assert!(planned.already_applied.is_empty());
    }

    // Every package there: nothing to add, so nothing is set aside.
    #[test]
    fn test_pending_updates_leave_a_droplet_with_every_package_installed() {
        let planned = plan_updates(
            vec![pkg_droplet("cam", 1, ADDS)],
            &installed_facts(&["pkg-a"]),
            &State::new(),
            SystemUpdates::Pending,
        );
        assert_eq!(steps(&planned), vec!["cam"]);
        assert!(planned.result.blocked.is_empty());
    }

    // A repair for a module not built reinstalls the DKMS package, which is
    // `pacman -S`: set aside with updates pending, planned otherwise.
    #[test]
    fn test_pending_updates_set_aside_a_repair_for_a_module_not_built() {
        let system = kernel_facts("7.3.6-arch1-2", "");
        let mut state = State::new();
        state.add_droplet(applied("cam"));
        let planned = plan_updates(
            vec![dkms_droplet()],
            &system,
            &state,
            SystemUpdates::Pending,
        );
        assert!(planned.steps.is_empty(), "{:?}", planned.steps);
        assert_eq!(planned.result.blocked, [aside_of("cam")]);
        assert!(planned.result.to_apply.is_empty());
        assert!(planned.already_applied.is_empty());

        for updates in [SystemUpdates::UpToDate, SystemUpdates::Unknown] {
            let planned = plan_updates(vec![dkms_droplet()], &system, &state, updates);
            assert_eq!(steps(&planned), vec!["cam"]);
            assert_eq!(planned.steps[0].action, DropletAction::Repair);
            assert!(planned.result.blocked.is_empty());
        }
    }

    // A first install whose DKMS package is there already but whose module
    // is not built reinstalls it too.
    #[test]
    fn test_pending_updates_set_aside_a_first_install_whose_dkms_package_is_present() {
        let system = kernel_facts("7.3.6-arch1-2", "");
        let planned = plan_updates(
            vec![dkms_droplet()],
            &system,
            &State::new(),
            SystemUpdates::Pending,
        );
        assert!(planned.steps.is_empty(), "{:?}", planned.steps);
        assert_eq!(planned.result.blocked, [aside_of("cam")]);

        let built = kernel_facts("7.3.6-arch1-2", BUILT_DEP);
        let planned = plan_updates(
            vec![dkms_droplet()],
            &built,
            &State::new(),
            SystemUpdates::Pending,
        );
        assert_eq!(steps(&planned), vec!["cam"]);
    }

    // An upgrade that adds a package runs `pacman -S` as an install does.
    #[test]
    fn test_pending_updates_set_aside_an_upgrade_that_adds_a_package() {
        let mut state = State::new();
        state.add_droplet(applied_at("cam", 1));
        let droplets = || vec![pkg_droplet("cam", 2, ADDS_TWO)];
        let system = installed_facts(&["pkg-a"]);
        let planned = plan_updates(droplets(), &system, &state, SystemUpdates::Pending);
        assert!(planned.steps.is_empty(), "{:?}", planned.steps);
        assert_eq!(planned.result.blocked, [aside_of("cam")]);

        let planned = plan_updates(droplets(), &system, &state, SystemUpdates::UpToDate);
        assert_eq!(planned.steps[0].action, DropletAction::Upgrade);
        assert_eq!(planned.steps[0].packages_to_add, ["pkg-b"]);
    }

    // An answer that is not "pending" gives the plan `plan` gives.
    #[test]
    fn test_up_to_date_and_unknown_plan_like_plan() {
        let droplets = || vec![pkg_droplet("cam", 1, ADDS), pkg_droplet("plain", 1, "")];
        let system = installed_facts(&[]);
        let state = State::new();
        let before = plan(
            &discovery_of(droplets()),
            &no_hardware(),
            &system,
            &state,
            Edition::Community,
        )
        .unwrap();
        assert_eq!(steps(&before), vec!["cam", "plain"]);
        for updates in [SystemUpdates::UpToDate, SystemUpdates::Unknown] {
            let planned = plan_updates(droplets(), &system, &state, updates);
            assert_eq!(planned.steps, before.steps);
            assert!(planned.result.blocked.is_empty());
            assert_eq!(planned.result.to_apply, before.result.to_apply);
        }
    }

    // The droplet that requires a set-aside one is not refused with it: it
    // has no package to add, so it keeps its step.
    #[test]
    fn test_dependant_without_packages_keeps_its_step_when_its_requirement_is_set_aside() {
        let planned = plan_updates(
            vec![
                pkg_droplet("base", 1, ADDS),
                pkg_droplet("user", 1, "requires: [base]\n"),
            ],
            &installed_facts(&[]),
            &State::new(),
            SystemUpdates::Pending,
        );
        assert_eq!(steps(&planned), vec!["user"]);
        assert_eq!(set_aside(&planned), [aside_of("base")]);
        assert_eq!(planned.result.blocked.len(), 1);
    }

    // With the package database unreadable, pacman is never started, and
    // the install refuses the droplet on its own: nothing is set aside here.
    #[test]
    fn test_pending_updates_set_aside_nothing_when_the_package_database_is_unreadable() {
        let system = SystemFacts {
            kernels: Ok(Vec::new()),
            packages: Err("database gone".to_string()),
            notes: Vec::new(),
        };
        let planned = plan_updates(
            vec![pkg_droplet("cam", 1, ADDS)],
            &system,
            &State::new(),
            SystemUpdates::Pending,
        );
        assert_eq!(steps(&planned), vec!["cam"]);
        assert!(!planned.packages_known);
        assert!(planned.result.blocked.is_empty());
    }

    // `--only` and `--with-requirements` refuse a set-aside droplet before
    // anything is written, and say why.
    #[test]
    fn test_only_with_requirements_refuses_a_set_aside_droplet() {
        let planned = || {
            plan_updates(
                vec![pkg_droplet("cam", 1, ADDS)],
                &installed_facts(&[]),
                &State::new(),
                SystemUpdates::Pending,
            )
        };
        let state = State::new();
        let error =
            only_with_requirements(planned(), &dn("cam"), &state, Edition::Community).unwrap_err();
        let DropletError::InstallRefused(text) = &error else {
            panic!("expected InstallRefused, got {error}");
        };
        assert!(text.contains("system updates are pending"), "{text}");
        assert!(text.contains("it is set aside"), "{text}");

        let error = only(planned(), &dn("cam"), &state, Edition::Community).unwrap_err();
        assert!(matches!(error, DropletError::InstallRefused(_)), "{error}");
    }

    // A repair that was set aside is refused too, though the droplet is
    // recorded whole: it must not end as if it were done.
    #[test]
    fn test_only_with_requirements_refuses_a_set_aside_repair() {
        let system = kernel_facts("7.3.6-arch1-2", "");
        let mut state = State::new();
        state.add_droplet(applied("cam"));
        let planned = || {
            plan_updates(
                vec![dkms_droplet()],
                &system,
                &state,
                SystemUpdates::Pending,
            )
        };
        let error =
            only_with_requirements(planned(), &dn("cam"), &state, Edition::Community).unwrap_err();
        let DropletError::InstallRefused(text) = &error else {
            panic!("expected InstallRefused, got {error}");
        };
        assert!(text.contains("system updates are pending"), "{text}");

        let error = only(planned(), &dn("cam"), &state, Edition::Community).unwrap_err();
        assert!(matches!(error, DropletError::InstallRefused(_)), "{error}");
    }

    /// A copy of `droplet` as the catalogue offers it. A loaded index only
    /// yields a droplet together with the access to its payloads, which is
    /// never read here: a catalogue copy without one is listed and never
    /// planned.
    fn from_catalog(droplet: Droplet) -> DiscoveredDroplet {
        let access = PayloadAccess::new(
            File::open(".").unwrap(),
            Trust::root_only(),
            "0".repeat(64),
            droplet.name.clone(),
        );
        DiscoveredDroplet {
            droplet,
            path: PathBuf::from("droplet.yaml"),
            source: DropletSource::Catalog,
            access: Some(access),
        }
    }

    /// A droplet the official signer withdrew, every version.
    fn withdrawn(name: &str) -> Retained {
        Retained {
            signer: Signer::Hyprnux,
            name: dn(name),
            below: None,
            reason: WithdrawalReason::Broken,
            note: None,
            replaced_by: None,
        }
    }

    fn plan_of_discovery(found: &Discovery, state: &State) -> Plan {
        plan(
            found,
            &no_hardware(),
            &installed_facts(&[]),
            state,
            Edition::Community,
        )
        .unwrap()
    }

    fn excluded_for<'a>(plan: &'a Plan, name: &str) -> Option<&'a ExclusionReason> {
        plan.result
            .excluded
            .iter()
            .find(|e| e.name.as_str() == name)
            .map(|e| &e.reason)
    }

    // A droplet required by four others, one of them through another, is
    // withdrawn: it and the four are left out, each with its reason, and the
    // droplet that has nothing to do with them keeps its step. The plan is
    // made, never refused.
    #[test]
    fn test_a_withdrawal_leaves_out_what_requires_it_and_nothing_else() {
        let mut found = discovery_of(vec![
            pkg_droplet("base", 1, ""),
            pkg_droplet("one", 1, "requires: [base]\n"),
            pkg_droplet("two", 1, "requires: [base]\n"),
            pkg_droplet("three", 1, "requires: [one]\n"),
            pkg_droplet("four", 1, "requires: [base]\n"),
            pkg_droplet("apart", 1, ""),
        ]);
        found.catalog.withdrawn = vec![withdrawn("base")];
        let planned = plan_of_discovery(&found, &State::new());

        assert_eq!(steps(&planned), vec!["apart"]);
        assert_eq!(planned.droplets.len(), 6);
        assert_eq!(
            excluded_for(&planned, "base"),
            Some(&ExclusionReason::Withdrawn)
        );
        for name in ["one", "two", "three", "four"] {
            let reason = excluded_for(&planned, name);
            assert_eq!(reason, Some(&ExclusionReason::RequiresWithdrawn), "{name}");
        }
        assert_eq!(excluded_for(&planned, "apart"), None);
        assert!(planned.catalog_unavailable.is_empty());
    }

    // A withdrawn droplet that is applied is not touched: no step, not
    // listed as already applied, and the state is not asked to change.
    #[test]
    fn test_a_withdrawn_droplet_that_is_applied_gets_no_step() {
        let mut found = discovery_of(vec![
            pkg_droplet("base", 2, ""),
            pkg_droplet("apart", 1, ""),
        ]);
        found.catalog.withdrawn = vec![withdrawn("base")];
        let mut state = State::new();
        state.add_droplet(applied_at("base", 1));
        let planned = plan_of_discovery(&found, &state);

        assert_eq!(steps(&planned), vec!["apart"]);
        assert!(planned.already_applied.is_empty());
        assert!(planned.catalog_unavailable.is_empty());
    }

    // A droplet of the catalogue that cannot join the droplets already kept
    // is dropped alone: the ones it clashes with, and the other catalogue
    // droplets, are planned as if it was not offered.
    #[test]
    fn test_a_catalog_droplet_that_conflicts_is_dropped_alone() {
        let mut found = discovery_of(vec![pkg_droplet("plain", 1, "")]);
        found.droplets.extend([
            from_catalog(pkg_droplet("clash", 1, "conflicts: [plain]\n")),
            from_catalog(pkg_droplet("fine", 1, "")),
        ]);
        let planned = plan_of_discovery(&found, &State::new());

        let mut planned_names = steps(&planned);
        planned_names.sort_unstable();
        assert_eq!(planned_names, vec!["fine", "plain"]);
        assert_eq!(
            excluded_for(&planned, "clash"),
            Some(&ExclusionReason::CatalogUnresolvable)
        );
        assert_eq!(excluded_for(&planned, "plain"), None);
        assert!(planned.catalog_unavailable.is_empty());
    }

    /// A record of `name` at `version` laid down from the catalogue, with the
    /// pin `pin` and the status `status`.
    fn catalog_record(
        name: &str,
        version: u32,
        pin: Option<&str>,
        status: DropletStatus,
    ) -> AppliedDroplet {
        AppliedDroplet {
            repo: "catalog".to_string(),
            source_sha256: pin.map(str::to_string),
            status,
            ..applied_at(name, version)
        }
    }

    /// What the gate says of `record` against `found` under `layer`, and that
    /// the plan lists the droplet as unavailable exactly when it is closed.
    /// A failure points at the case that called it.
    #[track_caller]
    fn check_gate(
        record: AppliedDroplet,
        found: &DiscoveredDroplet,
        layer: &CatalogLayer,
        expected: Gate,
    ) {
        let gate = catalog_gate(Some(&record), found, layer);
        assert_eq!(gate, expected);
        let unavailable = is_catalog_unavailable(&record, found, layer);
        assert_eq!(unavailable, expected == Gate::Closed);
    }

    // What a record laid down from the catalogue lets the plan do, one case
    // for each rule: a copy of the package never moves it, a partial one is
    // repaired only from the copy it came from, a stale index repairs and
    // does nothing else, and a record of any other origin is moved by any
    // copy.
    #[test]
    fn test_the_gate_of_a_record_from_the_catalog() {
        let pkg = discovery_of(vec![pkg_droplet("thing", 3, "")])
            .droplets
            .remove(0);
        let cat = from_catalog(pkg_droplet("thing", 3, ""));
        let fresh = CatalogLayer::default();
        let mut stale = CatalogLayer::default();
        stale.repair_only.insert(dn("thing"));
        let (whole, partial) = (DropletStatus::Applied, DropletStatus::Partial);
        let digits = "0".repeat(64);
        let pin = Some(digits.as_str());
        let rec = |version, pin, status| catalog_record("thing", version, pin, status);

        // A copy of the package never moves a record of the catalogue.
        check_gate(rec(3, None, whole), &pkg, &fresh, Gate::Closed);
        check_gate(rec(3, pin, partial), &pkg, &fresh, Gate::Closed);
        // The copy of the catalogue does, and a stale index only repairs.
        check_gate(rec(3, None, whole), &cat, &fresh, Gate::Open);
        check_gate(rec(3, None, whole), &cat, &stale, Gate::RepairOnly);
        // A partial one without a pin is repaired at its own version, and
        // only under an index that is not stale.
        check_gate(rec(3, None, partial), &cat, &fresh, Gate::Open);
        check_gate(rec(3, None, partial), &cat, &stale, Gate::Closed);
        check_gate(rec(2, None, partial), &cat, &fresh, Gate::Closed);
        // A partial one with a pin is repaired only from the copy that has it.
        check_gate(rec(3, pin, partial), &cat, &fresh, Gate::Closed);
        // A record of another origin is moved by any copy.
        check_gate(applied_at("thing", 3), &pkg, &fresh, Gate::Open);
        check_gate(applied_at("thing", 1), &cat, &fresh, Gate::Open);
        check_gate(applied_at("thing", 1), &cat, &stale, Gate::RepairOnly);

        assert_eq!(catalog_gate(None, &pkg, &fresh), Gate::Open);
        assert_eq!(catalog_gate(None, &cat, &stale), Gate::RepairOnly);
    }

    // A whole record laid down from the catalogue is not taken down by a
    // catalogue copy older than it, whether the index is fresh or stale and
    // whether the record pins a manifest or not: the gate is closed. Only a
    // withdrawal in force that names the version applied lets that copy
    // through. A newer copy is an upgrade, and a copy of the same version is
    // trusted only as the one the record pins.
    #[test]
    fn test_the_gate_of_a_whole_record_never_steps_down_without_a_withdrawal() {
        let cat = |version| from_catalog(pkg_droplet("thing", version, ""));
        let fresh = CatalogLayer::default();
        let mut stale = CatalogLayer::default();
        stale.repair_only.insert(dn("thing"));
        let digits = "0".repeat(64);
        let pin = Some(digits.as_str());
        let rec = |version, pin| catalog_record("thing", version, pin, DropletStatus::Applied);
        let withdrawing = |below| CatalogLayer {
            withdrawn: vec![Retained {
                below,
                ..withdrawn("thing")
            }],
            ..CatalogLayer::default()
        };

        // Older than the record: closed, with a pin or without, stale or not.
        check_gate(rec(4, None), &cat(3), &fresh, Gate::Closed);
        check_gate(rec(4, pin), &cat(3), &fresh, Gate::Closed);
        check_gate(rec(4, None), &cat(3), &stale, Gate::Closed);
        // A newer copy is an upgrade, and a stale index only repairs.
        check_gate(rec(4, None), &cat(5), &fresh, Gate::Open);
        check_gate(rec(4, pin), &cat(5), &fresh, Gate::Open);
        check_gate(rec(4, None), &cat(5), &stale, Gate::RepairOnly);
        // The same version: any copy for a record that pins none, and the
        // copy that has the pin otherwise (this one has no manifest at all).
        check_gate(rec(4, None), &cat(4), &fresh, Gate::Open);
        check_gate(rec(4, None), &cat(4), &stale, Gate::RepairOnly);
        check_gate(rec(4, pin), &cat(4), &fresh, Gate::Closed);
        // A withdrawal in force that names the version applied lets the
        // older copy through, as before; one that stops below it does not.
        check_gate(rec(4, None), &cat(3), &withdrawing(None), Gate::Open);
        check_gate(rec(4, None), &cat(3), &withdrawing(Some(5)), Gate::Open);
        check_gate(rec(4, None), &cat(3), &withdrawing(Some(4)), Gate::Closed);
    }

    // A catalogue that no longer offers the version applied, only an older
    // one, gives the plan no downgrade: the droplet has no step, is not said
    // to be applied, and is listed as unavailable.
    #[test]
    fn test_a_catalog_series_without_the_version_applied_gives_no_downgrade() {
        let found = Discovery {
            droplets: vec![from_catalog(pkg_droplet("thing", 3, ""))],
            ..Default::default()
        };
        let mut state = State::new();
        state.add_droplet(catalog_record("thing", 4, None, DropletStatus::Applied));
        let planned = plan_of_discovery(&found, &state);

        assert!(planned.steps.is_empty(), "{:?}", planned.steps);
        assert!(planned.already_applied.is_empty());
        assert_eq!(planned.catalog_unavailable, ["thing"]);
    }

    // A whole record whose DKMS module is not built is repaired only from the
    // copy it pins: a catalogue copy of the same version that is another
    // manifest gets no repair step and the droplet is listed as unavailable,
    // while a record that pins nothing, which an older engine wrote, keeps its
    // repair.
    #[test]
    fn test_a_whole_record_is_repaired_only_from_the_copy_it_pins() {
        let found = Discovery {
            droplets: vec![from_catalog(dkms_droplet())],
            ..Default::default()
        };
        let system = kernel_facts("7.3.6-arch1-2", "");
        let digits = "1".repeat(64);
        let run_with = |pin| {
            let mut state = State::new();
            state.add_droplet(catalog_record("cam", 1, pin, DropletStatus::Applied));
            plan(&found, &no_hardware(), &system, &state, Edition::Community).unwrap()
        };

        let other_copy = run_with(Some(digits.as_str()));
        assert!(other_copy.steps.is_empty(), "{:?}", other_copy.steps);
        assert!(other_copy.already_applied.is_empty());
        assert_eq!(other_copy.catalog_unavailable, ["cam"]);

        let unpinned = run_with(None);
        assert_eq!(steps(&unpinned), vec!["cam"]);
        assert_eq!(unpinned.steps[0].action, DropletAction::Repair);
        assert!(unpinned.catalog_unavailable.is_empty());
    }

    // The same index with a withdrawal of the version applied, below a bound
    // that names it: the withdrawal path, in which the droplet is left out of
    // the plan, so that nothing is lowered, applied or listed as unavailable.
    #[test]
    fn test_a_withdrawal_of_the_version_applied_takes_the_withdrawal_path() {
        let found = Discovery {
            droplets: vec![from_catalog(pkg_droplet("thing", 3, ""))],
            catalog: CatalogLayer {
                withdrawn: vec![Retained {
                    below: Some(5),
                    ..withdrawn("thing")
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        let mut state = State::new();
        state.add_droplet(catalog_record("thing", 4, None, DropletStatus::Applied));
        let planned = plan_of_discovery(&found, &state);

        assert!(planned.steps.is_empty(), "{:?}", planned.steps);
        assert!(planned.already_applied.is_empty());
        assert!(planned.catalog_unavailable.is_empty());
        assert!(excluded_for(&planned, "thing").is_some());
    }
}

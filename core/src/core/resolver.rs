use std::collections::{HashMap, HashSet, VecDeque};

use super::discovery::{DiscoveredDroplet, Discovery, DropletSource};
use super::droplet::Droplet;
use super::edition::Edition;
use super::hardware::Hardware;
use super::system::{self, BlockReason, SystemFacts, SystemVerdict};
use super::types::{DropletName, KernelVersion};
use crate::catalog::store::{Origin, Retained};
use crate::error::DropletError;

#[derive(Debug, Clone)]
pub struct ResolutionResult {
    pub to_apply: Vec<DropletName>,
    pub excluded: Vec<ExcludedDroplet>,
    /// Droplets that match the hardware but fail a system check.
    pub blocked: Vec<BlockedDroplet>,
    #[allow(dead_code)]
    pub warnings: Vec<String>,
    /// The droplets whose catalogue copy was not kept and whose copy of the
    /// package is the one in force instead. Empty without a catalogue.
    pub fell_back: Vec<DropletName>,
}

impl ResolutionResult {
    /// The copy of the droplet `name` this resolution is about: the one
    /// `discovery` lists, or, when the catalogue copy was not kept, the copy
    /// of the package it took the place of. The plan and the install take
    /// the droplet to apply from here, so that both act on the copy that was
    /// resolved.
    pub fn copy_in_force<'a>(
        &self,
        discovery: &'a Discovery,
        name: &DropletName,
    ) -> Option<&'a DiscoveredDroplet> {
        let listed = discovery
            .droplets
            .iter()
            .find(|d| &d.droplet.name == name)?;
        if !self.fell_back.contains(name) {
            return Some(listed);
        }
        let package = discovery
            .package_copies
            .iter()
            .find(|d| &d.droplet.name == name);
        Some(package.unwrap_or(listed))
    }

    /// The copy in force of every droplet `discovery` lists, in its order.
    pub fn copies_in_force<'a>(
        &'a self,
        discovery: &'a Discovery,
    ) -> impl Iterator<Item = &'a DiscoveredDroplet> + 'a {
        discovery.droplets.iter().map(move |listed| {
            let name = &listed.droplet.name;
            self.copy_in_force(discovery, name).unwrap_or(listed)
        })
    }
}

/// A droplet that matches but cannot be applied, with every reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedDroplet {
    pub name: DropletName,
    pub reasons: Vec<BlockReason>,
}

#[derive(Debug, Clone)]
pub struct ExcludedDroplet {
    pub name: DropletName,
    pub reason: ExclusionReason,
    #[allow(dead_code)]
    pub score: u32,
    #[allow(dead_code)]
    pub excluded_by: Option<DropletName>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ExclusionReason {
    ExcludedByMoreSpecific,
    ExplicitConflict,
    ConditionNotMet,
    /// No bootable kernel is at least `min` (`newest`: the newest one).
    KernelTooOld {
        newest: Option<String>,
        min: KernelVersion,
    },
    /// The droplet asks for kernel, module or package checks and the caller
    /// read no system facts: it is never applied unchecked.
    SystemNotChecked,
    /// The droplet comes from a non-system source (`source`: the
    /// repository name, or `local`): it is listed, never applied. It
    /// is left out before the resolution, so it satisfies no `requires`
    /// and excludes no system droplet.
    NonSystemSource {
        source: String,
    },
    /// A droplet of the catalogue that cannot join the droplets already
    /// kept: a requirement is not met by them, it conflicts with one, it
    /// would exclude one, or it would make a cycle. Only that droplet is set
    /// aside, never the resolution; the copy of the package of the same
    /// name, if any, stays in its place.
    CatalogUnresolvable,
    /// It requires a droplet that is withdrawn, directly or through another.
    /// What is applied of it keeps working; it is only never planned.
    RequiresWithdrawn,
    /// The package or the catalogue withdrew this version of it: it stays
    /// known but is never planned, and what is applied of it is left alone.
    Withdrawn,
}

/// Resolution of what discovery found, with the system-source filter first:
/// only the droplets of the system source are resolved. A droplet of a
/// git cache, or of a `--droplets-dir` folder read with the system source,
/// matching the hardware and the edition, is listed in `excluded` with
/// [`ExclusionReason::NonSystemSource`]. A `--droplets-dir` folder read as
/// the only source is a preview: its droplets are resolved, and the real
/// install never reads it ([`super::discovery::install_sources`]). A
/// `local_dirs` folder read with `local_apply` (its folder kept
/// open) is resolved like the system source, and so is a droplet of the
/// verified catalogue: [`super::discovery::DiscoveredDroplet::applies`]
/// says which are.
///
/// The resolution is layered. The droplets of the package and of the local
/// folders are resolved as a whole first, and that resolution alone can
/// fail, as it always did. The droplets of the catalogue are then tried one
/// by one, each after what it requires: one is kept only when the droplets
/// kept already meet its requirements, it conflicts with none of them and
/// would exclude none, and the order stays free of cycles. Any other
/// catalogue droplet is dropped alone with
/// [`ExclusionReason::CatalogUnresolvable`], and the copy of the package of
/// the same name, if any, stays in its place (see
/// [`ResolutionResult::fell_back`]). Nothing the catalogue holds can make
/// the resolution fail.
///
/// A withdrawn droplet stays known but is never planned
/// ([`ExclusionReason::Withdrawn`]); what requires it, directly or through
/// another, is left out with [`ExclusionReason::RequiresWithdrawn`], never
/// with an error. What is applied of either keeps working: nothing here
/// removes it.
pub fn resolve_discovered(
    discovery: &Discovery,
    hardware: &Hardware,
    system: Option<&SystemFacts>,
    edition: Edition,
) -> Result<ResolutionResult, DropletError> {
    let preview = discovery
        .droplets
        .iter()
        .all(|d| d.source == DropletSource::Dir);
    let mut planned = Vec::new();
    let mut layered: Vec<&Droplet> = Vec::new();
    let mut left_out = Vec::new();
    for found in &discovery.droplets {
        if found.source == DropletSource::Catalog && found.applies() {
            // Tried after the rest. The copy of the package it took the
            // place of stays in the first resolution, to fall back on.
            layered.push(&found.droplet);
            let name = &found.droplet.name;
            let package = discovery
                .package_copies
                .iter()
                .find(|c| &c.droplet.name == name && c.applies());
            planned.extend(package.map(|c| c.droplet.clone()));
            continue;
        }
        let resolved = found.applies() || (preview && found.source == DropletSource::Dir);
        if resolved {
            planned.push(found.droplet.clone());
        } else if matches(&found.droplet, hardware, edition) {
            left_out.push(ExcludedDroplet {
                name: found.droplet.name.clone(),
                reason: ExclusionReason::NonSystemSource {
                    source: found.source.label(),
                },
                score: 0,
                excluded_by: None,
            });
        }
    }
    let mut result = resolve_with(&planned, hardware, system, edition)?;
    result.excluded.extend(left_out);

    let withdrawals = Withdrawals {
        held: &discovery.catalog.withdrawn,
        exempt: discovery
            .droplets
            .iter()
            .filter(|d| d.is_local_applied())
            .map(|d| &d.droplet.name)
            .collect(),
    };
    let kept = layer_catalog(
        &mut result,
        &planned,
        &layered,
        &withdrawals,
        hardware,
        system,
        edition,
    );
    for candidate in &layered {
        let name = &candidate.name;
        let has_package = discovery
            .package_copies
            .iter()
            .any(|c| &c.droplet.name == name);
        if has_package && !kept.contains(name) {
            result.fell_back.push(name.clone());
        }
    }
    Ok(result)
}

/// Whether `droplet` matches every selector on `hardware`, and `edition`.
fn matches(droplet: &Droplet, hardware: &Hardware, edition: Edition) -> bool {
    droplet.selectors.iter().all(|s| s.matches(hardware)) && droplet.matches_edition(edition)
}

/// Resolution without system facts: a droplet that asks for kernel,
/// module or package checks is excluded (`SystemNotChecked`).
pub fn resolve(
    droplets: &[Droplet],
    hardware: &Hardware,
    edition: Edition,
) -> Result<ResolutionResult, DropletError> {
    resolve_with(droplets, hardware, None, edition)
}

/// Resolution with the system checks of each matching droplet run on
/// `system` (see [`system::check`]).
pub fn resolve_with(
    droplets: &[Droplet],
    hardware: &Hardware,
    system: Option<&SystemFacts>,
    edition: Edition,
) -> Result<ResolutionResult, DropletError> {
    let warnings = Vec::new();
    let mut excluded = Vec::new();
    let mut blocked = Vec::new();

    let mut matching: Vec<&Droplet> = Vec::new();
    for droplet in droplets.iter().filter(|d| matches(d, hardware, edition)) {
        match screen(droplet, system) {
            Screened::Fit => matching.push(droplet),
            Screened::Blocked(reasons) => blocked.push(BlockedDroplet {
                name: droplet.name.clone(),
                reasons,
            }),
            Screened::Excluded(reason) => excluded.push(ExcludedDroplet {
                name: droplet.name.clone(),
                reason,
                score: 0,
                excluded_by: None,
            }),
        }
    }

    let scored: Vec<_> = matching
        .iter()
        .map(|d| (*d, calculate_score(d, hardware)))
        .collect();

    let mut excluded_names = HashSet::new();

    for (droplet, score) in &scored {
        for excludes_name in &droplet.excludes_when_present {
            if let Some((other, other_score)) =
                scored.iter().find(|(d, _)| &d.name == excludes_name)
            {
                if score > other_score {
                    excluded.push(ExcludedDroplet {
                        name: other.name.clone(),
                        score: *other_score,
                        reason: ExclusionReason::ExcludedByMoreSpecific,
                        excluded_by: Some(droplet.name.clone()),
                    });
                    excluded_names.insert(other.name.clone());
                }
            }
        }
    }

    let active: Vec<_> = scored
        .iter()
        .filter(|(d, _)| !excluded_names.contains(&d.name))
        .map(|(d, s)| (*d, *s))
        .collect();

    for (droplet, _) in &active {
        for conflict_name in &droplet.conflicts {
            if active.iter().any(|(d, _)| &d.name == conflict_name) {
                return Err(DropletError::Conflict {
                    a: droplet.name.to_string(),
                    b: conflict_name.to_string(),
                });
            }
        }
    }

    for (droplet, _) in &active {
        for required_name in &droplet.requires {
            if !active.iter().any(|(d, _)| &d.name == required_name) {
                return Err(DropletError::MissingRequirement {
                    droplet: droplet.name.to_string(),
                    required: required_name.to_string(),
                });
            }
        }
    }

    let sorted = topological_sort(&active)?;

    Ok(ResolutionResult {
        to_apply: sorted,
        excluded,
        blocked,
        warnings,
        fell_back: Vec::new(),
    })
}

/// What the system checks of a droplet that matches come to.
enum Screened {
    /// It needs no check, or every check passed.
    Fit,
    /// A check refuses it, for these reasons.
    Blocked(Vec<BlockReason>),
    /// It is left out of the resolution, for this reason.
    Excluded(ExclusionReason),
}

/// Runs the system checks of `droplet` on `system`: a droplet that asks for
/// checks and is given no facts is never applied unchecked.
fn screen(droplet: &Droplet, system: Option<&SystemFacts>) -> Screened {
    if !droplet.needs_system_check() {
        return Screened::Fit;
    }
    match system.map(|facts| system::check(droplet, facts)) {
        Some(SystemVerdict::Ok) => Screened::Fit,
        Some(SystemVerdict::Blocked(reasons)) => Screened::Blocked(reasons),
        Some(SystemVerdict::KernelTooOld { newest, min }) => {
            Screened::Excluded(ExclusionReason::KernelTooOld { newest, min })
        }
        None => Screened::Excluded(ExclusionReason::SystemNotChecked),
    }
}

/// The withdrawals in force, ready to be asked about a droplet.
struct Withdrawals<'a> {
    held: &'a [Retained],
    /// The droplets of a local folder that `install` applies: the developer
    /// chose them, so no withdrawal reaches them.
    exempt: HashSet<&'a DropletName>,
}

impl Withdrawals<'_> {
    /// Whether a withdrawal holds back this very version of `droplet`.
    fn hits(&self, droplet: &Droplet) -> bool {
        let version = droplet.version.as_u32();
        !self.exempt.contains(&droplet.name)
            && self
                .held
                .iter()
                .any(|w| w.applies_to(&droplet.name, version, &Origin::Package))
    }
}

/// Adds the droplets of the catalogue to the resolution `result` of the
/// droplets of the package and of the local folders, then takes out what a
/// withdrawal rules out. Returns the names of the catalogue droplets kept.
///
/// `base` holds the droplets that resolution was made of and `layered` the
/// catalogue droplets, which replace the copy of `base` of the same name when
/// they are kept. Nothing here can fail: a droplet that does not fit is
/// dropped alone and the others go on.
fn layer_catalog(
    result: &mut ResolutionResult,
    base: &[Droplet],
    layered: &[&Droplet],
    withdrawals: &Withdrawals<'_>,
    hardware: &Hardware,
    system: Option<&SystemFacts>,
    edition: Edition,
) -> HashSet<DropletName> {
    let mut kept_candidates = HashSet::new();
    if layered.is_empty() && withdrawals.held.is_empty() {
        return kept_candidates;
    }
    let mut members: Vec<&Droplet> = Vec::new();
    for name in &result.to_apply {
        members.extend(base.iter().find(|d| &d.name == name));
    }

    let mut pending: Vec<&Droplet> = Vec::new();
    for &candidate in layered {
        if !matches(candidate, hardware, edition) {
            continue;
        }
        let name = &candidate.name;
        match screen(candidate, system) {
            Screened::Fit => pending.push(candidate),
            // The copy of the package, or an earlier verdict, speaks for it.
            _ if members.iter().any(|m| &m.name == name) || is_listed(result, name) => {}
            Screened::Blocked(reasons) => result.blocked.push(BlockedDroplet {
                name: name.clone(),
                reasons,
            }),
            Screened::Excluded(reason) => result.excluded.push(ExcludedDroplet {
                name: name.clone(),
                reason,
                score: 0,
                excluded_by: None,
            }),
        }
    }

    // The candidates dropped because of a withdrawal: what requires one of
    // them is dropped for the same reason.
    let mut lost: HashSet<DropletName> = HashSet::new();
    while !pending.is_empty() {
        let candidate = pending.remove(next_ready(&pending));
        let tentative = with_candidate(&members, candidate);
        match fits(candidate, &tentative, withdrawals, &lost, hardware) {
            Ok(order) => {
                members = tentative;
                result.to_apply = order;
                result.excluded.retain(|e| e.name != candidate.name);
                result.blocked.retain(|b| b.name != candidate.name);
                kept_candidates.insert(candidate.name.clone());
            }
            Err(dropped) => {
                if dropped.reason == ExclusionReason::RequiresWithdrawn {
                    lost.insert(candidate.name.clone());
                }
                let known = result
                    .excluded
                    .iter()
                    .any(|e| e.name == dropped.name && e.reason == dropped.reason);
                if !known {
                    result.excluded.push(*dropped);
                }
            }
        }
    }

    let ruled = ruled_out(&members, withdrawals);
    result
        .to_apply
        .retain(|name| !ruled.iter().any(|(n, _)| n == name));
    for (name, reason) in ruled {
        result.excluded.push(ExcludedDroplet {
            name,
            reason,
            score: 0,
            excluded_by: None,
        });
    }
    kept_candidates
}

/// Whether `result` already says something about `name`: it is blocked or
/// excluded.
fn is_listed(result: &ResolutionResult, name: &DropletName) -> bool {
    result.blocked.iter().any(|b| &b.name == name)
        || result.excluded.iter().any(|e| &e.name == name)
}

/// The index of the first pending candidate that requires no other pending
/// candidate, so that each is judged after what it requires. When only a
/// cycle is left, the first one: it cannot fit, as what it requires is not
/// kept.
fn next_ready(pending: &[&Droplet]) -> usize {
    for (at, droplet) in pending.iter().enumerate() {
        let waits = droplet
            .requires
            .iter()
            .any(|r| *r != droplet.name && pending.iter().any(|other| other.name == *r));
        if !waits {
            return at;
        }
    }
    0
}

/// `members` with `candidate` in the place of the member of its name, or
/// after them when there is none.
fn with_candidate<'a>(members: &[&'a Droplet], candidate: &'a Droplet) -> Vec<&'a Droplet> {
    let mut all = members.to_vec();
    match all.iter().position(|m| m.name == candidate.name) {
        Some(at) => all[at] = candidate,
        None => all.push(candidate),
    }
    all
}

/// Whether `candidate` can join the droplets of `tentative`, which already
/// hold it. The order of the whole set when it can; else the droplet to
/// list as left out, with the reason. The refusal is boxed so that the
/// error of this function stays small.
fn fits(
    candidate: &Droplet,
    tentative: &[&Droplet],
    withdrawals: &Withdrawals<'_>,
    lost: &HashSet<DropletName>,
    hardware: &Hardware,
) -> Result<Vec<DropletName>, Box<ExcludedDroplet>> {
    let name = &candidate.name;
    let own = calculate_score(candidate, hardware);
    let left_out = |reason: ExclusionReason, by: Option<DropletName>| {
        Box::new(ExcludedDroplet {
            name: name.clone(),
            reason,
            score: own,
            excluded_by: by,
        })
    };
    let present = |wanted: &DropletName| tentative.iter().any(|m| &m.name == wanted);

    let ruled = ruled_out(tentative, withdrawals);
    let needs_lost = candidate
        .requires
        .iter()
        .any(|r| lost.contains(r) && !present(r));
    if needs_lost || ruled.iter().any(|(n, _)| n == name) {
        return Err(left_out(ExclusionReason::RequiresWithdrawn, None));
    }
    for other in tentative.iter().filter(|m| &m.name != name) {
        let other_score = calculate_score(other, hardware);
        if other.excludes_when_present.contains(name) && other_score > own {
            let reason = ExclusionReason::ExcludedByMoreSpecific;
            return Err(left_out(reason, Some(other.name.clone())));
        }
        let excludes = candidate.excludes_when_present.contains(&other.name) && own > other_score;
        let conflicts = candidate.conflicts.contains(&other.name) || other.conflicts.contains(name);
        if excludes || conflicts {
            return Err(left_out(ExclusionReason::CatalogUnresolvable, None));
        }
    }
    if !candidate.requires.iter().all(present) {
        return Err(left_out(ExclusionReason::CatalogUnresolvable, None));
    }
    let scored: Vec<(&Droplet, u32)> = tentative
        .iter()
        .map(|d| (*d, calculate_score(d, hardware)))
        .collect();
    topological_sort(&scored).map_err(|_| left_out(ExclusionReason::CatalogUnresolvable, None))
}

/// The droplets of `members` a withdrawal rules out, with why, in the order
/// of `members`: the ones withdrawn, then, as many rounds as it takes, each
/// one that requires a droplet already ruled out.
fn ruled_out(
    members: &[&Droplet],
    withdrawals: &Withdrawals<'_>,
) -> Vec<(DropletName, ExclusionReason)> {
    let mut ruled: Vec<(DropletName, ExclusionReason)> = Vec::new();
    for member in members.iter().filter(|m| withdrawals.hits(m)) {
        ruled.push((member.name.clone(), ExclusionReason::Withdrawn));
    }
    loop {
        let mut more = Vec::new();
        for member in members {
            let done = ruled.iter().any(|(n, _)| *n == member.name);
            let needs = member
                .requires
                .iter()
                .any(|r| ruled.iter().any(|(n, _)| n == r));
            if !done && needs {
                more.push((member.name.clone(), ExclusionReason::RequiresWithdrawn));
            }
        }
        if more.is_empty() {
            return ruled;
        }
        ruled.extend(more);
    }
}

/// Moves `names` out of `to_apply` and into `blocked`, one entry each, alone,
/// with `reason`; the rest of the resolution is left as it is. This is done
/// after the resolution, never inside it: a droplet blocked inside the
/// resolver makes every droplet that requires it fail the whole resolution,
/// when the point is to set one droplet aside and go on with the others.
pub fn block_alone(result: &mut ResolutionResult, names: &[DropletName], reason: BlockReason) {
    result.to_apply.retain(|name| !names.contains(name));
    for name in names {
        result.blocked.push(BlockedDroplet {
            name: name.clone(),
            reasons: vec![reason.clone()],
        });
    }
}

fn calculate_score(droplet: &Droplet, _hardware: &Hardware) -> u32 {
    let mut score = 50u32;

    score += droplet.selectors.len() as u32 * 10;

    if !droplet.excludes_when_present.is_empty() {
        score += 20;
    }

    if droplet.selectors.iter().any(|s| s.has_dmi()) {
        score += 15;
    }

    if droplet.selectors.iter().any(|s| s.has_device_id()) {
        score += 5;
    }

    score
}

fn topological_sort(droplets: &[(&Droplet, u32)]) -> Result<Vec<DropletName>, DropletError> {
    let mut in_degree: HashMap<DropletName, usize> = HashMap::new();
    let mut graph: HashMap<DropletName, Vec<DropletName>> = HashMap::new();
    let mut all_names: HashSet<DropletName> = HashSet::new();

    for (droplet, _) in droplets {
        all_names.insert(droplet.name.clone());
        in_degree.entry(droplet.name.clone()).or_insert(0);
        graph.entry(droplet.name.clone()).or_default();
    }

    for (droplet, _) in droplets {
        for required in &droplet.requires {
            if all_names.contains(required) {
                graph
                    .entry(required.clone())
                    .or_default()
                    .push(droplet.name.clone());
                *in_degree.entry(droplet.name.clone()).or_insert(0) += 1;
            }
        }
    }

    // In the order the droplets were given, never a hash order: the dry
    // run and the real install list the same steps in the same order.
    let mut queue: VecDeque<DropletName> = droplets
        .iter()
        .map(|(d, _)| &d.name)
        .filter(|name| in_degree.get(*name) == Some(&0))
        .cloned()
        .collect();

    let mut result = Vec::new();

    while let Some(name) = queue.pop_front() {
        result.push(name.clone());

        if let Some(neighbors) = graph.get(&name) {
            for neighbor in neighbors {
                if let Some(degree) = in_degree.get_mut(neighbor) {
                    *degree -= 1;
                    if *degree == 0 {
                        queue.push_back(neighbor.clone());
                    }
                }
            }
        }
    }

    if result.len() != all_names.len() {
        let mut cycle: Vec<String> = all_names
            .iter()
            .filter(|name| !result.contains(name))
            .map(|n| n.to_string())
            .collect();
        cycle.sort();
        return Err(DropletError::CircularDependency { cycle });
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::hardware::{CpuInfo, DmiInfo, Hardware, PciDevice};
    use crate::core::selector::Selector;
    use crate::core::types::{DropletVersion, PciClass, PciDeviceId, PciVendorId};

    fn mock_hardware() -> Hardware {
        Hardware {
            pci_devices: vec![
                PciDevice {
                    slot: "0000:01:00.0".to_string(),
                    vendor: PciVendorId::new("10de".to_string()).unwrap(),
                    device: PciDeviceId::new("2684".to_string()).unwrap(),
                    class: PciClass::new("0300".to_string()).unwrap(),
                },
                PciDevice {
                    slot: "0000:00:14.3".to_string(),
                    vendor: PciVendorId::new("8086".to_string()).unwrap(),
                    device: PciDeviceId::new("a0f0".to_string()).unwrap(),
                    class: PciClass::new("0280".to_string()).unwrap(),
                },
            ],
            acpi_devices: Vec::new(),
            dmi: DmiInfo {
                sys_vendor: "Dell Inc.".to_string(),
                product_name: "Precision 7560".to_string(),
                product_version: String::new(),
                product_family: String::new(),
                bios_version: "1.2.3".to_string(),
            },
            cpu: CpuInfo {
                vendor_id: "GenuineIntel".to_string(),
                family: 6,
                model: 140,
                model_name: "11th Gen Intel(R) Core(TM) i7-11850H".to_string(),
            },
        }
    }

    fn create_droplet(name: &str, vendor: &str) -> Droplet {
        Droplet {
            name: DropletName::new(name.to_string()).unwrap(),
            version: DropletVersion::new(1),
            description: format!("{} droplet", name),
            family: None,
            selectors: vec![Selector::Pci {
                vendor: PciVendorId::new(vendor.to_string()).unwrap(),
                device: None,
                class: None,
                not: false,
            }],
            requires: vec![],
            conflicts: vec![],
            provides: vec![],
            excludes_when_present: vec![],
            conditions: None,
            kernel: None,
            patches: Default::default(),
            files: Vec::new(),
            packages: Default::default(),
            scripts: Default::default(),
        }
    }

    // The order of `to_apply` is the order the droplets were
    // given, dependencies first; never a hash order, so two runs on the
    // same facts list the same steps in the same order.
    #[test]
    fn test_order_is_stable() {
        let hw = mock_hardware();
        let names: Vec<String> = (0..12).map(|i| format!("d{i:02}")).collect();
        let mut droplets: Vec<Droplet> = names.iter().map(|n| create_droplet(n, "10de")).collect();
        droplets[0].requires = vec![DropletName::new("d07".to_string()).unwrap()];
        let mut expected: Vec<String> = names[1..].to_vec();
        expected.push("d00".to_string());
        for _ in 0..8 {
            let result = resolve(&droplets, &hw, Edition::Community).unwrap();
            let got: Vec<String> = result.to_apply.iter().map(|n| n.to_string()).collect();
            assert_eq!(got, expected);
        }
    }

    #[test]
    fn test_basic_resolution() {
        let hw = mock_hardware();
        let nvidia = create_droplet("nvidia", "10de");
        let intel_wifi = create_droplet("intel-wifi", "8086");

        let result = resolve(&[nvidia, intel_wifi], &hw, Edition::Community).unwrap();
        assert_eq!(result.to_apply.len(), 2);
    }

    #[test]
    fn test_exclusion_by_more_specific() {
        let hw = mock_hardware();
        let nvidia = create_droplet("nvidia", "10de");
        let mut nvidia_rtx = create_droplet("nvidia-rtx50xx", "10de");

        nvidia_rtx.selectors.push(Selector::Pci {
            vendor: PciVendorId::new("10de".to_string()).unwrap(),
            device: Some(PciDeviceId::new("2684".to_string()).unwrap()),
            class: None,
            not: false,
        });
        nvidia_rtx.excludes_when_present = vec![DropletName::new("nvidia".to_string()).unwrap()];

        let result = resolve(&[nvidia, nvidia_rtx], &hw, Edition::Community).unwrap();
        assert_eq!(result.to_apply.len(), 1);
        assert_eq!(result.to_apply[0].as_str(), "nvidia-rtx50xx");
        assert_eq!(result.excluded.len(), 1);
        assert_eq!(result.excluded[0].name.as_str(), "nvidia");
    }

    #[test]
    fn test_explicit_conflict() {
        let hw = mock_hardware();
        let mut nvidia = create_droplet("nvidia", "10de");
        let amd = create_droplet("amd-gpu", "10de");

        nvidia.conflicts = vec![DropletName::new("amd-gpu".to_string()).unwrap()];

        let result = resolve(&[nvidia, amd], &hw, Edition::Community);
        assert!(result.is_err());
        match result {
            Err(DropletError::Conflict { a, b }) => {
                assert!(a == "nvidia" || a == "amd-gpu");
                assert!(b == "nvidia" || b == "amd-gpu");
            }
            _ => panic!("Expected conflict error"),
        }
    }

    fn found(name: &str, source: DropletSource) -> crate::core::discovery::DiscoveredDroplet {
        crate::core::discovery::DiscoveredDroplet {
            droplet: create_droplet(name, "10de"),
            path: std::path::PathBuf::from(format!("{name}/droplet.yaml")),
            source,
            access: None,
        }
    }

    fn excluded_names(result: &ResolutionResult) -> Vec<(String, ExclusionReason)> {
        result
            .excluded
            .iter()
            .map(|e| (e.name.to_string(), e.reason.clone()))
            .collect()
    }

    // A `--droplets-dir` folder read as the only source is a
    // preview and is resolved; read with the system source, it is left
    // out like a git cache. A non-matching droplet is not listed.
    #[test]
    fn test_non_system_filter_before_resolution() {
        let hw = mock_hardware();
        let alone = Discovery {
            droplets: vec![found("local", DropletSource::Dir)],
            issues: Vec::new(),
            ..Default::default()
        };
        let result = resolve_discovered(&alone, &hw, None, Edition::Community).unwrap();
        assert_eq!(result.to_apply.len(), 1);

        let mut far = found("far", DropletSource::Dir);
        far.droplet = create_droplet("far", "1002");
        let mixed = Discovery {
            droplets: vec![
                found("sys", DropletSource::System),
                found("local", DropletSource::Dir),
                far,
            ],
            issues: Vec::new(),
            ..Default::default()
        };
        let result = resolve_discovered(&mixed, &hw, None, Edition::Community).unwrap();
        let applied: Vec<_> = result.to_apply.iter().map(|n| n.to_string()).collect();
        assert_eq!(applied, vec!["sys"]);
        assert_eq!(
            excluded_names(&result),
            vec![(
                "local".to_string(),
                ExclusionReason::NonSystemSource {
                    source: "local".to_string()
                }
            )]
        );
    }

    #[test]
    fn test_missing_requirement() {
        let hw = mock_hardware();
        let mut nvidia_rtx = create_droplet("nvidia-rtx50xx", "10de");
        nvidia_rtx.requires = vec![DropletName::new("nvidia".to_string()).unwrap()];

        let result = resolve(&[nvidia_rtx], &hw, Edition::Community);
        assert!(result.is_err());
        match result {
            Err(DropletError::MissingRequirement { droplet, required }) => {
                assert_eq!(droplet, "nvidia-rtx50xx");
                assert_eq!(required, "nvidia");
            }
            _ => panic!("Expected missing requirement error"),
        }
    }

    #[test]
    fn test_topological_sort_with_dependencies() {
        let hw = mock_hardware();
        let base = create_droplet("base", "10de");
        let mut dependent = create_droplet("dependent", "10de");
        dependent.requires = vec![DropletName::new("base".to_string()).unwrap()];

        let result = resolve(&[dependent.clone(), base.clone()], &hw, Edition::Community).unwrap();
        assert_eq!(result.to_apply.len(), 2);
        assert_eq!(result.to_apply[0].as_str(), "base");
        assert_eq!(result.to_apply[1].as_str(), "dependent");
    }

    #[test]
    fn test_circular_dependency() {
        let hw = mock_hardware();
        let mut droplet_a = create_droplet("a", "10de");
        let mut droplet_b = create_droplet("b", "10de");

        droplet_a.requires = vec![DropletName::new("b".to_string()).unwrap()];
        droplet_b.requires = vec![DropletName::new("a".to_string()).unwrap()];

        let result = resolve(&[droplet_a, droplet_b], &hw, Edition::Community);
        assert!(result.is_err());
        match result {
            Err(DropletError::CircularDependency { cycle }) => {
                assert_eq!(cycle.len(), 2);
            }
            _ => panic!("Expected circular dependency error"),
        }
    }

    #[test]
    fn test_score_calculation() {
        let hw = mock_hardware();
        let mut simple = create_droplet("simple", "10de");
        let score_simple = calculate_score(&simple, &hw);
        assert_eq!(score_simple, 60); // 50 base + 10 for 1 selector

        simple.selectors.push(Selector::Dmi {
            sys_vendor: Some("Dell".to_string()),
            product_name: None,
            bios_version: None,
        });
        let score_with_dmi = calculate_score(&simple, &hw);
        assert_eq!(score_with_dmi, 85); // 50 + 20 (2 selectors) + 15 (DMI)

        simple.excludes_when_present = vec![DropletName::new("other".to_string()).unwrap()];
        let score_with_excludes = calculate_score(&simple, &hw);
        assert_eq!(score_with_excludes, 105); // 85 + 20 (excludes)
    }

    // The scores that decide the camera droplets of an IPU6, worked out from
    // the selectors of the shipped files (50 base, 10 per top-level selector
    // with an `or` counting as one, 20 for a non-empty excludes_when_present,
    // 5 for a PCI selector with a device ID outside an `or`):
    // - camera-ipu6: 50 + 10 + 20 = 80, it excludes camera-libcamera;
    // - camera-ipu6-stack: 50 + 10 = 60;
    // - camera-libcamera: 50 + 10 = 60, a PCI class and no device ID;
    // - camera-ov08x40-cvs: 50 + 3 * 10 + 20 = 100, its PCI selector is an
    //   `or` of the six IPU6 IDs, so no device-ID bonus; it excludes
    //   camera-ipu6-stack;
    // - camera-ov02e10-ivsc: 50 + 3 * 10 + 20 + 5 = 105, it excludes
    //   camera-ipu6-stack;
    // - camera-hm1092-ir and face-ipu6-hm1092: 50 + 2 * 10 = 70.
    // An exclusion needs a strictly higher score, so each excluder must beat
    // what it names, or the exclusion is lost without a word.
    #[test]
    fn test_shipped_camera_scores_let_each_excluder_win() {
        use std::path::Path;

        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../droplets");
        let hw = mock_hardware();
        let score = |name: &str| {
            let droplet = Droplet::from_yaml(&dir.join(name).join("droplet.yaml")).unwrap();
            calculate_score(&droplet, &hw)
        };
        for (name, expected) in [
            ("camera-ipu6", 80),
            ("camera-ipu6-stack", 60),
            ("camera-libcamera", 60),
            ("camera-ov08x40-cvs", 100),
            ("camera-ov02e10-ivsc", 105),
            ("camera-hm1092-ir", 70),
            ("face-ipu6-hm1092", 70),
        ] {
            assert_eq!(score(name), expected, "{name}");
        }
        for (excluder, excluded) in [
            ("camera-ipu6", "camera-libcamera"),
            ("camera-ov08x40-cvs", "camera-ipu6-stack"),
            ("camera-ov02e10-ivsc", "camera-ipu6-stack"),
        ] {
            let file = dir.join(excluder).join("droplet.yaml");
            let droplet = Droplet::from_yaml(&file).unwrap();
            let named: Vec<&str> = droplet
                .excludes_when_present
                .iter()
                .map(|n| n.as_str())
                .collect();
            assert_eq!(named, [excluded], "{excluder}");
            assert!(score(excluder) > score(excluded), "{excluder}");
        }
    }
}

#[cfg(test)]
mod system_tests {
    use super::*;
    use crate::core::droplet::{Conditions, KernelCondition, KernelSpec};
    use crate::core::system::{BootKernel, ModuleIndex};
    use crate::core::types::{ModuleName, PciVendorId};
    use std::collections::BTreeSet;

    fn hardware() -> Hardware {
        Hardware {
            pci_devices: Vec::new(),
            acpi_devices: Vec::new(),
            dmi: crate::core::hardware::DmiInfo {
                sys_vendor: String::new(),
                product_name: String::new(),
                product_version: String::new(),
                product_family: String::new(),
                bios_version: String::new(),
            },
            cpu: crate::core::hardware::CpuInfo {
                vendor_id: String::new(),
                family: 0,
                model: 0,
                model_name: String::new(),
            },
        }
    }

    /// A droplet that always matches here (no PCI device with vendor ffff).
    fn droplet(name: &str) -> Droplet {
        let yaml = format!(
            "name: {name}\nversion: 1\ndescription: \"test\"\n\
             selectors:\n  - type: pci\n    vendor: \"ffff\"\n    not: true\n"
        );
        serde_yaml::from_str(&yaml).unwrap()
    }

    fn with_min(name: &str, min: &str) -> Droplet {
        let mut d = droplet(name);
        d.conditions = Some(Conditions {
            edition: None,
            kernel: Some(KernelCondition {
                min: KernelVersion::new(min.to_string()).unwrap(),
            }),
        });
        d
    }

    fn with_module(name: &str, module: &str) -> Droplet {
        let mut d = droplet(name);
        d.kernel = Some(KernelSpec {
            modules_in_tree: vec![ModuleName::new(module.to_string()).unwrap()],
            modules_not_external: Vec::new(),
            dkms_built: None,
        });
        d
    }

    /// A droplet that always matches here and excludes `stack`, with a
    /// `kernel.dkms_built` block and no other kernel check.
    fn dkms_only(name: &str) -> Droplet {
        let yaml = format!(
            "name: {name}\nversion: 1\ndescription: \"test\"\n\
             selectors:\n  - type: pci\n    vendor: \"ffff\"\n    not: true\n\
             excludes_when_present: [stack]\n\
             kernel:\n  dkms_built:\n    series: \"7.3\"\n    modules: [ov08x40]\n"
        );
        serde_yaml::from_str(&yaml).unwrap()
    }

    fn facts(release: &str, dep: &str) -> SystemFacts {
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

    fn names(list: &[DropletName]) -> Vec<&str> {
        list.iter().map(|n| n.as_str()).collect()
    }

    // Without system facts, a droplet asking for checks is never planned.
    #[test]
    fn test_unchecked_droplet_is_excluded_without_facts() {
        let plain = droplet("plain");
        let result = resolve(
            &[plain, with_min("cam", "7.0"), with_module("mod", "usbio")],
            &hardware(),
            Edition::Community,
        )
        .unwrap();
        assert_eq!(names(&result.to_apply), ["plain"]);
        assert!(result.blocked.is_empty());
        let reasons: Vec<_> = result
            .excluded
            .iter()
            .map(|e| (e.name.as_str(), e.reason.clone()))
            .collect();
        assert_eq!(
            reasons,
            [
                ("cam", ExclusionReason::SystemNotChecked),
                ("mod", ExclusionReason::SystemNotChecked),
            ]
        );
    }

    #[test]
    fn test_kernel_too_old_is_excluded() {
        let system = facts("7.2.15-1-test", "");
        let result = resolve_with(
            &[with_min("cam", "7.3"), with_min("ok", "7.2")],
            &hardware(),
            Some(&system),
            Edition::Community,
        )
        .unwrap();
        assert_eq!(names(&result.to_apply), ["ok"]);
        assert_eq!(result.excluded.len(), 1);
        assert_eq!(
            result.excluded[0].reason,
            ExclusionReason::KernelTooOld {
                newest: Some("7.2.15-1-test".to_string()),
                min: KernelVersion::new("7.3".to_string()).unwrap(),
            }
        );
    }

    #[test]
    fn test_blocked_droplet_is_not_applied() {
        let system = facts("7.3.0-1-test", "updates/dkms/usbio.ko.zst:\n");
        let result = resolve_with(
            &[with_module("cam", "usbio"), droplet("plain")],
            &hardware(),
            Some(&system),
            Edition::Community,
        )
        .unwrap();
        assert_eq!(names(&result.to_apply), ["plain"]);
        assert!(result.excluded.is_empty());
        assert_eq!(result.blocked.len(), 1);
        assert_eq!(result.blocked[0].name.as_str(), "cam");
        assert!(matches!(
            result.blocked[0].reasons.as_slice(),
            [BlockReason::ModuleMasked { .. }]
        ));

        let free = facts("7.3.0-1-test", "kernel/drivers/usb/misc/usbio.ko.zst:\n");
        let result = resolve_with(
            &[with_module("cam", "usbio")],
            &hardware(),
            Some(&free),
            Edition::Community,
        )
        .unwrap();
        assert_eq!(names(&result.to_apply), ["cam"]);
    }

    // A droplet whose selectors do not match is never checked or reported.
    #[test]
    fn test_unmatched_droplet_is_not_checked() {
        let mut other = with_module("other", "usbio");
        other.selectors = vec![crate::core::selector::Selector::Pci {
            vendor: PciVendorId::new("10de".to_string()).unwrap(),
            device: None,
            class: None,
            not: false,
        }];
        let result = resolve(&[other], &hardware(), Edition::Community).unwrap();
        assert!(result.to_apply.is_empty());
        assert!(result.excluded.is_empty());
        assert!(result.blocked.is_empty());
    }

    // Only the droplets named leave `to_apply`, in the order they were
    // named, each blocked alone with the reason; the others and the
    // excluded list stay as they were.
    #[test]
    fn test_block_alone_moves_only_the_named_droplets() {
        let mut result = resolve(
            &[droplet("a"), droplet("b"), droplet("c")],
            &hardware(),
            Edition::Community,
        )
        .unwrap();
        assert_eq!(names(&result.to_apply), ["a", "b", "c"]);
        let aside = [
            DropletName::new("c".to_string()).unwrap(),
            DropletName::new("a".to_string()).unwrap(),
        ];
        block_alone(&mut result, &aside, BlockReason::SystemUpdateNeeded);
        assert_eq!(names(&result.to_apply), ["b"]);
        assert_eq!(
            result.blocked,
            vec![
                BlockedDroplet {
                    name: aside[0].clone(),
                    reasons: vec![BlockReason::SystemUpdateNeeded],
                },
                BlockedDroplet {
                    name: aside[1].clone(),
                    reasons: vec![BlockReason::SystemUpdateNeeded],
                },
            ]
        );
        assert!(result.excluded.is_empty());

        block_alone(&mut result, &[], BlockReason::SystemUpdateNeeded);
        assert_eq!(names(&result.to_apply), ["b"]);
        assert_eq!(result.blocked.len(), 2);
    }

    // `kernel.dkms_built` is checked once the packages are installed, never
    // in a plan, so a droplet with only that block is not held back: with no
    // kernel of its series, with unreadable kernels, or with no facts at all,
    // it stays in the resolution and excludes what it names (80 against 60).
    // A droplet held back excludes nothing, and the one it names would be
    // planned alone: the camera stack beside a sensor droplet that refuses
    // to apply without its drivers.
    #[test]
    fn test_dkms_built_alone_does_not_hold_the_excluder_back() {
        let sensor = dkms_only("sensor");
        let stack = droplet("stack");
        assert!(!sensor.needs_system_check());
        let no_series = facts("7.4.1-1-test", "");
        let unreadable = SystemFacts {
            kernels: Err("not readable".to_string()),
            packages: Ok(BTreeSet::new()),
            notes: Vec::new(),
        };
        for system in [Some(&no_series), Some(&unreadable), None] {
            let result = resolve_with(
                &[stack.clone(), sensor.clone()],
                &hardware(),
                system,
                Edition::Community,
            )
            .unwrap();
            assert_eq!(names(&result.to_apply), ["sensor"]);
            assert!(result.blocked.is_empty());
            let out: Vec<_> = result
                .excluded
                .iter()
                .map(|e| (e.name.as_str(), e.reason.clone()))
                .collect();
            assert_eq!(out, [("stack", ExclusionReason::ExcludedByMoreSpecific)]);
        }
    }

    // The OV08X40 behind the CVS bridge records with the light off on the
    // kernel's own drivers, and the camera stack does not refuse that sensor,
    // so the stack must never be planned alone there. camera-ov08x40-cvs takes
    // the six IPU6 IDs of camera-ipu6, not only 8086:7d19, and excludes
    // camera-ipu6-stack (100 against 60) on each of them. The shipped files
    // are read, the machine is built in memory.
    #[test]
    fn test_the_cvs_sensor_on_any_ipu6_id_never_gets_the_stack_alone() {
        use crate::core::hardware::{AcpiDevice, PciDevice};
        use crate::core::types::{AcpiHid, PciClass, PciDeviceId};
        use std::path::Path;

        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../droplets");
        let shipped: Vec<Droplet> = ["camera-ipu6", "camera-ipu6-stack", "camera-ov08x40-cvs"]
            .iter()
            .map(|name| {
                let file = dir.join(name).join("droplet.yaml");
                Droplet::from_yaml(&file).unwrap()
            })
            .collect();
        let node = |hid: &str| AcpiDevice {
            hid: AcpiHid::new(hid.to_string()).unwrap(),
            status: Some(15),
        };
        for id in ["7d19", "a75d", "462e", "465d", "4e19", "9a19"] {
            let mut hw = hardware();
            hw.pci_devices.push(PciDevice {
                slot: "0000:00:05.0".to_string(),
                vendor: PciVendorId::new("8086".to_string()).unwrap(),
                device: PciDeviceId::new(id.to_string()).unwrap(),
                class: PciClass::new("0480".to_string()).unwrap(),
            });
            hw.acpi_devices = vec![node("OVTI08F4"), node("INTC10E0")];
            let result = resolve_with(&shipped, &hw, None, Edition::Community).unwrap();
            assert_eq!(
                names(&result.to_apply),
                ["camera-ipu6", "camera-ov08x40-cvs"],
                "{id}"
            );
            assert!(result.blocked.is_empty(), "{id}");
            let excluded: Vec<&str> = result.excluded.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(excluded, ["camera-ipu6-stack"], "{id}");
            assert_eq!(
                result.excluded[0].reason,
                ExclusionReason::ExcludedByMoreSpecific,
                "{id}"
            );
        }
    }
}

#[cfg(test)]
mod layered_tests {
    use super::*;
    use crate::catalog::anchors::Signer;
    use crate::catalog::index::WithdrawalReason;
    use crate::core::discovery::{CatalogLayer, Trust};
    use crate::core::hardware::{CpuInfo, DmiInfo};
    use crate::core::payload::PayloadAccess;
    use std::fs::File;
    use std::path::PathBuf;

    fn hardware() -> Hardware {
        Hardware {
            pci_devices: Vec::new(),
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

    fn name_of(text: &str) -> DropletName {
        DropletName::new(text.to_string()).unwrap()
    }

    /// A droplet that always matches here (no PCI device with vendor ffff),
    /// with `extra` lines of YAML after its selector.
    fn droplet(name: &str, version: u32, extra: &str) -> Droplet {
        let yaml = format!(
            "name: {name}\nversion: {version}\ndescription: \"test\"\n\
             selectors:\n  - type: pci\n    vendor: \"ffff\"\n    not: true\n{extra}"
        );
        serde_yaml::from_str(&yaml).unwrap()
    }

    /// A copy of `droplet` from `source`, with an access that is never read.
    fn copy(droplet: Droplet, source: DropletSource) -> DiscoveredDroplet {
        let access = PayloadAccess::new(
            File::open(".").unwrap(),
            Trust::root_only(),
            "0".repeat(64),
            droplet.name.clone(),
        );
        DiscoveredDroplet {
            path: PathBuf::from(format!("{}/droplet.yaml", droplet.name)),
            droplet,
            source,
            access: Some(access),
        }
    }

    fn package(name: &str, version: u32, extra: &str) -> DiscoveredDroplet {
        copy(droplet(name, version, extra), DropletSource::System)
    }

    fn catalog(name: &str, version: u32, extra: &str) -> DiscoveredDroplet {
        copy(droplet(name, version, extra), DropletSource::Catalog)
    }

    fn withdrawn(name: &str, below: Option<u32>) -> Retained {
        Retained {
            signer: Signer::Hyprnux,
            name: name_of(name),
            below,
            reason: WithdrawalReason::Broken,
            note: None,
            replaced_by: None,
        }
    }

    /// What a merge leaves: the droplets kept, the copies of the package
    /// that gave way to a catalogue copy, and the withdrawals in force.
    fn discovery(
        droplets: Vec<DiscoveredDroplet>,
        package_copies: Vec<DiscoveredDroplet>,
        withdrawals: Vec<Retained>,
    ) -> Discovery {
        Discovery {
            droplets,
            package_copies,
            catalog: CatalogLayer {
                withdrawn: withdrawals,
                ..CatalogLayer::default()
            },
            ..Default::default()
        }
    }

    fn resolved(found: &Discovery) -> ResolutionResult {
        resolve_discovered(found, &hardware(), None, Edition::Community).unwrap()
    }

    fn names(list: &[DropletName]) -> Vec<&str> {
        list.iter().map(|n| n.as_str()).collect()
    }

    fn reasons(result: &ResolutionResult, name: &str) -> Vec<ExclusionReason> {
        let listed = result.excluded.iter().filter(|e| e.name.as_str() == name);
        listed.map(|e| e.reason.clone()).collect()
    }

    // The catalogue droplets are added after the package ones, each after
    // what it requires, whatever the order they were listed in.
    #[test]
    fn test_catalog_droplets_are_added_after_what_they_require() {
        let found = discovery(
            vec![
                package("base", 1, ""),
                catalog("top", 1, "requires: [mid]\n"),
                catalog("mid", 1, "requires: [base]\n"),
            ],
            Vec::new(),
            Vec::new(),
        );
        let result = resolved(&found);
        assert_eq!(names(&result.to_apply), ["base", "mid", "top"]);
        assert!(result.excluded.is_empty() && result.fell_back.is_empty());
    }

    // A catalogue droplet whose requirement nobody meets is dropped alone,
    // and the copy of the package of the same name stays in its place.
    #[test]
    fn test_an_unmet_requirement_drops_the_catalog_copy_alone() {
        let found = discovery(
            vec![
                package("other", 1, ""),
                catalog("cam", 2, "requires: [missing]\n"),
            ],
            vec![package("cam", 1, "")],
            Vec::new(),
        );
        let result = resolved(&found);
        assert_eq!(names(&result.to_apply), ["other", "cam"]);
        assert_eq!(
            reasons(&result, "cam"),
            vec![ExclusionReason::CatalogUnresolvable]
        );
        assert_eq!(names(&result.fell_back), ["cam"]);
        let cam = result.copy_in_force(&found, &name_of("cam")).unwrap();
        assert_eq!(cam.source, DropletSource::System);
        assert_eq!(cam.droplet.version.as_u32(), 1);

        // With no copy of the package, the droplet is simply not planned.
        let alone = discovery(
            vec![
                package("other", 1, ""),
                catalog("cam", 2, "requires: [x]\n"),
            ],
            Vec::new(),
            Vec::new(),
        );
        let result = resolved(&alone);
        assert_eq!(names(&result.to_apply), ["other"]);
        assert!(result.fell_back.is_empty());
        assert_eq!(
            reasons(&result, "cam"),
            vec![ExclusionReason::CatalogUnresolvable]
        );
    }

    // A catalogue copy that is kept takes the place of the package copy,
    // which is not the copy in force any more.
    #[test]
    fn test_a_kept_catalog_copy_takes_the_place_of_the_package_copy() {
        let found = discovery(
            vec![
                package("base", 1, ""),
                catalog("cam", 2, "requires: [base]\n"),
            ],
            vec![package("cam", 1, "")],
            Vec::new(),
        );
        let result = resolved(&found);
        assert_eq!(names(&result.to_apply), ["base", "cam"]);
        assert!(result.excluded.is_empty() && result.fell_back.is_empty());
        let cam = result.copy_in_force(&found, &name_of("cam")).unwrap();
        assert_eq!(cam.source, DropletSource::Catalog);
        assert_eq!(cam.droplet.version.as_u32(), 2);
    }

    // A conflict with a droplet that is kept, written on either side, drops
    // the catalogue droplet alone and never fails the resolution.
    #[test]
    fn test_a_conflicting_catalog_droplet_is_dropped_alone() {
        let ours = discovery(
            vec![
                package("base", 1, ""),
                catalog("new", 1, "conflicts: [base]\n"),
            ],
            Vec::new(),
            Vec::new(),
        );
        let result = resolved(&ours);
        assert_eq!(names(&result.to_apply), ["base"]);
        assert_eq!(
            reasons(&result, "new"),
            vec![ExclusionReason::CatalogUnresolvable]
        );

        let theirs = discovery(
            vec![
                package("base", 1, "conflicts: [new]\n"),
                catalog("new", 1, ""),
            ],
            Vec::new(),
            Vec::new(),
        );
        let result = resolved(&theirs);
        assert_eq!(names(&result.to_apply), ["base"]);
        assert_eq!(
            reasons(&result, "new"),
            vec![ExclusionReason::CatalogUnresolvable]
        );
    }

    // A catalogue droplet that would exclude a droplet of the package is
    // dropped; one that a more specific droplet of the package excludes is
    // left out for that reason, as the package's own droplets are.
    #[test]
    fn test_exclusion_between_catalog_and_package_droplets() {
        let found = discovery(
            vec![
                package("base", 1, ""),
                catalog("special", 1, "excludes_when_present: [base]\n"),
            ],
            Vec::new(),
            Vec::new(),
        );
        let result = resolved(&found);
        assert_eq!(names(&result.to_apply), ["base"]);
        assert_eq!(
            reasons(&result, "special"),
            vec![ExclusionReason::CatalogUnresolvable]
        );

        let found = discovery(
            vec![
                package("strong", 1, "excludes_when_present: [new]\n"),
                catalog("new", 1, ""),
            ],
            Vec::new(),
            Vec::new(),
        );
        let result = resolved(&found);
        assert_eq!(names(&result.to_apply), ["strong"]);
        assert_eq!(
            reasons(&result, "new"),
            vec![ExclusionReason::ExcludedByMoreSpecific]
        );
        assert_eq!(result.excluded[0].excluded_by, Some(name_of("strong")));
    }

    // No cycle among catalogue droplets, nor through a droplet of the
    // package, can fail the resolution: the droplets in it are dropped.
    #[test]
    fn test_a_catalog_cycle_is_never_an_error() {
        let found = discovery(
            vec![
                package("base", 1, ""),
                catalog("a", 1, "requires: [b]\n"),
                catalog("b", 1, "requires: [a]\n"),
            ],
            Vec::new(),
            Vec::new(),
        );
        let result = resolved(&found);
        assert_eq!(names(&result.to_apply), ["base"]);
        assert_eq!(
            reasons(&result, "a"),
            vec![ExclusionReason::CatalogUnresolvable]
        );
        assert_eq!(
            reasons(&result, "b"),
            vec![ExclusionReason::CatalogUnresolvable]
        );

        // The package copy of `cam` needs nothing, `d` needs `cam`, and the
        // catalogue copy of `cam` would need `d`.
        let found = discovery(
            vec![
                package("d", 1, "requires: [cam]\n"),
                catalog("cam", 2, "requires: [d]\n"),
            ],
            vec![package("cam", 1, "")],
            Vec::new(),
        );
        let result = resolved(&found);
        assert_eq!(names(&result.to_apply), ["cam", "d"]);
        assert_eq!(names(&result.fell_back), ["cam"]);
    }

    // The package and the local set can still fail whole, as before: only
    // the catalogue is spared.
    #[test]
    fn test_the_package_set_alone_may_still_fail() {
        let found = discovery(
            vec![
                package("x", 1, "conflicts: [y]\n"),
                package("y", 1, ""),
                catalog("new", 1, ""),
            ],
            Vec::new(),
            Vec::new(),
        );
        let outcome = resolve_discovered(&found, &hardware(), None, Edition::Community);
        assert!(matches!(outcome, Err(DropletError::Conflict { .. })));
    }

    // Withdrawing a droplet that four others require leaves the unrelated
    // ones planned and is no error; what requires one of the four, through
    // them, is left out too, and the droplet itself is known but not planned.
    #[test]
    fn test_a_withdrawn_droplet_takes_only_its_requirers_with_it() {
        let found = discovery(
            vec![
                package("w", 1, ""),
                package("d1", 1, "requires: [w]\n"),
                package("d2", 1, "requires: [w]\n"),
                package("d3", 1, "requires: [w]\n"),
                package("d4", 1, "requires: [w]\n"),
                package("e", 1, "requires: [d1]\n"),
                package("u", 1, ""),
            ],
            Vec::new(),
            vec![withdrawn("w", None)],
        );
        let result = resolved(&found);
        assert_eq!(names(&result.to_apply), ["u"]);
        assert_eq!(reasons(&result, "w"), vec![ExclusionReason::Withdrawn]);
        for name in ["d1", "d2", "d3", "d4", "e"] {
            let why = vec![ExclusionReason::RequiresWithdrawn];
            assert_eq!(reasons(&result, name), why, "{name}");
        }
        assert!(result.blocked.is_empty());
    }

    // A withdrawal holds back the versions below its limit only, and never
    // a droplet of a local folder the machine applies.
    #[test]
    fn test_a_withdrawal_reaches_its_versions_and_not_a_local_folder() {
        let found = discovery(
            vec![package("w", 2, ""), package("v", 1, "")],
            Vec::new(),
            vec![withdrawn("w", Some(2)), withdrawn("v", Some(2))],
        );
        let result = resolved(&found);
        assert_eq!(names(&result.to_apply), ["w"]);
        assert_eq!(reasons(&result, "v"), vec![ExclusionReason::Withdrawn]);

        let own = copy(droplet("v", 1, ""), DropletSource::Dir);
        assert!(own.is_local_applied());
        let found = discovery(vec![own], Vec::new(), vec![withdrawn("v", None)]);
        let result = resolved(&found);
        assert_eq!(names(&result.to_apply), ["v"]);
        assert!(result.excluded.is_empty());
    }

    // A catalogue droplet that requires a withdrawn one is left out for that
    // reason, and the copy of the package of the same name stays.
    #[test]
    fn test_a_catalog_droplet_requiring_a_withdrawn_one_is_left_out() {
        let found = discovery(
            vec![package("w", 1, ""), catalog("cam", 2, "requires: [w]\n")],
            vec![package("cam", 1, "")],
            vec![withdrawn("w", None)],
        );
        let result = resolved(&found);
        assert_eq!(names(&result.to_apply), ["cam"]);
        assert_eq!(
            reasons(&result, "cam"),
            vec![ExclusionReason::RequiresWithdrawn]
        );
        assert_eq!(reasons(&result, "w"), vec![ExclusionReason::Withdrawn]);
        assert_eq!(names(&result.fell_back), ["cam"]);

        // A catalogue droplet that requires that one is left out the same way.
        let found = discovery(
            vec![
                package("w", 1, ""),
                catalog("mid", 1, "requires: [w]\n"),
                catalog("top", 1, "requires: [mid]\n"),
            ],
            Vec::new(),
            vec![withdrawn("w", None)],
        );
        let result = resolved(&found);
        assert!(result.to_apply.is_empty());
        for name in ["mid", "top"] {
            let why = vec![ExclusionReason::RequiresWithdrawn];
            assert_eq!(reasons(&result, name), why, "{name}");
        }
    }

    // A fixed version from the catalogue brings back what required the
    // withdrawn one: the name is met again.
    #[test]
    fn test_a_fixed_catalog_version_meets_the_requirement_again() {
        let found = discovery(
            vec![catalog("n", 2, ""), package("d", 1, "requires: [n]\n")],
            vec![package("n", 1, "")],
            vec![withdrawn("n", Some(2))],
        );
        let result = resolved(&found);
        assert_eq!(names(&result.to_apply), ["n", "d"]);
        assert!(result.excluded.is_empty() && result.fell_back.is_empty());
    }
}

use std::collections::{HashMap, HashSet, VecDeque};

use super::discovery::{Discovery, DropletSource};
use super::droplet::Droplet;
use super::edition::Edition;
use super::hardware::Hardware;
use super::system::{self, BlockReason, SystemFacts, SystemVerdict};
use super::types::{DropletName, KernelVersion};
use crate::error::DropletError;

#[derive(Debug, Clone)]
pub struct ResolutionResult {
    pub to_apply: Vec<DropletName>,
    pub excluded: Vec<ExcludedDroplet>,
    /// Droplets that match the hardware but fail a system check.
    pub blocked: Vec<BlockedDroplet>,
    #[allow(dead_code)]
    pub warnings: Vec<String>,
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
}

/// Resolution of what discovery found, with the system-source filter first:
/// only the droplets of the system source are resolved. A droplet of a
/// git cache, or of a `--droplets-dir` folder read with the system source,
/// matching the hardware and the edition, is listed in `excluded` with
/// [`ExclusionReason::NonSystemSource`]. A `--droplets-dir` folder read as
/// the only source is a preview: its droplets are resolved, and the real
/// install never reads it ([`super::discovery::install_sources`]). A
/// `local_dirs` folder read with `local_apply` (its folder kept
/// open) is resolved like the system source.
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
    let mut left_out = Vec::new();
    for found in &discovery.droplets {
        let resolved = found.source == DropletSource::System
            || found.is_local_applied()
            || (preview && found.source == DropletSource::Dir);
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
        if !droplet.needs_system_check() {
            matching.push(droplet);
            continue;
        }
        let reason = match system.map(|facts| system::check(droplet, facts)) {
            Some(SystemVerdict::Ok) => {
                matching.push(droplet);
                continue;
            }
            Some(SystemVerdict::Blocked(reasons)) => {
                blocked.push(BlockedDroplet {
                    name: droplet.name.clone(),
                    reasons,
                });
                continue;
            }
            Some(SystemVerdict::KernelTooOld { newest, min }) => {
                ExclusionReason::KernelTooOld { newest, min }
            }
            None => ExclusionReason::SystemNotChecked,
        };
        excluded.push(ExcludedDroplet {
            name: droplet.name.clone(),
            reason,
            score: 0,
            excluded_by: None,
        });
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
    })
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

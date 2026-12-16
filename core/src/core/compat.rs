//! Whether the droplets a machine has applied still work on its kernels.
//!
//! A kernel update can leave a droplet's DKMS module unbuilt for the new
//! kernel, and the camera then fails at the next boot with nobody told. The
//! checks here read the facts the engine already reads (bootable kernels
//! and their module indexes, never the running kernel, no root needed) and
//! answer with a closed list of codes, never a path or a module name:
//! - [`dkms_compat`]: the typed twin of
//!   [`check_dkms_built`](crate::core::system::check_dkms_built), which the
//!   install keeps for its own texts;
//! - [`droplet_compat`]: every code of one applied droplet;
//! - [`rebuild_packages`]: what to reinstall so that DKMS builds again, the
//!   `*-dkms` packages only;
//! - [`repair_packages`]: whether the engine can repair a droplet whose module
//!   is not built, by reinstalling those packages and nothing else;
//! - [`runs_pacman_install`]: whether installing a droplet would run
//!   `pacman -S`, which a system with updates waiting must not allow.
//!
//! [`CompatReport`] is the document `compat.json`, which the pacman hook
//! writes next to the operation file so that Settings looks again.
//!
//! Nothing here writes, runs a process or follows a link.

use serde::{Deserialize, Serialize};

use super::droplet::{DkmsBuilt, Droplet};
use super::system::{self, BlockReason, SystemFacts, SystemVerdict};
use super::types::PackageName;
use crate::engine::operation::now;

/// The schema of `compat.json` this version writes.
pub const COMPAT_SCHEMA: u32 = 1;

/// Why an applied droplet may not work on this machine's kernels. The list
/// is closed and its order is the order of the codes in a report: a reader
/// that meets a word it does not know treats it as not repairable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompatCode {
    /// A bootable kernel of the series has no DKMS copy of a module: the
    /// build failed or has not run. Reinstalling its installed `*-dkms`
    /// packages repairs it (whether the plan has a step for a droplet is
    /// [`repair_packages`]).
    ModuleNotBuilt,
    /// No bootable kernel is of the series the DKMS package builds for. Only
    /// a new version of that package can help.
    KernelSeriesNotCovered,
    /// No bootable kernel is at least `conditions.kernel.min`.
    KernelTooOld,
    /// Modules are checked but no kernel can boot.
    NoBootKernel,
    /// The bootable kernels could not be read.
    KernelsUnreadable,
    /// The module index of a kernel could not be read.
    ModuleIndexUnreadable,
    /// A module resolves to a copy outside the kernel tree.
    ModuleMasked,
    /// A module is neither built in nor in the index.
    ModuleMissing,
    /// A copy of a module lives outside the kernel tree.
    ExternalModule,
}

impl CompatCode {
    /// The word `compat.json` and the inventory spell it with.
    pub fn as_str(self) -> &'static str {
        match self {
            CompatCode::ModuleNotBuilt => "module_not_built",
            CompatCode::KernelSeriesNotCovered => "kernel_series_not_covered",
            CompatCode::KernelTooOld => "kernel_too_old",
            CompatCode::NoBootKernel => "no_boot_kernel",
            CompatCode::KernelsUnreadable => "kernels_unreadable",
            CompatCode::ModuleIndexUnreadable => "module_index_unreadable",
            CompatCode::ModuleMasked => "module_masked",
            CompatCode::ModuleMissing => "module_missing",
            CompatCode::ExternalModule => "external_module",
        }
    }

    /// True when the engine can repair it on this machine: only a module
    /// that was not built, by reinstalling its installed `*-dkms` packages. Every other
    /// code needs a new package, another kernel or a root step outside the
    /// engine.
    pub fn is_repairable(self) -> bool {
        matches!(self, CompatCode::ModuleNotBuilt)
    }
}

/// The compatibility of one `kernel.dkms_built` on `facts`: why it is not
/// met, or `None` when every bootable kernel of the series holds a DKMS copy
/// of each module, as `ModuleIndex::external_copy` says. Where several
/// things are wrong, the first of these wins: kernels unreadable, no kernel
/// of the series, a module index unreadable, a module not built.
pub fn dkms_compat(spec: &DkmsBuilt, facts: &SystemFacts) -> Option<CompatCode> {
    let Ok(kernels) = &facts.kernels else {
        return Some(CompatCode::KernelsUnreadable);
    };
    if system::series_not_covered(spec, facts).is_some() {
        return Some(CompatCode::KernelSeriesNotCovered);
    }
    let mut not_built = false;
    for kernel in kernels {
        let Some(version) = &kernel.version else {
            continue;
        };
        if !version.in_series(&spec.series) {
            continue;
        }
        let Ok(index) = &kernel.modules else {
            return Some(CompatCode::ModuleIndexUnreadable);
        };
        not_built |= spec
            .modules
            .iter()
            .any(|module| index.external_copy(module).is_none());
    }
    not_built.then_some(CompatCode::ModuleNotBuilt)
}

/// The code of a block reason that is about the kernel or its modules, and
/// `None` for a reason about packages: `packages.absent` is a condition of
/// the install, not of a droplet that is already applied. Exhaustive on
/// purpose: a new reason in the engine must be placed here before the crate
/// compiles.
fn block_code(reason: &BlockReason) -> Option<CompatCode> {
    match reason {
        BlockReason::NoBootKernel => Some(CompatCode::NoBootKernel),
        BlockReason::KernelsUnreadable { .. } => Some(CompatCode::KernelsUnreadable),
        BlockReason::ModuleIndexUnreadable { .. } => Some(CompatCode::ModuleIndexUnreadable),
        BlockReason::ModuleMasked { .. } => Some(CompatCode::ModuleMasked),
        BlockReason::ModuleMissing { .. } => Some(CompatCode::ModuleMissing),
        BlockReason::ExternalModule { .. } => Some(CompatCode::ExternalModule),
        BlockReason::PackagePresent { .. }
        | BlockReason::PackagesUnreadable { .. }
        | BlockReason::SystemUpdateNeeded => None,
    }
}

/// Every compatibility code of `droplet`, an applied one, on `facts`:
/// those of its `kernel.dkms_built` and those of the kernel and module
/// checks of [`system::check`]. Sorted, without duplicates, empty when all
/// is well. The caller gives the droplet as shipped today.
pub fn droplet_compat(droplet: &Droplet, facts: &SystemFacts) -> Vec<CompatCode> {
    let mut codes: Vec<CompatCode> = droplet
        .kernel
        .as_ref()
        .and_then(|k| k.dkms_built.as_ref())
        .and_then(|spec| dkms_compat(spec, facts))
        .into_iter()
        .collect();
    match system::check(droplet, facts) {
        SystemVerdict::Ok => {}
        SystemVerdict::KernelTooOld { .. } => codes.push(CompatCode::KernelTooOld),
        SystemVerdict::Blocked(reasons) => codes.extend(reasons.iter().filter_map(block_code)),
    }
    codes.sort();
    codes.dedup();
    codes
}

/// The packages of `packages` whose reinstall rebuilds DKMS modules, in their
/// order: those named `*-dkms` (the Arch naming rule for a DKMS package). None
/// named so: none.
pub fn rebuild_packages(packages: &[PackageName]) -> Vec<PackageName> {
    packages
        .iter()
        .filter(|p| p.as_str().ends_with("-dkms"))
        .cloned()
        .collect()
}

/// The decision of the reinstall-only repair, taken before anything is touched:
/// the `*-dkms` packages of `droplet.packages.install` to install again, when the
/// droplet asks `kernel.dkms_built`, a bootable kernel of its series shows a module
/// not built ([`CompatCode::ModuleNotBuilt`]), the installed packages could be
/// read, there is at least one such package and every one is installed. `None`:
/// no repair step.
pub fn repair_packages(droplet: &Droplet, facts: &SystemFacts) -> Option<Vec<PackageName>> {
    let spec = droplet.kernel.as_ref()?.dkms_built.as_ref()?;
    if dkms_compat(spec, facts) != Some(CompatCode::ModuleNotBuilt) {
        return None;
    }
    let installed = facts.packages.as_ref().ok()?;
    let again = rebuild_packages(&droplet.packages.install);
    let ready = !again.is_empty() && again.iter().all(|p| installed.contains(p.as_str()));
    ready.then_some(again)
}

/// True when installing `droplet` on `facts` would run `pacman -S`: a package
/// of `packages.install` that is not installed, or a DKMS reinstall for a
/// module not built. False when the installed packages cannot be read:
/// pacman is never started then (the install and the reinstall of the
/// engine both refuse first), and the install keeps its own refusal.
pub fn runs_pacman_install(droplet: &Droplet, facts: &SystemFacts) -> bool {
    let Ok(installed) = &facts.packages else {
        return false;
    };
    let adds = droplet
        .packages
        .install
        .iter()
        .any(|name| !installed.contains(name.as_str()));
    let rebuilds = droplet
        .kernel
        .as_ref()
        .and_then(|k| k.dkms_built.as_ref())
        .is_some_and(|spec| {
            dkms_compat(spec, facts) == Some(CompatCode::ModuleNotBuilt)
                && !rebuild_packages(&droplet.packages.install).is_empty()
        });
    adds || rebuilds
}

/// One droplet of the report and why it may not work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompatEntry {
    pub name: String,
    pub compat: Vec<CompatCode>,
}

/// The document `compat.json`, schema 1. The keys are written in this
/// order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompatReport {
    pub schema: u32,
    /// RFC 3339, UTC, whole seconds, `Z`.
    pub checked_at: String,
    /// Only the droplets with at least one code.
    pub droplets: Vec<CompatEntry>,
}

impl CompatReport {
    /// A report made now. An entry with no code is left out: a droplet that
    /// works is not listed.
    pub fn new(droplets: Vec<CompatEntry>) -> Self {
        Self {
            schema: COMPAT_SCHEMA,
            checked_at: now(),
            droplets: droplets
                .into_iter()
                .filter(|entry| !entry.compat.is_empty())
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::system::{BootKernel, ModuleIndex};
    use crate::core::types::KernelVersion;
    use std::collections::BTreeSet;
    use std::path::Path;

    const DKMS: &str =
        "updates/dkms/hm1092.ko.zst: kernel/drivers/media/v4l2-core/v4l2-fwnode.ko.zst\n";
    const IN_TREE: &str = "kernel/drivers/media/i2c/hm1092.ko.zst:\n";
    /// What a droplet that has no code gives.
    const NONE: [CompatCode; 0] = [];
    const BUILT: &str = "kernel:\n  dkms_built:\n    series: \"7.3\"\n    modules: [hm1092]\n";

    fn droplet(tail: &str) -> Droplet {
        let yaml = format!(
            "name: cam\nversion: 1\ndescription: \"test\"\n\
             selectors:\n  - type: acpi\n    hid: OVTI08F4\n{tail}"
        );
        Droplet::from_yaml_str(&yaml, Path::new("droplet.yaml")).unwrap()
    }

    fn spec() -> DkmsBuilt {
        droplet(BUILT).kernel.unwrap().dkms_built.unwrap()
    }

    fn package(name: &str) -> PackageName {
        PackageName::new(name.to_string()).unwrap()
    }

    /// A bootable kernel whose `modules.dep` is `dep`; `None` is an index
    /// that cannot be read.
    fn kernel(release: &str, dep: Option<&str>) -> BootKernel {
        BootKernel {
            release: release.to_string(),
            version: KernelVersion::from_release(release),
            modules: dep
                .map(|dep| ModuleIndex::parse(release, dep, ""))
                .ok_or_else(|| "unreadable".to_string()),
        }
    }

    fn facts(kernels: Vec<BootKernel>) -> SystemFacts {
        SystemFacts {
            kernels: Ok(kernels),
            packages: Ok(BTreeSet::new()),
            notes: Vec::new(),
        }
    }

    fn unreadable_kernels() -> SystemFacts {
        SystemFacts {
            kernels: Err("too many kernels".to_string()),
            packages: Ok(BTreeSet::new()),
            notes: Vec::new(),
        }
    }

    // Each code of the DKMS check, from a fake kernel tree: built, not
    // built (an in-tree copy does not count), series not covered, a module
    // index that cannot be read, kernels that cannot be read.
    #[test]
    fn test_dkms_compat_codes() {
        let spec = spec();
        assert_eq!(
            dkms_compat(&spec, &facts(vec![kernel("7.3.6-arch1-2", Some(DKMS))])),
            None
        );
        assert_eq!(
            dkms_compat(&spec, &facts(vec![kernel("7.3.6-arch1-2", Some(""))])),
            Some(CompatCode::ModuleNotBuilt)
        );
        assert_eq!(
            dkms_compat(&spec, &facts(vec![kernel("7.3.6-arch1-2", Some(IN_TREE))])),
            Some(CompatCode::ModuleNotBuilt)
        );
        assert_eq!(
            dkms_compat(&spec, &facts(vec![kernel("7.4.1-arch1-1", Some(DKMS))])),
            Some(CompatCode::KernelSeriesNotCovered)
        );
        assert_eq!(
            dkms_compat(&spec, &facts(Vec::new())),
            Some(CompatCode::KernelSeriesNotCovered)
        );
        assert_eq!(
            dkms_compat(&spec, &facts(vec![kernel("7.3.6-arch1-2", None)])),
            Some(CompatCode::ModuleIndexUnreadable)
        );
        assert_eq!(
            dkms_compat(&spec, &unreadable_kernels()),
            Some(CompatCode::KernelsUnreadable)
        );
    }

    // A kernel of another series is not asked, and one kernel of the
    // series without the module is enough; an unreadable index wins over a
    // module not built on another kernel.
    #[test]
    fn test_dkms_compat_asks_only_the_kernels_of_the_series() {
        let spec = spec();
        let other_series = kernel("6.18.9-1-lts", Some(""));
        assert_eq!(
            dkms_compat(
                &spec,
                &facts(vec![kernel("7.3.6-arch1-2", Some(DKMS)), other_series])
            ),
            None
        );
        assert_eq!(
            dkms_compat(
                &spec,
                &facts(vec![
                    kernel("7.3.6-arch1-2", Some(DKMS)),
                    kernel("7.3.7-zen1-1-zen", Some(IN_TREE)),
                ])
            ),
            Some(CompatCode::ModuleNotBuilt)
        );
        assert_eq!(
            dkms_compat(
                &spec,
                &facts(vec![
                    kernel("7.3.6-arch1-2", Some("")),
                    kernel("7.3.7-zen1-1-zen", None),
                ])
            ),
            Some(CompatCode::ModuleIndexUnreadable)
        );
    }

    // The kernel and module codes of the checks of the droplet, and the
    // too old kernel.
    #[test]
    fn test_droplet_compat_kernel_and_module_codes() {
        let modules = droplet("kernel:\n  modules_in_tree: [hm1092]\n");
        let compat = |d: &Droplet, k: Vec<BootKernel>| droplet_compat(d, &facts(k));
        assert_eq!(
            compat(&modules, vec![kernel("7.3.6-arch1-2", Some(IN_TREE))]),
            NONE
        );
        assert_eq!(
            compat(&modules, vec![kernel("7.3.6-arch1-2", Some(DKMS))]),
            [CompatCode::ModuleMasked]
        );
        assert_eq!(
            compat(&modules, vec![kernel("7.3.6-arch1-2", Some(""))]),
            [CompatCode::ModuleMissing]
        );
        assert_eq!(compat(&modules, Vec::new()), [CompatCode::NoBootKernel]);
        assert_eq!(
            compat(&modules, vec![kernel("7.3.6-arch1-2", None)]),
            [CompatCode::ModuleIndexUnreadable]
        );
        assert_eq!(
            droplet_compat(&modules, &unreadable_kernels()),
            [CompatCode::KernelsUnreadable]
        );
        let external = droplet("kernel:\n  modules_not_external: [hm1092]\n");
        assert_eq!(
            compat(&external, vec![kernel("7.3.6-arch1-2", Some(DKMS))]),
            [CompatCode::ExternalModule]
        );
        assert_eq!(
            compat(&external, vec![kernel("7.3.6-arch1-2", Some(IN_TREE))]),
            NONE
        );
        let newer = droplet("conditions:\n  kernel:\n    min: \"7.4\"\n");
        assert_eq!(
            compat(&newer, vec![kernel("7.3.6-arch1-2", Some(""))]),
            [CompatCode::KernelTooOld]
        );
        assert_eq!(
            compat(&newer, vec![kernel("7.4.1-arch1-1", Some(""))]),
            NONE
        );
    }

    // The codes of the DKMS spec and of the module checks are joined,
    // sorted by the order of the list, each once. A droplet that asks for
    // nothing has none.
    #[test]
    fn test_droplet_compat_is_sorted_and_without_duplicates() {
        let both = droplet(
            "kernel:\n  modules_in_tree: [hm1092]\n  modules_not_external: [hm1092]\n  \
             dkms_built:\n    series: \"7.3\"\n    modules: [hm1092]\n",
        );
        assert_eq!(
            droplet_compat(&both, &facts(vec![kernel("7.3.6-arch1-2", Some(""))])),
            [CompatCode::ModuleNotBuilt, CompatCode::ModuleMissing]
        );
        assert_eq!(
            droplet_compat(&both, &facts(vec![kernel("7.3.6-arch1-2", Some(DKMS))])),
            [CompatCode::ModuleMasked, CompatCode::ExternalModule]
        );
        // Two kernels with the same trouble give the code once.
        assert_eq!(
            droplet_compat(
                &both,
                &facts(vec![
                    kernel("7.3.6-arch1-2", Some("")),
                    kernel("7.3.7-zen1-1-zen", Some("")),
                ])
            ),
            [CompatCode::ModuleNotBuilt, CompatCode::ModuleMissing]
        );
        // The same code from both sources: kernels unreadable.
        assert_eq!(
            droplet_compat(&both, &unreadable_kernels()),
            [CompatCode::KernelsUnreadable]
        );
        assert_eq!(
            droplet_compat(&droplet(""), &facts(Vec::new())),
            Vec::<CompatCode>::new()
        );
    }

    // `packages.absent` is a condition of the install: a package that is
    // present is no reason for an applied droplet to be reported.
    #[test]
    fn test_droplet_compat_leaves_packages_out() {
        let absent = droplet("packages:\n  absent: [other-dkms]\n");
        let mut present = facts(Vec::new());
        present.packages = Ok(BTreeSet::from(["other-dkms".to_string()]));
        let reason = BlockReason::PackagePresent {
            name: package("other-dkms"),
        };
        assert_eq!(
            system::check(&absent, &present),
            SystemVerdict::Blocked(vec![reason])
        );
        assert_eq!(droplet_compat(&absent, &present), NONE);
        let mut unread = facts(Vec::new());
        unread.packages = Err("database gone".to_string());
        assert!(matches!(
            system::check(&absent, &unread),
            SystemVerdict::Blocked(_)
        ));
        assert_eq!(droplet_compat(&absent, &unread), NONE);
    }

    // Only a module not built is repairable, and every code has its word,
    // which is the one serde writes; the list is in the contract's order.
    #[test]
    fn test_codes_words_order_and_repairable() {
        let all = [
            (CompatCode::ModuleNotBuilt, "module_not_built"),
            (
                CompatCode::KernelSeriesNotCovered,
                "kernel_series_not_covered",
            ),
            (CompatCode::KernelTooOld, "kernel_too_old"),
            (CompatCode::NoBootKernel, "no_boot_kernel"),
            (CompatCode::KernelsUnreadable, "kernels_unreadable"),
            (CompatCode::ModuleIndexUnreadable, "module_index_unreadable"),
            (CompatCode::ModuleMasked, "module_masked"),
            (CompatCode::ModuleMissing, "module_missing"),
            (CompatCode::ExternalModule, "external_module"),
        ];
        for (code, word) in all {
            assert_eq!(code.as_str(), word);
            assert_eq!(serde_json::to_string(&code).unwrap(), format!("\"{word}\""));
            assert_eq!(
                serde_json::from_str::<CompatCode>(&format!("\"{word}\"")).unwrap(),
                code
            );
            assert_eq!(code.is_repairable(), code == CompatCode::ModuleNotBuilt);
        }
        let mut sorted: Vec<CompatCode> = all.iter().rev().map(|(code, _)| *code).collect();
        sorted.sort();
        assert_eq!(sorted, all.map(|(code, _)| code));
        assert!(serde_json::from_str::<CompatCode>("\"package_present\"").is_err());
    }

    // The packages that rebuild: `*-dkms` names only, in the order given;
    // none named so: none, never a fallback to every package.
    #[test]
    fn test_rebuild_packages() {
        let packages = [
            package("t-stack"),
            package("t-camera-dkms"),
            package("t-firmware"),
            package("t-more-dkms"),
        ];
        assert_eq!(
            rebuild_packages(&packages),
            [package("t-camera-dkms"), package("t-more-dkms")]
        );
        let plain = [package("t-stack"), package("t-driver")];
        assert!(rebuild_packages(&plain).is_empty());
        // `skip_when_uncovered` is not a selector any more.
        let skipping = droplet(
            "packages:\n  install: [t-driver, t-stack, t-camera-dkms]\nkernel:\n  dkms_built:\n    \
             series: \"7.3\"\n    modules: [hm1092]\n    skip_when_uncovered: [t-driver]\n",
        );
        assert_eq!(
            rebuild_packages(&skipping.packages.install),
            [package("t-camera-dkms")]
        );
        assert!(rebuild_packages(&[]).is_empty());
    }

    /// A droplet that installs `install` and asks the DKMS module.
    fn stacked(install: &str) -> Droplet {
        droplet(&format!("packages:\n  install: [{install}]\n{BUILT}"))
    }

    fn with_packages(mut facts: SystemFacts, names: &[&str]) -> SystemFacts {
        facts.packages = Ok(names.iter().map(|n| n.to_string()).collect());
        facts
    }

    // The repair by reinstall: the `*-dkms` packages to install again, only
    // when the module is not built, there is one and all are installed.
    #[test]
    fn test_repair_packages() {
        let missing = || facts(vec![kernel("7.3.6-arch1-2", Some(""))]);
        let installed = |names: &[&str]| with_packages(missing(), names);
        let cam = stacked("t-stack, t-camera-dkms");
        assert_eq!(
            repair_packages(&cam, &installed(&["t-stack", "t-camera-dkms"])),
            Some(vec![package("t-camera-dkms")])
        );
        // The package is not installed.
        assert_eq!(repair_packages(&cam, &installed(&["t-stack"])), None);
        // Two `-dkms` packages, one not installed.
        let two = stacked("t-camera-dkms, t-more-dkms");
        assert_eq!(repair_packages(&two, &installed(&["t-camera-dkms"])), None);
        assert_eq!(
            repair_packages(&two, &installed(&["t-camera-dkms", "t-more-dkms"])),
            Some(vec![package("t-camera-dkms"), package("t-more-dkms")])
        );
        // No `-dkms` package.
        let plain = stacked("t-stack, t-driver");
        assert_eq!(
            repair_packages(&plain, &installed(&["t-stack", "t-driver"])),
            None
        );
        // The installed packages could not be read.
        let mut unread = missing();
        unread.packages = Err("database gone".to_string());
        assert_eq!(repair_packages(&cam, &unread), None);
        // The module is built, the series is not covered, no module asked.
        let both = ["t-stack", "t-camera-dkms"];
        let built = facts(vec![kernel("7.3.6-arch1-2", Some(DKMS))]);
        assert_eq!(repair_packages(&cam, &with_packages(built, &both)), None);
        let other = facts(vec![kernel("7.4.1-arch1-1", Some(""))]);
        assert_eq!(repair_packages(&cam, &with_packages(other, &both)), None);
        let asks_nothing = droplet("packages:\n  install: [t-camera-dkms]\n");
        assert_eq!(
            repair_packages(&asks_nothing, &installed(&["t-camera-dkms"])),
            None
        );
    }

    // The report has the keys of the document in their order, a time in
    // whole seconds, UTC, and lists only the droplets with a code.
    #[test]
    fn test_report_keys_and_words() {
        let report = CompatReport::new(vec![
            CompatEntry {
                name: "camera-ipu6".to_string(),
                compat: vec![CompatCode::ModuleNotBuilt, CompatCode::ModuleMissing],
            },
            CompatEntry {
                name: "works".to_string(),
                compat: Vec::new(),
            },
        ]);
        assert_eq!(report.schema, 1);
        assert_eq!(COMPAT_SCHEMA, 1);
        assert_eq!(report.droplets.len(), 1);
        assert!(report.checked_at.ends_with('Z'), "{}", report.checked_at);
        assert!(!report.checked_at.contains('.'), "{}", report.checked_at);
        let parsed = chrono::DateTime::parse_from_rfc3339(&report.checked_at).unwrap();
        assert_eq!(parsed.offset().local_minus_utc(), 0);

        let fixed = CompatReport {
            checked_at: "2026-12-07T09:30:00Z".to_string(),
            ..report
        };
        assert_eq!(
            serde_json::to_string(&fixed).unwrap(),
            concat!(
                r#"{"schema":1,"checked_at":"2026-12-07T09:30:00Z","droplets":["#,
                r#"{"name":"camera-ipu6","compat":["module_not_built","module_missing"]}]}"#
            )
        );
        let text = serde_json::to_string(&fixed).unwrap();
        assert_eq!(serde_json::from_str::<CompatReport>(&text).unwrap(), fixed);
        for key in ["other", "message"] {
            let changed = text.replacen('{', &format!("{{\"{key}\":null,"), 1);
            assert!(
                serde_json::from_str::<CompatReport>(&changed).is_err(),
                "{key}"
            );
        }
        let entry = text.replace("\"compat\"", "\"other\":1,\"compat\"");
        assert!(serde_json::from_str::<CompatReport>(&entry).is_err());
    }

    // A package of `packages.install` that is not installed makes the
    // install run pacman.
    #[test]
    fn test_runs_pacman_install_for_a_missing_package() {
        let adds = droplet("packages:\n  install: [libcamera, tool]\n");
        let on = with_packages(facts(Vec::new()), &["libcamera"]);
        assert!(runs_pacman_install(&adds, &on));
        let none = facts(Vec::new());
        assert!(runs_pacman_install(&adds, &none));
    }

    // With every package there, and no module to build, pacman is not
    // started.
    #[test]
    fn test_runs_pacman_install_false_when_every_package_is_installed() {
        let adds = droplet("packages:\n  install: [libcamera, tool]\n");
        let on = with_packages(facts(Vec::new()), &["libcamera", "tool", "other"]);
        assert!(!runs_pacman_install(&adds, &on));
    }

    // The packages are all there but the module is not built: the install
    // installs the DKMS package again, which is `pacman -S`.
    #[test]
    fn test_runs_pacman_install_true_for_a_dkms_module_not_built() {
        let tail = format!("{BUILT}packages:\n  install: [hm1092-dkms, tool]\n");
        let cam = droplet(&tail);
        let all = ["hm1092-dkms", "tool"];
        let unbuilt = with_packages(facts(vec![kernel("7.3.6-arch1-2", Some(IN_TREE))]), &all);
        assert!(runs_pacman_install(&cam, &unbuilt));
        let built = with_packages(facts(vec![kernel("7.3.6-arch1-2", Some(DKMS))]), &all);
        assert!(!runs_pacman_install(&cam, &built));
        // A series no kernel has is not repairable: nothing is reinstalled.
        let other = with_packages(facts(vec![kernel("7.4.1-arch1-1", Some(IN_TREE))]), &all);
        assert!(!runs_pacman_install(&cam, &other));
    }

    // A database that cannot be read keeps pacman from starting, and the
    // install refuses first: nothing is set aside for pending updates.
    #[test]
    fn test_runs_pacman_install_false_with_unreadable_packages() {
        let adds = droplet("packages:\n  install: [libcamera]\n");
        let mut unread = facts(Vec::new());
        unread.packages = Err("database gone".to_string());
        assert!(!runs_pacman_install(&adds, &unread));
        let tail = format!("{BUILT}packages:\n  install: [hm1092-dkms]\n");
        let cam = droplet(&tail);
        let mut unread = facts(vec![kernel("7.3.6-arch1-2", Some(IN_TREE))]);
        unread.packages = Err("database gone".to_string());
        assert!(!runs_pacman_install(&cam, &unread));
    }

    // Nothing to install and nothing to reinstall: no pacman.
    #[test]
    fn test_runs_pacman_install_false_without_packages_and_without_dkms() {
        let plain = facts(vec![kernel("7.3.6-arch1-2", Some(IN_TREE))]);
        assert!(!runs_pacman_install(&droplet(""), &plain));
        // A module not built, but no package that could build it.
        let cam = droplet(BUILT);
        assert!(!runs_pacman_install(&cam, &plain));
        let unbuilt = facts(vec![kernel("7.3.6-arch1-2", Some(""))]);
        assert!(!runs_pacman_install(&cam, &unbuilt));
    }
}

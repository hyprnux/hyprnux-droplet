use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use super::edition::Edition;
use super::family::Family;
use super::selector::Selector;
use super::types::{
    DropletName, DropletVersion, FileMode, KernelVersion, ModuleName, PackageName, PatchTarget,
    RelPath, SystemPath,
};
use crate::error::DropletError;

/// The format of `droplet.yaml` this engine reads. It goes up by one each
/// time a key is added to the file, at the top level or in one of its
/// blocks, so that a catalogue can say which engine a version needs: an
/// engine skips a version of a higher format instead of failing to parse it.
///
/// The rule for whoever adds a key: raise this constant in the same change.
/// The structs refuse unknown keys, so an engine that does not know the new
/// key could not read the file, and only a raised format lets it skip the
/// version first. The test `test_droplet_keys_match_the_format` fails when
/// the keys the structs accept stop matching its list for the current format.
pub const DROPLET_FORMAT: u32 = 2;

/// Most patches per droplet: its one `40-droplet-<name>.lua`.
pub const MAX_PATCHES: usize = 1;
/// Most `files:` entries per droplet.
pub const MAX_FILES: usize = 16;
/// Most package names per droplet, every list together.
pub const MAX_PACKAGES: usize = 64;
/// Most modules one `kernel.dkms_built` lists.
pub const MAX_DKMS_MODULES: usize = 16;

/// Why a droplet with `scripts:` never loads.
const SCRIPTS_REFUSED: &str = "`scripts:` is refused: a droplet never runs scripts";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Droplet {
    pub name: DropletName,
    pub version: DropletVersion,
    pub description: String,
    /// What kind of hardware the droplet is about. Optional for the engine;
    /// the closed list only, so any other word refuses the droplet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<Family>,
    pub selectors: Vec<Selector>,
    #[serde(default)]
    pub requires: Vec<DropletName>,
    #[serde(default)]
    pub conflicts: Vec<DropletName>,
    #[serde(default)]
    pub provides: Vec<String>,
    #[serde(default)]
    pub excludes_when_present: Vec<DropletName>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Conditions>,
    /// Read-only module checks on every bootable kernel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<KernelSpec>,
    /// At most one: the droplet's own `40-droplet-<name>.lua`.
    #[serde(default)]
    pub patches: BTreeMap<PatchTarget, PatchConfig>,
    /// Whole files the engine would create under the `files:` allow-list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileSpec>,
    #[serde(default)]
    pub packages: PackageSpec,
    /// Always empty: `scripts:` is refused on load in every source.
    /// The field stays until the script runner is removed.
    #[serde(default, skip_serializing, deserialize_with = "refuse_scripts")]
    pub scripts: ScriptSpec,
}

fn refuse_scripts<'de, D: Deserializer<'de>>(_: D) -> Result<ScriptSpec, D::Error> {
    Err(serde::de::Error::custom(SCRIPTS_REFUSED))
}

/// Unknown keys are refused here and in the blocks below: a typo such as
/// `kernal:` or `absnt:` must never turn a check off silently.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conditions {
    /// The closed list only: any other word refuses the droplet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edition: Option<Vec<Edition>>,
    /// Checked on the bootable kernels (`/usr/lib/modules/<release>/` with a
    /// `vmlinuz`), never on the running one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<KernelCondition>,
}

/// `conditions.kernel`: the droplet is excluded when no bootable kernel is
/// at least `min`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelCondition {
    pub min: KernelVersion,
}

/// `kernel:` module checks, read only: the engine detects, it never loads,
/// removes or rebuilds a module.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelSpec {
    /// Each must come from the kernel tree (`modules.builtin`, or under
    /// `kernel/` in `modules.dep`); a copy elsewhere (`updates/`, `extra/`)
    /// blocks the droplet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modules_in_tree: Vec<ModuleName>,
    /// Each must have no DKMS copy in `modules.dep`: outside the kernel
    /// tree, or under `kernel/` with the DKMS tree recording it installed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modules_not_external: Vec<ModuleName>,
    /// Checked by the install once the packages are in. The plan only reads
    /// it to repair a droplet the state records whole whose module is not
    /// built, by installing again its `*-dkms` packages of `packages.install`
    /// (none, or one not installed: no repair): see [`DkmsBuilt`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dkms_built: Option<DkmsBuilt>,
}

impl KernelSpec {
    /// True without plan checks. `dkms_built` runs after the install and
    /// does not count.
    pub fn is_empty(&self) -> bool {
        self.modules_in_tree.is_empty() && self.modules_not_external.is_empty()
    }
}

/// `kernel.dkms_built`: the modules the droplet's DKMS package
/// must have built once its packages are installed, on every bootable
/// kernel of `series` (the package's `BUILD_EXCLUSIVE_KERNEL`, written
/// `X.Y`), with at least one such kernel. A droplet that fails it is
/// rolled back: the packages it added are removed, it is not recorded.
/// With no bootable kernel of `series` at all, the droplet fails too (exit
/// code 20), unless `skip_when_uncovered` names the packages it can do
/// without: it is then applied with them left out and the check is not run.
/// That is for a first laying down only: a droplet the state records
/// (upgrade, downgrade, repair) keeps its old version whole.
/// A droplet the state records whole at the shipped version whose modules are
/// not built is repaired by installing again its `*-dkms` packages alone;
/// `skip_when_uncovered` is not read for that.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DkmsBuilt {
    pub series: KernelVersion,
    pub modules: Vec<ModuleName>,
    /// Packages of `packages.install` left out when no bootable kernel is
    /// of `series` (the DKMS package that has nothing to build for).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip_when_uncovered: Vec<PackageName>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchConfig {
    /// `append` only; the other modes are refused by `validate`.
    pub mode: PatchMode,
    /// Patch content, inside the droplet folder.
    pub file: RelPath,
    /// `pattern`, `start`, `end` and `comment_style` belong to the other
    /// modes: refused by `validate`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment_style: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PatchMode {
    Append,
    Prepend,
    InsertAfter,
    InsertBefore,
    ReplaceBlock,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageSpec {
    #[serde(default)]
    pub install: Vec<PackageName>,
    #[serde(default)]
    pub suggest_remove: Vec<PackageName>,
    #[serde(default)]
    pub optional: Vec<PackageName>,
    /// Packages that must not be installed (they bring back a module copy
    /// outside the kernel tree). Detected only, never removed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub absent: Vec<PackageName>,
}

impl PackageSpec {
    /// Every package name, all lists together.
    pub fn count(&self) -> usize {
        self.install.len() + self.suggest_remove.len() + self.optional.len() + self.absent.len()
    }
}

/// One `files:` entry: a whole file copied from the droplet folder to an
/// allowed target, created only.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileSpec {
    pub source: RelPath,
    pub target: SystemPath,
    #[serde(default)]
    pub mode: FileMode,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_apply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_apply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_remove: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_remove: Option<String>,
}

impl Droplet {
    pub fn from_yaml(path: &Path) -> Result<Self, DropletError> {
        let content = std::fs::read_to_string(path).map_err(DropletError::Io)?;
        Self::from_yaml_str(&content, path)
    }

    /// Parses and validates a droplet already read from `path`.
    pub fn from_yaml_str(content: &str, path: &Path) -> Result<Self, DropletError> {
        let droplet: Droplet =
            serde_yaml::from_str(content).map_err(|e| DropletError::YamlParse {
                path: path.to_path_buf(),
                source: e,
            })?;

        droplet.validate()?;
        Ok(droplet)
    }

    pub fn validate(&self) -> Result<(), DropletError> {
        if self.selectors.is_empty() {
            return Err(DropletError::HardwareDetection(
                "selectors cannot be empty".to_string(),
            ));
        }

        if self.patches.len() > MAX_PATCHES {
            return Err(self.invalid(format!("more than {MAX_PATCHES} patch")));
        }
        for (target, config) in &self.patches {
            if target.droplet_name() != self.name.as_str() {
                return Err(self.invalid(format!(
                    "patch target {target} is not this droplet's own patch file {}",
                    PatchTarget::for_droplet(&self.name)
                )));
            }
            if config.mode != PatchMode::Append {
                return Err(self.invalid("patch mode must be append".to_string()));
            }
            if config.pattern.is_some()
                || config.start.is_some()
                || config.end.is_some()
                || config.comment_style.is_some()
            {
                return Err(self.invalid(
                    "pattern, start, end and comment_style are refused in a patch".to_string(),
                ));
            }
        }

        if self.files.len() > MAX_FILES {
            return Err(self.invalid(format!("more than {MAX_FILES} files")));
        }
        let mut targets = HashSet::new();
        for file in &self.files {
            if !targets.insert(file.target.as_str()) {
                return Err(self.invalid(format!("files target {} listed twice", file.target)));
            }
        }

        if self.packages.count() > MAX_PACKAGES {
            return Err(self.invalid(format!("more than {MAX_PACKAGES} package names")));
        }

        if let Some(built) = self.kernel.as_ref().and_then(|k| k.dkms_built.as_ref()) {
            if !built.series.is_series() {
                return Err(self.invalid(format!(
                    "kernel.dkms_built.series {} is not a kernel series (X.Y)",
                    built.series.as_str()
                )));
            }
            if built.modules.is_empty() || built.modules.len() > MAX_DKMS_MODULES {
                return Err(self.invalid(format!(
                    "kernel.dkms_built.modules must list 1 to {MAX_DKMS_MODULES} modules"
                )));
            }
            if let Some(name) = built
                .skip_when_uncovered
                .iter()
                .find(|name| !self.packages.install.contains(name))
            {
                return Err(self.invalid(format!(
                    "kernel.dkms_built.skip_when_uncovered {name} is not in packages.install"
                )));
            }
        }

        Ok(())
    }

    fn invalid(&self, reason: String) -> DropletError {
        DropletError::InvalidDroplet {
            droplet: self.name.to_string(),
            reason,
        }
    }

    /// The kernel condition, if any.
    pub fn kernel_min(&self) -> Option<&KernelVersion> {
        self.conditions
            .as_ref()
            .and_then(|c| c.kernel.as_ref())
            .map(|k| &k.min)
    }

    /// True when the droplet asks for checks on the installed system
    /// (kernel version, modules, absent packages): it can only be planned
    /// once those facts have been read.
    pub fn needs_system_check(&self) -> bool {
        self.kernel_min().is_some()
            || self.kernel.as_ref().is_some_and(|k| !k.is_empty())
            || !self.packages.absent.is_empty()
    }

    /// True without `conditions.edition`, else when `edition` is listed.
    pub fn matches_edition(&self, edition: Edition) -> bool {
        if let Some(conditions) = &self.conditions {
            if let Some(editions) = &conditions.edition {
                return editions.contains(&edition);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The keys the structs accept at the place `yaml` reaches with a key
    /// that does not exist, sorted. Serde names them in the error it gives for
    /// that key, so a field added to a struct shows up here by itself.
    fn accepted_keys(yaml: &str) -> Vec<String> {
        let error = serde_yaml::from_str::<Droplet>(yaml)
            .unwrap_err()
            .to_string();
        // The quoted words are the key that was refused, then the accepted ones.
        let mut keys: Vec<String> = error
            .split('`')
            .skip(1)
            .step_by(2)
            .skip(1)
            .map(str::to_string)
            .collect();
        keys.sort();
        keys
    }

    // The keys of `droplet.yaml` are those of format 2. A key added without
    // raising `DROPLET_FORMAT` fails here, because an older engine would then
    // refuse the whole file instead of skipping its version; raising the
    // format fails the first line, and the list of the new format is then
    // written beside this one, keeping this one for the engines that read it.
    // Format 2 added the `family` selector rule, which these lists do not
    // reach: no block of the file gained a key, so the lists match format 1.
    #[test]
    fn test_droplet_keys_match_the_format() {
        assert_eq!(DROPLET_FORMAT, 2, "write the key lists of the new format");
        let cases: [(&str, &str, &[&str]); 7] = [
            (
                "the top level",
                "zzz: 1\n",
                &[
                    "conditions",
                    "conflicts",
                    "description",
                    "excludes_when_present",
                    "family",
                    "files",
                    "kernel",
                    "name",
                    "packages",
                    "patches",
                    "provides",
                    "requires",
                    "scripts",
                    "selectors",
                    "version",
                ],
            ),
            (
                "conditions",
                "conditions:\n  zzz: 1\n",
                &["edition", "kernel"],
            ),
            (
                "conditions.kernel",
                "conditions:\n  kernel:\n    zzz: 1\n",
                &["min"],
            ),
            (
                "kernel",
                "kernel:\n  zzz: 1\n",
                &["dkms_built", "modules_in_tree", "modules_not_external"],
            ),
            (
                "kernel.dkms_built",
                "kernel:\n  dkms_built:\n    zzz: 1\n",
                &["modules", "series", "skip_when_uncovered"],
            ),
            (
                "files",
                "files:\n  - zzz: 1\n",
                &["mode", "source", "target"],
            ),
            (
                "packages",
                "packages:\n  zzz: 1\n",
                &["absent", "install", "optional", "suggest_remove"],
            ),
        ];
        for (place, yaml, expected) in cases {
            assert_eq!(
                accepted_keys(yaml),
                expected,
                "the keys of {place} changed: raise DROPLET_FORMAT and update this list"
            );
        }
    }

    #[test]
    fn test_parse_nvidia_droplet() {
        let yaml = r#"
name: nvidia
version: 2
description: "NVIDIA GPU support"
selectors:
  - type: pci
    vendor: "10de"
requires: []
conflicts: [amd-gpu]
provides: [discrete-gpu]
excludes_when_present: []
patches:
  /etc/hyprnux/hyprland.d/40-droplet-nvidia.lua:
    mode: append
    file: patches/hyprland.lua
packages:
  install:
    - nvidia-dkms
    - nvidia-utils
  suggest_remove:
    - nouveau-fw
  optional:
    - nvtop
"#;
        let droplet = Droplet::from_yaml_str(yaml, Path::new("droplet.yaml")).unwrap();
        assert_eq!(droplet.name.as_str(), "nvidia");
        assert_eq!(droplet.version.as_u32(), 2);
        assert_eq!(droplet.conflicts.len(), 1);
        assert_eq!(droplet.packages.install.len(), 2);
        let (target, config) = droplet.patches.iter().next().unwrap();
        assert_eq!(target.droplet_name(), "nvidia");
        assert_eq!(config.file.as_str(), "patches/hyprland.lua");
    }

    // Only `append` loads: insert-after (pattern or not) is refused.
    #[test]
    fn test_patch_mode_validation() {
        let yaml = r#"
name: test
version: 1
description: "Test"
selectors:
  - type: pci
    vendor: "10de"
patches:
  /etc/hyprnux/hyprland.d/40-droplet-test.lua:
    mode: insert-after
    file: test.patch
"#;
        let droplet: Droplet = serde_yaml::from_str(yaml).unwrap();
        assert!(droplet.validate().is_err());
        assert!(Droplet::from_yaml_str(yaml, Path::new("droplet.yaml")).is_err());
    }

    #[test]
    fn test_edition_conditions() {
        let yaml = r#"
name: test
version: 1
description: "Test"
selectors:
  - type: pci
    vendor: "10de"
conditions:
  edition: [pro, enterprise]
"#;
        let droplet: Droplet = serde_yaml::from_str(yaml).unwrap();
        assert!(droplet.matches_edition(Edition::Pro));
        assert!(droplet.matches_edition(Edition::Enterprise));
        assert!(!droplet.matches_edition(Edition::Community));
    }
}

#[cfg(test)]
mod kernel_schema_tests {
    use super::*;

    const HEAD: &str = "name: cam\nversion: 1\ndescription: \"test\"\n\
                        selectors:\n  - type: acpi\n    hid: OVTI08F4\n";

    fn parse(tail: &str) -> Result<Droplet, DropletError> {
        Droplet::from_yaml_str(&format!("{HEAD}{tail}"), Path::new("droplet.yaml"))
    }

    // kernel.dkms_built loads and is no plan check.
    #[test]
    fn test_dkms_built_parses_and_is_no_plan_check() {
        let droplet = parse(
            "kernel:\n  dkms_built:\n    series: \"7.3\"\n    modules: [ov08x40, intel_cvs]\n",
        )
        .unwrap();
        let kernel = droplet.kernel.as_ref().unwrap();
        let built = kernel.dkms_built.as_ref().unwrap();
        assert_eq!(built.series.as_str(), "7.3");
        assert_eq!(built.modules.len(), 2);
        assert!(kernel.is_empty());
        assert!(!droplet.needs_system_check());
    }

    // skip_when_uncovered names packages of packages.install.
    #[test]
    fn test_dkms_built_skip_when_uncovered() {
        let tail = |skip: &str| {
            format!(
                "packages:\n  install: [t-dkms, t-stack]\nkernel:\n  dkms_built:\n    \
                 series: \"7.3\"\n    modules: [ov08x40]\n    skip_when_uncovered: {skip}\n"
            )
        };
        let droplet = parse(&tail("[t-dkms]")).unwrap();
        let built = droplet.kernel.unwrap().dkms_built.unwrap();
        assert_eq!(built.skip_when_uncovered.len(), 1);
        assert!(parse(&tail("[t-other]")).is_err());
        let none = parse(&tail("[]")).unwrap();
        assert!(none
            .kernel
            .unwrap()
            .dkms_built
            .unwrap()
            .skip_when_uncovered
            .is_empty());
    }

    // A series that is not X.Y, an empty module list, a missing
    // key, an unknown key or a file name is refused on load.
    #[test]
    fn test_dkms_built_bad_shapes_refused() {
        for tail in [
            "kernel:\n  dkms_built:\n    series: \"7.3.4\"\n    modules: [hm1092]\n",
            "kernel:\n  dkms_built:\n    series: \"7.3-rc1\"\n    modules: [hm1092]\n",
            "kernel:\n  dkms_built:\n    series: \"7\"\n    modules: [hm1092]\n",
            "kernel:\n  dkms_built:\n    series: \"7.3\"\n    modules: []\n",
            "kernel:\n  dkms_built:\n    modules: [hm1092]\n",
            "kernel:\n  dkms_built:\n    series: \"7.3\"\n",
            "kernel:\n  dkms_built:\n    series: \"7.3\"\n    modules: [hm1092]\n    kernels: [x]\n",
            "kernel:\n  dkms_built:\n    series: \"7.3\"\n    modules: [\"hm1092.ko\"]\n",
        ] {
            assert!(parse(tail).is_err(), "{tail}");
        }
    }

    #[test]
    fn test_kernel_fields_parse() {
        let droplet = parse(
            "conditions:\n  kernel:\n    min: \"6.19.8\"\n\
             kernel:\n  modules_in_tree: [ov08x40, usbio, gpio-usbio, i2c_usbio]\n\
             \x20 modules_not_external: [intel_ipu6_psys]\n\
             packages:\n  install: [libcamera]\n  absent: [example-camera-dkms]\n",
        )
        .unwrap();

        assert_eq!(droplet.kernel_min().unwrap().as_str(), "6.19.8");
        let kernel = droplet.kernel.as_ref().unwrap();
        let in_tree: Vec<_> = kernel.modules_in_tree.iter().map(|m| m.as_str()).collect();
        assert_eq!(in_tree, ["ov08x40", "usbio", "gpio_usbio", "i2c_usbio"]);
        assert_eq!(kernel.modules_not_external[0].as_str(), "intel_ipu6_psys");
        assert_eq!(droplet.packages.absent[0].as_str(), "example-camera-dkms");
        assert!(droplet.needs_system_check());
    }

    // `conditions.edition` takes the closed list only; `core` (the
    // old name of community) and any other word refuse the droplet.
    #[test]
    fn test_unknown_edition_in_conditions_refused() {
        for bad in ["core", "Pro", "x"] {
            let result = parse(&format!("conditions:\n  edition: [{bad}]\n"));
            assert!(result.is_err(), "{bad} accepted");
        }
        let droplet = parse("conditions:\n  edition: [community, pro, enterprise]\n").unwrap();
        assert!(droplet.matches_edition(Edition::Enterprise));
    }

    #[test]
    fn test_without_kernel_fields_no_system_check() {
        let droplet = parse("conditions:\n  edition: [community]\n").unwrap();
        assert!(droplet.kernel_min().is_none());
        assert!(droplet.kernel.is_none());
        assert!(!droplet.needs_system_check());
        // An empty `kernel:` block asks for nothing.
        let empty = parse("kernel: {}\n").unwrap();
        assert!(!empty.needs_system_check());
    }

    #[test]
    fn test_each_check_alone_needs_system_facts() {
        for tail in [
            "conditions:\n  kernel:\n    min: \"7.0\"\n",
            "kernel:\n  modules_in_tree: [ov08x40]\n",
            "kernel:\n  modules_not_external: [intel_ipu6_psys]\n",
            "packages:\n  absent: [example-camera-dkms]\n",
        ] {
            assert!(parse(tail).unwrap().needs_system_check(), "{tail}");
        }
    }

    // Unknown fields in the new blocks are refused (a typo never turns a
    // check off silently).
    #[test]
    fn test_kernel_blocks_refuse_unknown_fields() {
        for tail in [
            "kernel:\n  modules_in_tre: [ov08x40]\n",
            "kernel:\n  modules_in_tree: [ov08x40]\n  blacklist: [x]\n",
            "conditions:\n  kernel:\n    min: \"7.0\"\n    max: \"8.0\"\n",
            "conditions:\n  kernel:\n    minimum: \"7.0\"\n",
        ] {
            assert!(parse(tail).is_err(), "{tail}");
        }
    }

    // A typo in `conditions`, `packages`, `files` or a patch is refused,
    // and the message names the key (else `conditions.kernal` or
    // `packages.absnt` would drop the system check without a word).
    // `scripts:` itself is refused whatever it holds (load_rules_tests).
    #[test]
    fn test_typo_in_any_block_refused_with_key_named() {
        for (tail, key) in [
            ("conditions:\n  kernal:\n    min: \"6.19.8\"\n", "kernal"),
            ("conditions:\n  editions: [pro]\n", "editions"),
            ("packages:\n  absnt: [example-camera-dkms]\n", "absnt"),
            ("packages:\n  remove: [nouveau]\n", "remove"),
            (
                "files:\n  - source: files/x.yaml\n    target: /etc/libcamera/ipa/x.yaml\n    \
                 mod: \"0644\"\n",
                "mod",
            ),
            (
                "patches:\n  /etc/hyprnux/hyprland.d/40-droplet-cam.lua:\n    mode: append\n    \
                 file: patches/hyprland.lua\n    comment: \"//\"\n",
                "comment",
            ),
        ] {
            let err = parse(tail).unwrap_err().to_string();
            assert!(err.contains(&format!("unknown field `{key}`")), "{err}");
        }
    }

    #[test]
    fn test_invalid_kernel_values_refused() {
        for tail in [
            "conditions:\n  kernel:\n    min: \"7.2.15-arch1-1\"\n",
            "conditions:\n  kernel:\n    min: \"latest\"\n",
            "conditions:\n  kernel: {}\n",
            "kernel:\n  modules_in_tree: [OV08X40]\n",
            "kernel:\n  modules_in_tree: [\"../ov08x40\"]\n",
            "kernel:\n  modules_not_external: [\"intel_ipu6_psys.ko\"]\n",
            "kernel:\n  modules_in_tree: ov08x40\n",
            "packages:\n  absent: [\"-Rdd\"]\n",
            "packages:\n  absent: [\"foo bar\"]\n",
        ] {
            assert!(parse(tail).is_err(), "{tail}");
        }
    }

    #[test]
    fn test_kernel_fields_round_trip() {
        let droplet = parse(
            "conditions:\n  kernel:\n    min: \"7.3-rc2\"\n\
             kernel:\n  modules_in_tree: [gpio-usbio]\n\
             packages:\n  absent: [example-camera-dkms]\n",
        )
        .unwrap();
        let yaml = serde_yaml::to_string(&droplet).unwrap();
        let again = Droplet::from_yaml_str(&yaml, Path::new("droplet.yaml")).unwrap();
        assert_eq!(again.kernel_min(), droplet.kernel_min());
        assert_eq!(
            again.kernel.unwrap().modules_in_tree[0].as_str(),
            "gpio_usbio"
        );
        assert_eq!(again.packages.absent, droplet.packages.absent);
    }
}

/// Load-time rules: names, patch targets, payload
/// paths, `files:` entries, refused `scripts:` and bounds. Loading only
/// parses: nothing here opens a payload or a target.
#[cfg(test)]
mod load_rules_tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    const SELECTORS: &str = "selectors:\n  - type: pci\n    vendor: \"8086\"\n";

    fn head(name: &str) -> String {
        format!("name: {name}\nversion: 1\ndescription: \"test\"\n{SELECTORS}")
    }

    fn parse(yaml: &str) -> Result<Droplet, DropletError> {
        Droplet::from_yaml_str(yaml, Path::new("droplet.yaml"))
    }

    /// A droplet `name` with one patch on the YAML-quoted `key`.
    fn with_patch(name: &str, key: &str, body: &str) -> String {
        format!(
            "{}patches:\n  \"{key}\":\n    file: patches/x.lua\n{body}",
            head(name)
        )
    }

    fn fixtures(dir: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests")
            .join(dir)
    }

    /// `<dir>/<case>/droplet.yaml` for every case folder, sorted.
    fn cases(dir: &str) -> Vec<(String, PathBuf)> {
        let mut found = Vec::new();
        for entry in fs::read_dir(fixtures(dir)).unwrap() {
            let entry = entry.unwrap();
            let file = entry.path().join("droplet.yaml");
            if file.is_file() {
                found.push((entry.file_name().to_string_lossy().into_owned(), file));
            }
        }
        found.sort();
        found
    }

    // Every patch key but the droplet's own 40-droplet file is
    // refused on load, and only `append` loads.
    #[test]
    fn test_patch_targets_outside_the_allow_list_refused() {
        for key in [
            "hyprland.conf",
            "./x.lua",
            "../x.lua",
            "etc/hyprnux/hyprland.d/40-droplet-t.lua",
            "~/x.lua",
            "",
            "/etc/hyprnux//hyprland.d/40-droplet-t.lua",
            "/etc/hyprnux/hyprland.d/./40-droplet-t.lua",
            "/etc/hyprnux/hyprland.d/../droplets/state.yaml",
            "/etc/hyprnux/hyprland.d/",
            "/etc/hyprnux/hyprland.d/40-droplet-t\\0.lua",
            "/etc/sudoers",
            "/etc/hyprnux/droplets/state.yaml",
            "/etc/hyprnux/droplets/repos.yaml",
            "/etc/hyprnux/droplets/catalog.toml",
            "/etc/modprobe.d/x.conf",
            "/etc/udev/rules.d/x.rules",
            "/etc/libcamera/ipa/simple/x.yaml",
            "/etc/hyprnux/hyprland.d/sous/40-droplet-t.lua",
            "/etc/hyprnux/hyprland.d/40-droplet-autre.lua",
            "/etc/hyprnux/hyprland.d/80-admin.lua",
            "/etc/hyprnux/hyprland.d/40-droplet-t.lua/",
            "/etc/hyprnux/hyprland.d/40-droplet-t.conf",
            "/etc/hyprnux/hyprland.d/40-droplet-T.lua",
        ] {
            assert!(
                parse(&with_patch("t", key, "    mode: append\n")).is_err(),
                "patch target {key:?} should be refused"
            );
        }

        let own = "/etc/hyprnux/hyprland.d/40-droplet-t.lua";
        let droplet = parse(&with_patch("t", own, "    mode: append\n")).unwrap();
        assert_eq!(droplet.patches.len(), 1);

        // Only `append`; the fields of the other modes are refused too.
        for body in [
            "    mode: prepend\n",
            "    mode: insert-after\n    pattern: \"x\"\n",
            "    mode: insert-before\n    pattern: \"x\"\n",
            "    mode: replace-block\n    start: \"a\"\n    end: \"b\"\n",
            "    mode: append\n    pattern: \"x\"\n",
            "    mode: append\n    start: \"a\"\n    end: \"b\"\n",
            "    mode: append\n    comment_style: \"#\"\n",
        ] {
            assert!(
                parse(&with_patch("t", own, body)).is_err(),
                "patch body {body:?} should be refused"
            );
        }
    }

    // An absolute `file:` used to load, and the real
    // install joined it to the droplet folder, which keeps the absolute
    // path: a file outside the droplet ended up in the target.
    #[test]
    fn test_patch_file_outside_the_droplet_refused_on_load() {
        let tmp = tempfile::tempdir().unwrap();
        let droplet_dir = tmp.path().join("droplet");
        fs::create_dir(&droplet_dir).unwrap();
        let outside = tmp.path().join("outside.txt");
        fs::write(&outside, "OUTSIDE-CONTENT\n").unwrap();
        let own = "/etc/hyprnux/hyprland.d/40-droplet-t.lua";
        let yaml = format!(
            "{}patches:\n  \"{own}\":\n    mode: append\n    file: \"{}\"\n",
            head("t"),
            outside.display()
        );

        if let Ok(droplet) = parse(&yaml) {
            // What `cmd_install` does with it (actions.rs): join, read,
            // then patch with these bytes. Shown only while the load still
            // accepts it.
            let (_, config) = droplet.patches.iter().next().unwrap();
            let read_from = droplet_dir.join(&config.file);
            panic!(
                "absolute file: loaded; the patch content is read from {}:\n{}",
                read_from.display(),
                fs::read_to_string(&read_from).unwrap()
            );
        }

        for file in [
            "/etc/shadow",
            "../outside.txt",
            "patches/../../outside.txt",
            "./patches/x.lua",
            "patches//x.lua",
            "patches/",
            "",
            ".hidden.lua",
            "patches/x lua",
        ] {
            let yaml = format!(
                "{}patches:\n  \"{own}\":\n    mode: append\n    file: \"{file}\"\n",
                head("t")
            );
            assert!(parse(&yaml).is_err(), "file {file:?} should be refused");
        }
    }

    // The droplet name enters a root path: one ASCII shape only, on
    // deserialization, in `name:` and in every list of names.
    #[test]
    fn test_droplet_names_validated_on_load() {
        let long = "a".repeat(65);
        for name in [
            "../x",
            "a/b",
            "é",
            "Nvidia",
            "a.b",
            "-a",
            "_a",
            long.as_str(),
            "",
        ] {
            let yaml = format!("name: \"{name}\"\nversion: 1\ndescription: \"test\"\n{SELECTORS}");
            assert!(parse(&yaml).is_err(), "name {name:?} should be refused");
        }
        for list in ["requires", "conflicts", "excludes_when_present"] {
            let yaml = format!("{}{list}: [\"Nvidia\"]\n", head("t"));
            assert!(parse(&yaml).is_err(), "{list}: Nvidia should be refused");
        }
        let max = "a".repeat(64);
        for name in ["intel-ipu6-camera", "intel_wifi", "0a", max.as_str()] {
            assert_eq!(parse(&head(name)).unwrap().name.as_str(), name);
        }
    }

    // Load part: a package name never reads as a pacman option.
    #[test]
    fn test_package_names_validated_on_load() {
        for list in ["install", "suggest_remove", "optional"] {
            for bad in ["--overwrite=*", "-dd", "a b", "A", ""] {
                let yaml = format!("{}packages:\n  {list}: [\"{bad}\"]\n", head("t"));
                assert!(parse(&yaml).is_err(), "{list}: {bad:?} should be refused");
            }
        }
        let droplet = parse(&format!(
            "{}packages:\n  install: [libcamera]\n  suggest_remove: [nouveau-fw]\n  \
             optional: [nvtop]\n",
            head("t")
        ))
        .unwrap();
        assert_eq!(droplet.packages.install[0].as_str(), "libcamera");
        assert_eq!(droplet.packages.suggest_remove[0].as_str(), "nouveau-fw");
        assert_eq!(droplet.packages.optional[0].as_str(), "nvtop");
    }

    // Load part: `scripts:` is refused, whatever it holds.
    #[test]
    fn test_scripts_refused_on_load() {
        for tail in [
            "scripts:\n  post_apply: scripts/post-apply.sh\n",
            "scripts:\n  pre_remove: scripts/x.sh\n",
            "scripts: {}\n",
        ] {
            let err = parse(&format!("{}{tail}", head("t")))
                .err()
                .unwrap_or_else(|| panic!("{tail:?} should be refused"))
                .to_string();
            assert!(err.contains("scripts"), "{err}");
        }
    }

    // `files:` loads under the two allowed
    // folders only; the one sub-folder under /etc/libcamera/ipa/ follows
    // the file name rule (no `.`, `..` or empty part, never two levels).
    #[test]
    fn test_files_sub_folder_follows_the_name_rule() {
        let entry = |target: &str| {
            format!(
                "{}files:\n  - source: files/x.yaml\n    target: \"{target}\"\n",
                head("t")
            )
        };
        for target in [
            "/etc/libcamera/ipa/simple/ov08x40.yaml",
            "/etc/libcamera/ipa/ov08x40.yaml",
        ] {
            if let Err(e) = parse(&entry(target)) {
                panic!("{target} should load: {e}");
            }
        }
        for target in [
            "/etc/libcamera/ipa/./x.yaml",
            "/etc/libcamera/ipa/../x.yaml",
            "/etc/libcamera/ipa//x.yaml",
            "/etc/libcamera/ipa/a/b/x.yaml",
            "/etc/libcamera/ipa/.hidden/x.yaml",
            "/etc/libcamera/ipa/-a/x.yaml",
            "/etc/libcamera/ipa/a b/x.yaml",
        ] {
            assert!(
                parse(&entry(target)).is_err(),
                "{target:?} should be refused"
            );
        }
    }

    // On load: `files:` target, source and mode.
    #[test]
    fn test_files_entries_validated_on_load() {
        let entry = |source: &str, target: &str, mode: &str| {
            format!(
                "{}files:\n  - source: \"{source}\"\n    target: \"{target}\"\n{mode}",
                head("t")
            )
        };
        let wp = "/etc/wireplumber/wireplumber.conf.d/50-camera.conf";
        for mode in ["    mode: \"0640\"\n", "    mode: \"0600\"\n", ""] {
            if let Err(e) = parse(&entry("files/50-camera.conf", wp, mode)) {
                panic!("{mode:?} should load: {e}");
            }
        }

        for target in [
            "/etc/udev/rules.d/x.rules",
            "/etc/hyprnux/droplets/x.yaml",
            "/etc/hyprnux/hyprland.d/40-droplet-t.lua",
            "/etc/libcamera/ipa/x.conf",
            "/etc/libcamera/ipa/simple/x.yml",
            "/etc/wireplumber/wireplumber.conf.d/x.yaml",
            "/etc/wireplumber/wireplumber.conf.d/sub/x.conf",
            "/etc/wireplumber/x.conf",
            "etc/libcamera/ipa/x.yaml",
            "/etc/libcamera/ipa/.yaml",
            "/etc/libcamera/ipa/x.yaml/",
            "",
        ] {
            assert!(
                parse(&entry("files/x.yaml", target, "")).is_err(),
                "target {target:?} should be refused"
            );
        }
        for source in [
            "/etc/shadow",
            "../x.yaml",
            "files/../x.yaml",
            "files//x.yaml",
            "",
        ] {
            assert!(
                parse(&entry(source, "/etc/libcamera/ipa/x.yaml", "")).is_err(),
                "source {source:?} should be refused"
            );
        }
        for mode in [
            "    mode: \"0666\"\n",
            "    mode: \"0755\"\n",
            "    mode: \"04644\"\n",
            "    mode: \"644\"\n",
            "    mode: 0666\n",
            "    mode: 420\n",
        ] {
            assert!(
                parse(&entry("files/x.yaml", "/etc/libcamera/ipa/x.yaml", mode)).is_err(),
                "{mode:?} should be refused"
            );
        }
        // The same target twice, or an unknown key, is refused.
        let twice = format!(
            "{}files:\n  - source: files/a.yaml\n    target: /etc/libcamera/ipa/x.yaml\n  \
             - source: files/b.yaml\n    target: /etc/libcamera/ipa/x.yaml\n",
            head("t")
        );
        assert!(parse(&twice).is_err());
        let unknown = format!(
            "{}files:\n  - source: files/a.yaml\n    target: /etc/libcamera/ipa/x.yaml\n    \
             owner: root\n",
            head("t")
        );
        assert!(parse(&unknown).is_err());
    }

    // On load: 16 files and 64 package names at most.
    #[test]
    fn test_bounds_refused_on_load() {
        let files = |n: usize| {
            let mut yaml = format!("{}files:\n", head("t"));
            for i in 0..n {
                yaml.push_str(&format!(
                    "  - source: files/{i}.yaml\n    target: /etc/libcamera/ipa/{i}.yaml\n"
                ));
            }
            yaml
        };
        if let Err(e) = parse(&files(16)) {
            panic!("16 files should load: {e}");
        }
        assert!(parse(&files(17)).is_err());

        let packages = |n: usize| {
            let names: Vec<String> = (0..n).map(|i| format!("p{i}")).collect();
            format!(
                "{}packages:\n  install: [{}]\n",
                head("t"),
                names.join(", ")
            )
        };
        assert_eq!(parse(&packages(64)).unwrap().packages.install.len(), 64);
        assert!(parse(&packages(65)).is_err());
        // The bound counts every list together.
        let split = format!(
            "{}packages:\n  install: [{}]\n  optional: [extra]\n",
            head("t"),
            (0..64)
                .map(|i| format!("p{i}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        assert!(parse(&split).is_err());
    }

    // Every fixture under tests/fixtures loads, its patch targets are
    // in the allow-list; every case under tests/fixtures-invalid is refused
    // with its own reason.
    #[test]
    fn test_fixtures_load_and_invalid_fixtures_refused() {
        let valid = cases("fixtures");
        assert!(valid.len() >= 3, "{valid:?}");
        for (case, file) in &valid {
            let droplet =
                Droplet::from_yaml(file).unwrap_or_else(|e| panic!("fixture {case}: {e}"));
            for target in droplet.patches.keys() {
                assert!(
                    target
                        .as_str()
                        .starts_with("/etc/hyprnux/hyprland.d/40-droplet-"),
                    "fixture {case}: patch target {target:?}"
                );
            }
        }

        let expected = [
            ("file-absolute", "Invalid relative path"),
            ("file-dotdot", "Invalid relative path"),
            ("files-bad-mode", "Invalid file mode"),
            ("files-outside-allow-list", "Invalid system path"),
            ("files-sub-folder-dotdot", "Invalid system path"),
            ("key-dotdot", "Invalid patch target"),
            ("key-other-droplet", "own patch file"),
            ("key-relative", "Invalid patch target"),
            ("mode-prepend", "append"),
            ("name-upper-case", "Invalid droplet name"),
            ("package-option", "Invalid package name"),
            ("scripts", "scripts"),
        ];
        let invalid = cases("fixtures-invalid");
        let found: Vec<&str> = invalid.iter().map(|(case, _)| case.as_str()).collect();
        let named: Vec<&str> = expected.iter().map(|(case, _)| *case).collect();
        assert_eq!(found, named, "every invalid fixture has its reason here");
        for ((case, file), (_, reason)) in invalid.iter().zip(expected) {
            match Droplet::from_yaml(file) {
                Ok(_) => panic!("invalid fixture {case} loaded"),
                Err(e) => {
                    let text = e.to_string();
                    assert!(text.contains(reason), "{case}: {text}");
                }
            }
        }
    }

    // Every `.lua` patch of a fixture, wrapped in the
    // patcher markers, parses with /usr/bin/luac -p. A missing luac fails.
    #[test]
    fn test_fixture_lua_patches_parse_with_luac() {
        let tmp = tempfile::tempdir().unwrap();
        let mut checked = 0;
        for (case, file) in cases("fixtures") {
            let droplet = Droplet::from_yaml(&file).unwrap();
            let dir = file.parent().unwrap();
            for (target, config) in &droplet.patches {
                if !target.as_str().ends_with(".lua") {
                    continue;
                }
                let content = fs::read_to_string(dir.join(&config.file)).unwrap();
                let name = droplet.name.as_str();
                let wrapped = format!(
                    "-- >>> DROPLET:{name}:BEGIN\n{}\n-- <<< DROPLET:{name}:END\n",
                    content.trim()
                );
                let lua = tmp.path().join(format!("{case}.lua"));
                fs::write(&lua, wrapped).unwrap();
                let out = Command::new("/usr/bin/luac")
                    .arg("-p")
                    .arg(&lua)
                    .env_clear()
                    .env("PATH", "/usr/bin")
                    .current_dir(tmp.path())
                    .stdin(Stdio::null())
                    .output()
                    .unwrap_or_else(|e| panic!("/usr/bin/luac not run: {e}"));
                let mut errors = String::from_utf8_lossy(&out.stderr).into_owned();
                errors.truncate(64 * 1024);
                assert!(out.status.success(), "{case}: luac -p failed: {errors}");
                checked += 1;
            }
        }
        assert!(checked >= 1, "no .lua patch found in the fixtures");
    }
}

#[cfg(test)]
mod family_tests {
    use super::*;

    fn parse(extra: &str) -> Result<Droplet, DropletError> {
        let yaml = format!(
            "name: test\nversion: 1\ndescription: \"test\"\n{extra}\
             selectors:\n  - type: pci\n    vendor: \"8086\"\n"
        );
        Droplet::from_yaml_str(&yaml, Path::new("droplet.yaml"))
    }

    // A known word loads, no key gives `None`, and a word outside the
    // closed list refuses the droplet with the key named.
    #[test]
    fn test_family_key_accepted_unknown_refused() {
        let camera = parse("family: camera\n").unwrap();
        assert_eq!(camera.family, Some(Family::Camera));
        assert_eq!(parse("").unwrap().family, None);

        let text = parse("family: scanner\n").unwrap_err().to_string();
        assert!(text.contains("scanner"), "{text}");
        assert!(parse("family: Camera\n").is_err());
    }

    // The engine and the droplets ship in the same package, so every
    // shipped droplet states its family.
    #[test]
    fn test_shipped_droplets_declare_a_family() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../droplets");
        let mut seen = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let file = entry.unwrap().path().join("droplet.yaml");
            if !file.is_file() {
                continue;
            }
            let droplet = Droplet::from_yaml(&file).unwrap_or_else(|e| panic!("{file:?}: {e}"));
            assert!(droplet.family.is_some(), "{}", droplet.name.as_str());
            seen += 1;
        }
        assert!(seen >= 6, "only {seen} shipped droplets found");
    }

    // The list of withdrawals ships beside the droplets and is read by the
    // engine's own parser, so a typo in it would leave a withdrawal off. It
    // must agree with the folders: a replacement that does not ship would be
    // refused when the catalogue is built, and a droplet that is withdrawn and
    // still ships would be offered and held back in the same breath.
    #[test]
    fn test_shipped_withdrawals_agree_with_the_droplet_folders() {
        use crate::catalog::build::{WithdrawnFile, WITHDRAWN_FILE_NAME};
        use crate::catalog::index::note_is_valid;

        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../droplets");
        let file = dir.join(WITHDRAWN_FILE_NAME);
        let text = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{file:?}: {e}"));
        let list = WithdrawnFile::parse(&text).unwrap_or_else(|e| panic!("{file:?}: {e}"));
        let ships = |name: &DropletName| dir.join(name.as_str()).join("droplet.yaml").is_file();
        let entries = list.entries();
        for entry in entries {
            let name = entry.name.as_str();
            assert!(!ships(&entry.name), "{name} is withdrawn and still ships");
            if let Some(better) = &entry.replaced_by {
                assert!(
                    ships(better),
                    "{name} is replaced by {better}, which does not ship"
                );
                assert!(
                    entries.iter().all(|other| other.name != *better),
                    "{name} is replaced by {better}, which is withdrawn too"
                );
            }
            if let Some(note) = &entry.note {
                assert!(
                    note_is_valid(note),
                    "the note of {name} is not a valid note"
                );
            }
        }
        // A droplet has one withdrawal: the index refuses a name listed twice.
        list.into_sorted()
            .unwrap_or_else(|e| panic!("{file:?}: {e}"));
    }
}

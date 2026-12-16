use colored::Colorize;
use hyprnux_droplet_core::core::discovery::Discovery;
use hyprnux_droplet_core::core::droplet::Droplet;
use hyprnux_droplet_core::core::hardware::Hardware;
use hyprnux_droplet_core::core::resolver::{self, ResolutionResult};
use hyprnux_droplet_core::engine::state::State;
use hyprnux_droplet_core::repo::config::RepoConfig;

use super::sources::{print_issues, ReadOptions};

/// `status --json`. Device counts only: no DMI (vendor, product, BIOS) and
/// no CPU, which name the machine.
fn status_json(hardware: &Hardware, state: &State) -> serde_json::Value {
    serde_json::json!({
        "hardware": {
            "pci_devices": hardware.pci_devices.len(),
            "acpi_devices": hardware.acpi_devices.len(),
        },
        "applied_droplets": state.applied_droplets.iter().map(|d| {
            serde_json::json!({
                "name": d.name.as_str(),
                "version": d.version,
                "applied_at": d.applied_at,
                "patches": d.patches.len(),
                "packages": d.packages_added.len() + d.packages_listed.len(),
                "packages_added": d.packages_added.len(),
            })
        }).collect::<Vec<_>>(),
    })
}

/// `status` as text, with the same content as [`status_json`].
fn status_lines(hardware: &Hardware, state: &State) -> Vec<String> {
    let mut lines = vec![
        "Hardware Information".bold().to_string(),
        format!("  PCI Devices: {}", hardware.pci_devices.len()),
        format!("  ACPI Devices: {}", hardware.acpi_devices.len()),
        String::new(),
        "Applied Droplets".bold().to_string(),
    ];
    if state.applied_droplets.is_empty() {
        lines.push("  None".to_string());
    }
    for droplet in &state.applied_droplets {
        lines.push(format!(
            "  {} v{}",
            droplet.name.as_str().green(),
            droplet.version
        ));
        lines.push(format!(
            "    Applied: {}",
            droplet.applied_at.format("%Y-%m-%d %H:%M:%S")
        ));
        lines.push(format!(
            "    Patches: {}, Packages: {} ({} added by install)",
            droplet.patches.len(),
            droplet.packages_added.len() + droplet.packages_listed.len(),
            droplet.packages_added.len()
        ));
    }
    lines
}

/// What `status` says, once, when `repos.yaml` still lists repositories: they
/// are not read any more. On the error stream, so that `--json` stays clean.
const LEGACY_REPOS_NOTE: &str =
    "Git repositories listed in repos.yaml are no longer used; you can remove them.";

/// The note for `config`, or `None` when it lists no repository.
fn legacy_repos_note(config: &RepoConfig) -> Option<&'static str> {
    config.has_legacy_repos().then_some(LEGACY_REPOS_NOTE)
}

pub fn cmd_status(json: bool) -> anyhow::Result<()> {
    let hardware = Hardware::detect()?;
    let state = State::load()?;
    // A file that cannot be read gives no note: `status` never fails for it.
    if let Some(note) = RepoConfig::load().ok().as_ref().and_then(legacy_repos_note) {
        eprintln!("{} {}", "!".yellow(), note);
    }

    if json {
        let output = status_json(&hardware, &state);
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        for line in status_lines(&hardware, &state) {
            println!("{line}");
        }
    }

    Ok(())
}

/// Droplets shown by `list`, with the label of their source.
fn list_rows<'a>(
    discovery: &'a Discovery,
    hardware: Option<&Hardware>,
) -> Vec<(String, &'a Droplet)> {
    discovery
        .droplets
        .iter()
        .filter(|d| match hardware {
            Some(hw) => d.droplet.selectors.iter().all(|s| s.matches(hw)),
            None => true,
        })
        // A local droplet `install` applies says so (the GUI
        // shows the same label).
        .map(|d| (d.list_label(), &d.droplet))
        .collect()
}

pub fn cmd_list(matching: bool, json: bool, read: &ReadOptions) -> anyhow::Result<()> {
    let hardware = if matching {
        Some(read.hardware()?)
    } else {
        None
    };
    // A list is never refused for lack of an edition or of a readable state:
    // without them it only shows no droplet of the catalogue.
    let applied = read.state().map(|s| s.applied_droplets).unwrap_or_default();
    let (discovery, _) = read.discover_with_catalog(read.edition().ok(), &applied)?;
    print_issues(&discovery);
    let all_droplets = list_rows(&discovery, hardware.as_ref());

    if json {
        let output: Vec<_> = all_droplets
            .iter()
            .map(|(repo, d)| {
                serde_json::json!({
                    "name": d.name.as_str(),
                    "version": d.version,
                    "description": d.description,
                    "repository": repo,
                    "selectors": d.selectors.len(),
                    "patches": d.patches.len(),
                    "packages": d.packages.install.len(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!(
            "{}",
            format!("Available Droplets ({})", all_droplets.len()).bold()
        );
        for (repo, droplet) in all_droplets {
            println!(
                "  {} v{} [{}]",
                droplet.name.as_str().green(),
                droplet.version,
                repo.cyan()
            );
            println!("    {}", droplet.description);
        }
    }

    Ok(())
}

/// One line per blocked droplet, then one per reason with its remedy.
pub(super) fn blocked_lines(result: &ResolutionResult) -> Vec<String> {
    let mut lines = Vec::new();
    for blocked in &result.blocked {
        lines.push(blocked.name.to_string());
        for reason in &blocked.reasons {
            lines.push(format!("  ✗ {reason}"));
            if let Some(remedy) = reason.remedy() {
                lines.push(format!("    remedy: {remedy}"));
            }
        }
    }
    lines
}

/// True when a selected or blocked droplet checks kernel modules: the boot
/// image (initramfs) can still carry another copy, and it is only read
/// with root (`check-compat`). A plan never calls it free.
pub(super) fn boot_image_unchecked(result: &ResolutionResult, droplets: &[Droplet]) -> bool {
    result
        .to_apply
        .iter()
        .chain(result.blocked.iter().map(|b| &b.name))
        .filter_map(|name| droplets.iter().find(|d| &d.name == name))
        .any(|d| d.kernel.as_ref().is_some_and(|k| !k.is_empty()))
}

pub(super) fn plan_json(result: &ResolutionResult, droplets: &[Droplet]) -> serde_json::Value {
    serde_json::json!({
        "selected": result.to_apply.iter().map(|n| n.as_str()).collect::<Vec<_>>(),
        "excluded": result.excluded.iter().map(|ex| {
            serde_json::json!({
                "name": ex.name.as_str(),
                "reason": format!("{:?}", ex.reason),
            })
        }).collect::<Vec<_>>(),
        "blocked": result.blocked.iter().map(|b| {
            serde_json::json!({
                "name": b.name.as_str(),
                "reasons": b.reasons.iter().map(|r| {
                    serde_json::json!({ "reason": r.to_string(), "remedy": r.remedy() })
                }).collect::<Vec<_>>(),
            })
        }).collect::<Vec<_>>(),
        "boot_image": if boot_image_unchecked(result, droplets) {
            "not-checked"
        } else {
            "not-needed"
        },
    })
}

/// One line per `packages.install` name for `plan --verbose`: « already
/// installed » (never asked of pacman) or « to install ».
pub(super) fn package_lines(
    droplet: &Droplet,
    system: &hyprnux_droplet_core::core::system::SystemFacts,
) -> Vec<String> {
    droplet
        .packages
        .install
        .iter()
        .map(|p| match &system.packages {
            Ok(installed) if installed.contains(p.as_str()) => {
                format!("{p}: already installed")
            }
            Ok(_) => format!("{p}: to install"),
            Err(_) => format!("{p}: to install (installed packages not readable)"),
        })
        .collect()
}

pub fn cmd_plan(verbose: bool, json: bool, read: &ReadOptions) -> anyhow::Result<()> {
    let hardware = read.hardware()?;
    let system = read.system_facts();
    let edition = read.edition()?;
    let applied = read.state().map(|s| s.applied_droplets).unwrap_or_default();
    let (discovery, _) = read.discover_with_catalog(Some(edition), &applied)?;
    print_issues(&discovery);
    for note in &system.notes {
        eprintln!("{} {}", "!".yellow(), note);
    }

    // A non-system droplet is listed excluded, never selected.
    let result = resolver::resolve_discovered(&discovery, &hardware, Some(&system), edition)?;
    // The copies the resolution was made of: a catalogue copy that was not
    // kept is the package's copy here.
    let all_droplets: Vec<Droplet> = result
        .copies_in_force(&discovery)
        .map(|found| found.droplet.clone())
        .collect();

    let selected_droplets: Vec<_> = result
        .to_apply
        .iter()
        .filter_map(|name| all_droplets.iter().find(|d| &d.name == name))
        .collect();

    if json {
        let output = plan_json(&result, &all_droplets);
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!(
            "{}",
            format!("Installation Plan ({})", selected_droplets.len()).bold()
        );
        for droplet in &selected_droplets {
            // The copy that wins its name: system, local or catalogue.
            let source = result
                .copy_in_force(&discovery, &droplet.name)
                .map(|d| d.source.label())
                .unwrap_or_default();
            println!(
                "  {} v{} [{}]",
                droplet.name.as_str().green(),
                droplet.version,
                source.cyan()
            );
            if verbose {
                println!("    Description: {}", droplet.description);
                println!("    Patches: {}", droplet.patches.len());
                println!("    Packages: {}", droplet.packages.install.len());
                for line in package_lines(droplet, &system) {
                    println!("      {line}");
                }
                if !droplet.requires.is_empty() {
                    println!("    Requires: {:?}", droplet.requires);
                }
            }
        }

        if !result.excluded.is_empty() {
            println!();
            println!("{}", format!("Excluded ({})", result.excluded.len()).bold());
            for ex in &result.excluded {
                println!("  {} - {:?}", ex.name.as_str().yellow(), ex.reason);
            }
        }

        if !result.blocked.is_empty() {
            println!();
            println!(
                "{}",
                format!("Blocked ({})", result.blocked.len()).red().bold()
            );
            for line in blocked_lines(&result) {
                println!("  {line}");
            }
        }

        if boot_image_unchecked(&result, &all_droplets) {
            println!();
            println!("Boot image (initramfs): not checked (read with root by check-compat)");
        }
    }

    Ok(())
}

/// Errors and warnings reported by `validate`. Every discovery error fails
/// it; warnings (links not followed, copies shadowed) do not.
fn validate_report(discovery: &Discovery) -> (Vec<String>, Vec<String>) {
    let errors = discovery.errors().map(|i| i.to_string()).collect();
    let warnings = discovery.warnings().map(|i| i.to_string()).collect();
    (errors, warnings)
}

pub fn cmd_validate(json: bool, read: &ReadOptions) -> anyhow::Result<()> {
    let discovery = read.discover()?;
    let (errors, warnings) = validate_report(&discovery);

    if json {
        let output = serde_json::json!({
            "valid": errors.is_empty(),
            "errors": errors,
            "warnings": warnings,
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        if errors.is_empty() && warnings.is_empty() {
            println!("{}", "✓ All droplets are valid".green());
        } else {
            if !errors.is_empty() {
                println!("{}", format!("Errors ({})", errors.len()).red().bold());
                for error in &errors {
                    println!("  {}", error.red());
                }
            }
            if !warnings.is_empty() {
                println!(
                    "{}",
                    format!("Warnings ({})", warnings.len()).yellow().bold()
                );
                for warning in &warnings {
                    println!("  {}", warning.yellow());
                }
            }
        }
    }

    if !errors.is_empty() {
        std::process::exit(1);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyprnux_droplet_core::core::discovery::{Issue, IssueKind};
    use hyprnux_droplet_core::core::edition::Edition;
    use std::path::{Path, PathBuf};

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/fixtures")
            .join(name)
    }

    /// `--droplets-dir` on the camera droplet, `--sysroot` on the sysfs
    /// fixture that carries its PCI and ACPI IDs.
    fn camera_options() -> ReadOptions {
        ReadOptions {
            droplets_dir: Some(fixture("droplets-ipu6")),
            sysroot: Some(fixture("sysfs-ipu6")),
        }
    }

    /// Every object key of `value`, at any depth.
    fn all_keys(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, inner) in map {
                    out.push(key.clone());
                    all_keys(inner, out);
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(|v| all_keys(v, out)),
            _ => {}
        }
    }

    // `status`, text and JSON, says nothing of DMI or CPU
    #[test]
    fn test_status_hides_dmi_and_cpu() {
        use hyprnux_droplet_core::core::hardware::{CpuInfo, DmiInfo};
        use hyprnux_droplet_core::core::types::DropletName;
        use hyprnux_droplet_core::engine::state::AppliedDroplet;

        let mut hw = Hardware::detect_from(&fixture("sysfs-ipu6")).unwrap();
        hw.dmi = DmiInfo {
            sys_vendor: "Example Vendor".to_string(),
            product_name: "Example Product 1".to_string(),
            product_version: "Example Laptop 1".to_string(),
            product_family: "Example Family".to_string(),
            bios_version: "X.Y.Z".to_string(),
        };
        hw.cpu = CpuInfo {
            vendor_id: "ExampleCpuVendor".to_string(),
            family: 6,
            model: 1,
            model_name: "Example CPU Model".to_string(),
        };
        let mut state = State::new();
        state.add_droplet(AppliedDroplet {
            name: DropletName::new("intel-ipu6-camera".to_string()).unwrap(),
            version: 1,
            applied_at: chrono::Utc::now(),
            patches: Vec::new(),
            packages_added: Vec::new(),
            packages_listed: vec![hyprnux_droplet_core::core::types::PackageName::new(
                "libcamera".to_string(),
            )
            .unwrap()],
            repo: "official".to_string(),
            source_sha256: None,
            files: Vec::new(),
            dirs: Vec::new(),
            status: Default::default(),
            run: String::new(),
        });
        let markers = [
            "Example Vendor",
            "Example Product 1",
            "Example Laptop 1",
            "Example Family",
            "X.Y.Z",
            "ExampleCpuVendor",
            "Example CPU Model",
        ];

        let json = status_json(&hw, &state);
        let mut keys = Vec::new();
        all_keys(&json, &mut keys);
        for key in [
            "dmi",
            "cpu",
            "sys_vendor",
            "product_name",
            "product_version",
            "product_family",
            "bios_version",
            "vendor_id",
            "model_name",
        ] {
            assert!(!keys.iter().any(|k| k == key), "{key} in {keys:?}");
        }
        let flat = json.to_string();
        for marker in markers {
            assert!(!flat.contains(marker), "{marker} in {flat}");
        }
        assert_eq!(json["hardware"]["pci_devices"], 1);
        assert_eq!(json["hardware"]["acpi_devices"], 4);
        assert_eq!(json["applied_droplets"][0]["name"], "intel-ipu6-camera");

        let text = status_lines(&hw, &state).join("\n");
        for marker in markers.into_iter().chain(["System:", "CPU:"]) {
            assert!(!text.contains(marker), "{marker} in {text}");
        }
        assert!(text.contains("PCI Devices: 1"), "{text}");
        assert!(text.contains("ACPI Devices: 4"), "{text}");
        assert!(text.contains("intel-ipu6-camera"), "{text}");
        assert!(!status_lines(&hw, &State::new())
            .join("\n")
            .contains("System:"));
    }

    // `inventory` names the maker and the model (the user reads their own
    // computer in Settings) but, like `status`, never the BIOS or the CPU
    #[test]
    fn test_inventory_gives_model_not_bios_or_cpu() {
        use super::super::inventory::inventory_lines;
        use hyprnux_droplet_core::core::devices::DeviceScan;
        use hyprnux_droplet_core::core::hardware::{CpuInfo, DmiInfo};
        use hyprnux_droplet_core::core::inventory::assemble;
        use hyprnux_droplet_core::core::system::{SystemFacts, SystemUpdates};

        let hw = Hardware {
            pci_devices: Vec::new(),
            acpi_devices: Vec::new(),
            fingerprint_reader: false,
            dmi: DmiInfo {
                sys_vendor: "Example Vendor".to_string(),
                product_name: "Example Product 1".to_string(),
                product_version: "Example Laptop 1".to_string(),
                product_family: "Example Family".to_string(),
                bios_version: "X.Y.Z".to_string(),
            },
            cpu: CpuInfo {
                vendor_id: "ExampleCpuVendor".to_string(),
                family: 6,
                model: 1,
                model_name: "Example CPU Model".to_string(),
            },
        };
        let system = SystemFacts {
            kernels: Ok(Vec::new()),
            packages: Ok(Default::default()),
            notes: Vec::new(),
        };
        let inventory = assemble(
            Edition::Community,
            &hw,
            &DeviceScan::default(),
            &Discovery::default(),
            &system,
            &State::new(),
            SystemUpdates::Unknown,
        );
        let hidden = ["X.Y.Z", "ExampleCpuVendor", "Example CPU Model"];

        let json = serde_json::to_value(&inventory).unwrap();
        assert_eq!(json["machine"]["vendor"], "Example Vendor");
        assert_eq!(json["machine"]["model"], "Example Product 1");
        let mut keys = Vec::new();
        all_keys(&json, &mut keys);
        for key in [
            "bios_version",
            "cpu",
            "vendor_id",
            "model_name",
            "dmi",
            "sys_vendor",
            "product_name",
        ] {
            assert!(!keys.iter().any(|k| k == key), "{key} in {keys:?}");
        }
        let flat = json.to_string();
        for marker in hidden {
            assert!(!flat.contains(marker), "{marker} in {flat}");
        }

        let text = inventory_lines(&inventory).join("\n");
        assert!(text.contains("Example Vendor"), "{text}");
        assert!(text.contains("Example Product 1"), "{text}");
        for marker in hidden {
            assert!(!text.contains(marker), "{marker} in {text}");
        }
    }

    // List
    #[test]
    fn test_list_reads_droplets_dir() {
        let read = camera_options();
        let discovery = read.discover().unwrap();
        let hw = read.hardware().unwrap();

        let all: Vec<_> = list_rows(&discovery, None)
            .into_iter()
            .map(|(label, d)| (label, d.name.to_string()))
            .collect();
        assert_eq!(
            all,
            vec![("local".to_string(), "intel-ipu6-camera".to_string())]
        );
        assert_eq!(list_rows(&discovery, Some(&hw)).len(), 1);
        // A tree without the camera IDs: nothing matches.
        let bare = Hardware::detect_from(&fixture("droplets-ipu6")).unwrap();
        assert!(bare.pci_devices.is_empty() && bare.acpi_devices.is_empty());
        assert!(list_rows(&discovery, Some(&bare)).is_empty());
    }

    // Plan, with the kernel and package checks read under --sysroot
    #[test]
    fn test_plan_reads_droplets_dir() {
        let read = camera_options();
        let discovery = read.discover().unwrap();
        let droplets = discovery.to_droplets();
        let system = read.system_facts();
        let result = resolver::resolve_with(
            &droplets,
            &read.hardware().unwrap(),
            Some(&system),
            Edition::Community,
        )
        .unwrap();
        let planned: Vec<_> = result.to_apply.iter().map(|n| n.to_string()).collect();
        assert_eq!(planned, vec!["intel-ipu6-camera"]);

        // The camera droplet checks modules: the boot image is « not
        // checked », never « free ».
        let json = plan_json(&result, &droplets);
        assert_eq!(json["selected"][0], "intel-ipu6-camera");
        assert_eq!(json["boot_image"], "not-checked");
        assert_eq!(json["blocked"], serde_json::json!([]));
    }

    // CLI side: a blocked droplet is shown with its remedy
    #[test]
    fn test_plan_shows_blocked_droplet_and_remedy() {
        use hyprnux_droplet_core::core::resolver::BlockedDroplet;
        use hyprnux_droplet_core::core::system::BlockReason;
        use hyprnux_droplet_core::core::types::{DropletName, ModuleName};

        let read = camera_options();
        let discovery = read.discover().unwrap();
        let droplets = discovery.to_droplets();
        let result = ResolutionResult {
            to_apply: Vec::new(),
            excluded: Vec::new(),
            blocked: vec![BlockedDroplet {
                name: DropletName::new("intel-ipu6-camera".to_string()).unwrap(),
                reasons: vec![BlockReason::ModuleMasked {
                    kernel: "7.2.15-1-test".to_string(),
                    module: ModuleName::new("ov08x40".to_string()).unwrap(),
                    path: "updates/dkms/ov08x40.ko.zst".to_string(),
                }],
            }],
            warnings: Vec::new(),
            fell_back: Vec::new(),
        };

        let lines = blocked_lines(&result);
        assert_eq!(lines[0], "intel-ipu6-camera");
        assert!(
            lines[1].contains("updates/dkms/ov08x40.ko.zst"),
            "{lines:?}"
        );
        assert!(lines[2].starts_with("    remedy: "), "{lines:?}");
        assert!(lines[2].contains("depmod"), "{lines:?}");

        let json = plan_json(&result, &droplets);
        assert_eq!(json["boot_image"], "not-checked");
        assert_eq!(json["blocked"][0]["name"], "intel-ipu6-camera");
        assert!(json["blocked"][0]["reasons"][0]["remedy"]
            .as_str()
            .unwrap()
            .contains("DKMS"));
    }

    // Without system facts the camera droplet is never planned; a plan with
    // no module check needs no boot image.
    #[test]
    fn test_plan_without_facts_never_selects_checked_droplet() {
        let read = camera_options();
        let discovery = read.discover().unwrap();
        let droplets = discovery.to_droplets();
        let result =
            resolver::resolve(&droplets, &read.hardware().unwrap(), Edition::Community).unwrap();
        assert!(result.to_apply.is_empty());
        let json = plan_json(&result, &droplets);
        assert_eq!(json["excluded"][0]["reason"], "SystemNotChecked");
        assert_eq!(json["boot_image"], "not-needed");
    }

    // Validate finds nothing wrong in the camera droplet folder
    #[test]
    fn test_validate_camera_folder_is_clean() {
        let read = camera_options();
        let discovery = read.discover().unwrap();
        let (errors, warnings) = validate_report(&discovery);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// The droplets this package ships (`droplets/`, installed in
    /// /usr/share/hyprnux/droplets), read with the sysfs fixture `sysroot`.
    fn shipped_options(sysroot: &str) -> ReadOptions {
        ReadOptions {
            droplets_dir: Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../droplets")),
            sysroot: Some(fixture(sysroot)),
        }
    }

    /// Names planned on the fixture `sysroot`, with its system facts read.
    fn shipped_plan(sysroot: &str) -> Vec<String> {
        let read = shipped_options(sysroot);
        let discovery = read.discover().unwrap();
        let result = resolver::resolve_with(
            &discovery.to_droplets(),
            &read.hardware().unwrap(),
            Some(&read.system_facts()),
            Edition::Community,
        )
        .unwrap();
        result.to_apply.iter().map(|n| n.to_string()).collect()
    }

    // Every shipped droplet loads by discovery, without any issue, and
    // validate finds nothing wrong in the folder.
    #[test]
    fn test_shipped_droplets_all_load() {
        let read = shipped_options("sysfs-ipu6-cvs");
        let dir = read.droplets_dir.clone().unwrap();
        let mut folders: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_type().unwrap().is_dir())
            .map(|entry| entry.file_name().into_string().unwrap())
            .collect();
        folders.sort();
        assert!(
            folders.iter().any(|f| f == "camera-ov08x40-cvs"),
            "{folders:?}"
        );

        let discovery = read.discover().unwrap();
        let (errors, warnings) = validate_report(&discovery);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(warnings.is_empty(), "{warnings:?}");
        let mut loaded: Vec<String> = discovery
            .droplets
            .iter()
            .map(|d| d.droplet.name.to_string())
            .collect();
        loaded.sort();
        // One droplet per folder, named after its folder.
        assert_eq!(loaded, folders);
    }

    // The camera droplet is planned with the CVS bridge node, and not
    // on the same camera without it (sysfs-ipu6 has no INTC10E0):
    // without the bridge the generic stack droplet takes its place, and with
    // the bridge that droplet is excluded.
    #[test]
    fn test_shipped_camera_droplet_needs_the_cvs_node() {
        let with_cvs = shipped_plan("sysfs-ipu6-cvs");
        assert!(
            with_cvs.contains(&"camera-ov08x40-cvs".to_string()),
            "{with_cvs:?}"
        );
        assert!(
            !with_cvs.contains(&"camera-ipu6-stack".to_string()),
            "{with_cvs:?}"
        );
        let without_cvs = shipped_plan("sysfs-ipu6");
        assert!(
            !without_cvs.contains(&"camera-ov08x40-cvs".to_string()),
            "{without_cvs:?}"
        );
        assert!(
            without_cvs.contains(&"camera-ipu6-stack".to_string()),
            "{without_cvs:?}"
        );
        let hw = Hardware::detect_from(&fixture("sysfs-ipu6")).unwrap();
        assert!(!hw.acpi_devices.iter().any(|d| d.hid.as_str() == "INTC10E0"));
    }

    /// A machine in a scratch sysroot: PCI devices (slot, vendor, device,
    /// class) and ACPI nodes (node, hid, status), with a repos.yaml whose
    /// `local_dirs` names this package's `droplets/`.
    fn machine(
        pci: &[(&str, &str, &str, &str)],
        acpi: &[(&str, &str, &str)],
    ) -> crate::test_dirs::Scratch {
        machine_with(pci, acpi, "")
    }

    /// [`machine`], with `extra` lines appended to its repos.yaml (0644).
    fn machine_with(
        pci: &[(&str, &str, &str, &str)],
        acpi: &[(&str, &str, &str)],
        extra: &str,
    ) -> crate::test_dirs::Scratch {
        machine_on_kernel(pci, acpi, extra, "7.3.4-arch1-2")
    }

    /// [`machine_with`], with `kernel` as its one bootable kernel.
    fn machine_on_kernel(
        pci: &[(&str, &str, &str, &str)],
        acpi: &[(&str, &str, &str)],
        extra: &str,
        kernel: &str,
    ) -> crate::test_dirs::Scratch {
        use std::os::unix::fs::PermissionsExt;

        let root = crate::test_dirs::scratch("cli-machine-");
        for (slot, vendor, device, class) in pci {
            let dir = root.join("sys/bus/pci/devices").join(slot);
            std::fs::create_dir_all(&dir).unwrap();
            for (file, value) in [("vendor", vendor), ("device", device), ("class", class)] {
                std::fs::write(dir.join(file), format!("0x{value}\n")).unwrap();
            }
        }
        for (node, hid, status) in acpi {
            let dir = root.join("sys/bus/acpi/devices").join(node);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("hid"), format!("{hid}\n")).unwrap();
            std::fs::write(dir.join("status"), format!("{status}\n")).unwrap();
        }
        // One bootable kernel, the series both machines run (camera-hm1092-ir asks for 7.3 at least).
        let kernel = root.join("usr/lib/modules").join(kernel);
        std::fs::create_dir_all(&kernel).unwrap();
        for file in ["vmlinuz", "modules.dep", "modules.builtin"] {
            std::fs::write(kernel.join(file), "").unwrap();
        }
        let etc = root.join("etc/hyprnux/droplets");
        std::fs::create_dir_all(&etc).unwrap();
        let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../droplets")
            .canonicalize()
            .unwrap();
        let yaml = format!("repos: []\nlocal_dirs:\n  - {}\n{extra}", shipped.display());
        std::fs::write(etc.join("repos.yaml"), yaml).unwrap();
        std::fs::set_permissions(
            etc.join("repos.yaml"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        root
    }

    /// The droplets found on `root` and their resolution, as `plan` reads
    /// them.
    fn resolve_on(root: &Path) -> (Discovery, resolver::ResolutionResult) {
        let read = ReadOptions {
            droplets_dir: None,
            sysroot: Some(root.to_path_buf()),
        };
        let discovery = read.discover().unwrap();
        assert!(discovery.issues.is_empty(), "{:?}", discovery.issues);
        let result = resolver::resolve_discovered(
            &discovery,
            &read.hardware().unwrap(),
            Some(&read.system_facts()),
            Edition::Community,
        )
        .unwrap();
        (discovery, result)
    }

    /// Selected, then excluded with their reason, as `plan` resolves them.
    fn plan_on(root: &Path) -> (Vec<String>, Vec<String>) {
        let (_, result) = resolve_on(root);
        let selected = result.to_apply.iter().map(|n| n.to_string()).collect();
        let excluded = result
            .excluded
            .iter()
            .map(|e| format!("{} {:?}", e.name, e.reason))
            .collect();
        (selected, excluded)
    }

    /// The packages the droplets planned on `root` install, in plan order.
    fn packages_on(root: &Path) -> Vec<String> {
        let (discovery, result) = resolve_on(root);
        let mut packages = Vec::new();
        for name in &result.to_apply {
            let found = discovery
                .droplets
                .iter()
                .find(|d| &d.droplet.name == name)
                .unwrap();
            packages.extend(found.droplet.packages.install.iter().map(|p| p.to_string()));
        }
        packages
    }

    // Plan --verbose says, for each package, « already installed »
    // or « to install ».
    #[test]
    fn test_plan_package_lines_say_installed_or_to_install() {
        let droplet = Droplet::from_yaml_str(
            "name: t\nversion: 1\ndescription: t\nselectors:\n  - type: pci\n    vendor: \"8086\"\n\
             packages:\n  install: [t-here, t-new]\n",
            Path::new("t.yaml"),
        )
        .unwrap();
        let mut facts = hyprnux_droplet_core::core::system::SystemFacts {
            kernels: Ok(Vec::new()),
            packages: Ok(["t-here".to_string()].into_iter().collect()),
            notes: Vec::new(),
        };
        assert_eq!(
            package_lines(&droplet, &facts),
            strings(&["t-here: already installed", "t-new: to install"])
        );
        facts.packages = Err("not readable".to_string());
        assert!(package_lines(&droplet, &facts)[0].ends_with("(installed packages not readable)"));
    }

    const IPU6: (&str, &str, &str, &str) = ("0000:00:05.0", "8086", "7d19", "048000");

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    // hyprnux-camera-stack only suggests
    // hyprnux-camera-ir-dkms now (optdepends); the camera-hm1092-ir
    // droplet installs it wherever the hm1092 is, and nothing else does.
    #[test]
    fn test_the_hm1092_droplet_installs_the_ir_dkms() {
        const IR_DKMS: &str = "hyprnux-camera-ir-dkms";
        let shipped =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../droplets/camera-hm1092-ir/droplet.yaml");
        let yaml = std::fs::read_to_string(&shipped).unwrap();
        let droplet = Droplet::from_yaml_str(&yaml, &shipped).unwrap();
        let install: Vec<String> = droplet
            .packages
            .install
            .iter()
            .map(|p| p.to_string())
            .collect();
        assert_eq!(install, strings(&[IR_DKMS]));

        let colour = [
            ("OVTI08F4:00", "OVTI08F4", "15"),
            ("INTC10E0:00", "INTC10E0", "15"),
            ("INT3472:0c", "INT3472", "15"),
        ];
        let mut with_ir = colour.to_vec();
        with_ir.push(("HIMX1092:00", "HIMX1092", "15"));
        let with_ir = machine(&[IPU6], &with_ir);
        assert!(plan_on(&with_ir)
            .0
            .contains(&"camera-hm1092-ir".to_string()));
        let packages = packages_on(&with_ir);
        assert!(packages.iter().any(|p| p == IR_DKMS), "{packages:?}");

        let without_ir = machine(&[IPU6], &colour);
        assert!(!plan_on(&without_ir)
            .0
            .contains(&"camera-hm1092-ir".to_string()));
        let packages = packages_on(&without_ir);
        assert!(!packages.iter().any(|p| p == IR_DKMS), "{packages:?}");
        assert!(
            packages.iter().any(|p| p == "hyprnux-camera-stack"),
            "{packages:?}"
        );
    }

    const READER_HWDB: &str = "usr/lib/udev/hwdb.d/60-autosuspend-fingerprint-reader.hwdb";

    /// [`machine`] without hardware of its own, plus one USB device
    /// `vendor:product`, and `hwdb` as the fingerprint reader file when given.
    fn usb_machine(vendor: &str, product: &str, hwdb: Option<&str>) -> crate::test_dirs::Scratch {
        let root = machine(&[], &[]);
        let dir = root.join("sys/bus/usb/devices/1-3");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("idVendor"), format!("{vendor}\n")).unwrap();
        std::fs::write(dir.join("idProduct"), format!("{product}\n")).unwrap();
        if let Some(text) = hwdb {
            let file = root.join(READER_HWDB);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        root
    }

    // The fingerprint droplet is planned on a machine whose USB reader is in
    // the hardware database of systemd, and on no other machine.
    #[test]
    fn test_shipped_fingerprint_droplet_follows_the_reader() {
        const LISTED: &str = "usb:v27C6p634C*\n ID_AUTOSUSPEND=1\n";

        let reader = usb_machine("27c6", "634c", Some(LISTED));
        assert_eq!(
            plan_on(&reader),
            (strings(&["fingerprint-reader"]), Vec::new())
        );
        assert_eq!(packages_on(&reader), strings(&["fprintd"]));

        // The device is there, the database does not list it or is missing.
        let unlisted = usb_machine("27c6", "634c", Some("usb:v06CBp00BD*\n"));
        assert_eq!(plan_on(&unlisted), (Vec::new(), Vec::new()));
        let no_database = usb_machine("27c6", "634c", None);
        assert_eq!(plan_on(&no_database), (Vec::new(), Vec::new()));

        // The database lists it, another USB device is plugged in.
        let other = usb_machine("1234", "abcd", Some(LISTED));
        assert_eq!(plan_on(&other), (Vec::new(), Vec::new()));

        let bare = machine(&[], &[]);
        assert_eq!(plan_on(&bare), (Vec::new(), Vec::new()));
    }

    // With fprintd already installed, the detailed plan says so.
    #[test]
    fn test_shipped_fingerprint_droplet_says_fprintd_is_installed() {
        let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../droplets/fingerprint-reader/droplet.yaml");
        let yaml = std::fs::read_to_string(&shipped).unwrap();
        let droplet = Droplet::from_yaml_str(&yaml, &shipped).unwrap();
        let mut facts = hyprnux_droplet_core::core::system::SystemFacts {
            kernels: Ok(Vec::new()),
            packages: Ok(["fprintd".to_string()].into_iter().collect()),
            notes: Vec::new(),
        };
        assert_eq!(
            package_lines(&droplet, &facts),
            strings(&["fprintd: already installed"])
        );
        facts.packages = Ok(Default::default());
        assert_eq!(
            package_lines(&droplet, &facts),
            strings(&["fprintd: to install"])
        );
    }

    // Both camera DKMS droplets check, once their packages are
    // installed, that DKMS built their drivers for the 7.3 series; the
    // OV08X40 droplet still has no plan-time check.
    #[test]
    fn test_camera_droplets_check_their_dkms_modules() {
        for (folder, modules) in [
            ("camera-hm1092-ir", &["hm1092"][..]),
            ("camera-ov08x40-cvs", &["ov08x40", "intel_cvs"][..]),
        ] {
            let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../droplets/{folder}/droplet.yaml"));
            let yaml = std::fs::read_to_string(&shipped).unwrap();
            let droplet = Droplet::from_yaml_str(&yaml, &shipped).unwrap();
            let built = droplet
                .kernel
                .as_ref()
                .and_then(|k| k.dkms_built.as_ref())
                .unwrap_or_else(|| panic!("{folder}"));
            assert_eq!(built.series.as_str(), "7.3", "{folder}");
            let names: Vec<String> = built.modules.iter().map(|m| m.to_string()).collect();
            assert_eq!(names, strings(modules), "{folder}");
            // No camera droplet goes without its DKMS package. On
            // the kernel's own drivers the colour camera would film with its
            // light off, so with no 7.3 kernel at all each one stops before
            // pacman (exit 20), the colour one as the infrared one.
            let skipped: Vec<String> = built
                .skip_when_uncovered
                .iter()
                .map(|p| p.to_string())
                .collect();
            assert!(skipped.is_empty(), "{folder}");
            if folder == "camera-ov08x40-cvs" {
                assert!(!droplet.needs_system_check());
            }
        }
    }

    // Read through local_dirs: the OV08X40
    // with its CVS bridge gets camera-ipu6 then camera-ov08x40-cvs, the Rust
    // camera stack with the fixed drivers (camera-ipu6-stack excluded); the
    // OV02E10 behind the IVSC bridge, another sensor on the same IPU6, the
    // OV08X40 without its bridge, and another IPU6 ID get camera-ipu6 with
    // camera-ipu6-stack, the same stack; Arch's libcamera is excluded on every
    // IPU6, so no libcamera of any kind is planned there; a machine without
    // an imaging unit gets nothing; an Intel imaging unit outside
    // camera-ipu6's list gets the libcamera fallback.
    // The scores behind the exclusions, from the selectors of each droplet
    // (resolver: 50 base, 10 per top-level selector with an `or` counting as
    // one, 20 for a non-empty excludes_when_present, 5 for a PCI selector
    // with a device ID outside an `or`; an exclusion needs both droplets to
    // match and a strictly higher score for the one that excludes):
    // - camera-ipu6: 50 + 10 + 20 = 80, it excludes camera-libcamera;
    // - camera-ipu6-stack: 50 + 10 = 60, no exclusion list;
    // - camera-libcamera: 50 + 10 = 60, a PCI class and no device ID;
    // - camera-ov08x40-cvs: 50 + 3 * 10 + 20 = 100, its PCI selector is an
    //   `or` of the six IPU6 IDs, so no device-ID bonus; it excludes
    //   camera-ipu6-stack;
    // - camera-hm1092-ir and face-ipu6-hm1092: 50 + 2 * 10 = 70, no
    //   exclusion list.
    // So camera-ipu6 (80) drops camera-libcamera (60) on every IPU6, and the
    // sensor droplet (100) drops camera-ipu6-stack (60) where it matches. The
    // excluded list follows the order in which the resolver visits the
    // droplets that exclude: camera-ipu6 before the sensor droplet. The
    // OV08X40 behind the CVS bridge on the five other IPU6 IDs is planned in
    // the resolver tests.
    #[test]
    fn test_shipped_camera_plans_by_machine() {
        let fallback_out = vec!["camera-libcamera ExcludedByMoreSpecific".to_string()];
        let stack_route = strings(&[
            "hyprnux-camera-tuning",
            "hyprnux-camera-stack",
            "hyprnux-camera-relay",
        ]);

        let dev = machine(
            &[IPU6],
            &[
                ("OVTI08F4:00", "OVTI08F4", "15"),
                ("INTC10E0:00", "INTC10E0", "15"),
                ("HIMX1092:00", "HIMX1092", "15"),
                ("INT3472:0c", "INT3472", "15"),
            ],
        );
        assert_eq!(
            plan_on(&dev),
            (
                strings(&[
                    "camera-ipu6",
                    "camera-hm1092-ir",
                    "camera-ov08x40-cvs",
                    "face-ipu6-hm1092",
                ]),
                strings(&[
                    "camera-libcamera ExcludedByMoreSpecific",
                    "camera-ipu6-stack ExcludedByMoreSpecific",
                ])
            )
        );
        // The Rust camera stack, and no libcamera of any kind.
        let dev_packages = packages_on(&dev);
        assert_eq!(
            dev_packages,
            strings(&[
                "hyprnux-camera-tuning",
                "hyprnux-camera-ir-dkms",
                "hyprnux-camera-dkms",
                "hyprnux-camera-stack",
                "hyprnux-camera-relay",
                "hyprnux-gaze",
                "hyprnux-gaze-profile-ipu6-hm1092",
            ])
        );
        for libcamera in ["hyprnux-camera", "pipewire-libcamera", "libcamera"] {
            assert!(
                !dev_packages.iter().any(|p| p == libcamera),
                "{dev_packages:?}"
            );
        }

        let second = machine(
            &[IPU6],
            &[
                ("OVTI02E1:00", "OVTI02E1", "15"),
                ("INTC10CF:00", "INTC10CF", "15"),
                ("HIMX1092:00", "HIMX1092", "15"),
                ("INT3472:01", "INT3472", "15"),
                // A template node of the firmware without hardware.
                ("OVTI08F4:00", "OVTI08F4", "0"),
            ],
        );
        assert_eq!(
            plan_on(&second),
            (
                strings(&[
                    "camera-ipu6",
                    "camera-hm1092-ir",
                    "camera-ipu6-stack",
                    "face-ipu6-hm1092",
                ]),
                fallback_out.clone()
            )
        );
        // The Rust camera stack, and no libcamera of any kind.
        let second_packages = packages_on(&second);
        assert_eq!(
            second_packages,
            strings(&[
                "hyprnux-camera-tuning",
                "hyprnux-camera-ir-dkms",
                "hyprnux-camera-stack",
                "hyprnux-camera-relay",
                "hyprnux-gaze",
                "hyprnux-gaze-profile-ipu6-hm1092",
            ])
        );
        for libcamera in ["hyprnux-camera", "pipewire-libcamera", "libcamera"] {
            assert!(
                !second_packages.iter().any(|p| p == libcamera),
                "{second_packages:?}"
            );
        }

        // The OV08X40 without its CVS bridge: camera-ov08x40-cvs does not
        // match (no INTC10E0), so the generic stack droplet serves it, on
        // the kernel's own drivers.
        let no_bridge = machine(&[IPU6], &[("OVTI08F4:00", "OVTI08F4", "15")]);
        assert_eq!(
            plan_on(&no_bridge),
            (
                strings(&["camera-ipu6", "camera-ipu6-stack"]),
                fallback_out.clone()
            )
        );
        assert_eq!(packages_on(&no_bridge), stack_route);

        // Another IPU6 ID of camera-ipu6's list, no known sensor.
        let other_ipu6 = machine(&[("0000:00:05.0", "8086", "a75d", "048000")], &[]);
        assert_eq!(
            plan_on(&other_ipu6),
            (
                strings(&["camera-ipu6", "camera-ipu6-stack"]),
                fallback_out.clone()
            )
        );
        assert_eq!(packages_on(&other_ipu6), stack_route);

        // The HIMX1092 on another IPU6 ID of camera-ipu6's list, with no
        // colour sensor known: the infrared and face droplets match every
        // IPU6, and the colour camera gets the generic stack droplet.
        let other_ir = machine(
            &[("0000:00:05.0", "8086", "a75d", "048000")],
            &[("HIMX1092:00", "HIMX1092", "15")],
        );
        assert_eq!(
            plan_on(&other_ir),
            (
                strings(&[
                    "camera-ipu6",
                    "camera-hm1092-ir",
                    "camera-ipu6-stack",
                    "face-ipu6-hm1092",
                ]),
                fallback_out.clone()
            )
        );

        // On a 6.x kernel only, the infrared droplet is left out.
        // The face droplet with it, so its `requires` never
        // refuses the plan.
        let old = machine_on_kernel(
            &[IPU6],
            &[
                ("OVTI02E1:00", "OVTI02E1", "15"),
                ("INTC10CF:00", "INTC10CF", "15"),
                ("HIMX1092:00", "HIMX1092", "15"),
            ],
            "",
            "6.18.9-arch1-1",
        );
        let (selected, excluded) = plan_on(&old);
        assert_eq!(selected, strings(&["camera-ipu6", "camera-ipu6-stack"]));
        assert!(
            excluded
                .iter()
                .any(|e| e.starts_with("camera-hm1092-ir KernelTooOld")),
            "{excluded:?}"
        );
        assert!(
            excluded
                .iter()
                .any(|e| e.starts_with("face-ipu6-hm1092 KernelTooOld")),
            "{excluded:?}"
        );

        let none = machine(&[("0000:00:02.0", "8086", "7d55", "030000")], &[]);
        assert_eq!(plan_on(&none), (Vec::new(), Vec::new()));

        let other = machine(&[("0000:00:05.0", "8086", "645d", "048000")], &[]);
        assert_eq!(
            plan_on(&other),
            (vec!["camera-libcamera".to_string()], Vec::new())
        );
        assert_eq!(
            packages_on(&other),
            strings(&["libcamera", "pipewire-libcamera"])
        );
    }

    // The droplets that keep camera-ipu6-stack out of a sensor's machine must
    // stay in the resolution when they cannot apply: a droplet the plan holds
    // back excludes nothing, and the stack would be planned alone, on the
    // kernel's own drivers, with the light off on the OV08X40 behind its CVS
    // bridge. The DKMS check of camera-ov08x40-cvs runs once its packages are
    // installed, never in the plan, so on a machine with a 7.4 kernel only it
    // is still planned (it stops at apply time, exit 20) and the stack stays
    // out. The scores are those of test_shipped_camera_plans_by_machine:
    // 100 for the sensor droplet (see there) against 50 + 10 = 60 for the
    // stack, so the exclusion wins wherever the sensor droplet matches.
    #[test]
    fn test_the_excluder_of_the_stack_is_never_held_back_in_the_plan() {
        use hyprnux_droplet_core::core::system::series_not_covered;
        use hyprnux_droplet_core::core::types::DropletName;

        let acpi = [
            ("OVTI08F4:00", "OVTI08F4", "15"),
            ("INTC10E0:00", "INTC10E0", "15"),
            ("INT3472:0c", "INT3472", "15"),
        ];
        let root = machine_on_kernel(&[IPU6], &acpi, "", "7.4.1-arch1-1");
        let read = ReadOptions {
            droplets_dir: None,
            sysroot: Some(root.to_path_buf()),
        };
        let discovery = read.discover().unwrap();
        assert!(discovery.issues.is_empty(), "{:?}", discovery.issues);
        let system = read.system_facts();

        // No droplet that lists the stack in excludes_when_present asks for
        // a check in the plan (kernel, modules or absent packages).
        let stack = DropletName::new("camera-ipu6-stack".to_string()).unwrap();
        let excluders: Vec<&Droplet> = discovery
            .droplets
            .iter()
            .map(|d| &d.droplet)
            .filter(|d| d.excludes_when_present.contains(&stack))
            .collect();
        let mut names: Vec<&str> = excluders.iter().map(|d| d.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["camera-ov08x40-cvs"]);
        for droplet in &excluders {
            assert!(!droplet.needs_system_check(), "{}", droplet.name);
        }

        // This machine has no 7.3 kernel: the OV08X40 droplet stops before
        // pacman when it is applied.
        let ov08x40 = discovery
            .droplets
            .iter()
            .find(|d| d.droplet.name.as_str() == "camera-ov08x40-cvs")
            .unwrap();
        let spec = ov08x40
            .droplet
            .kernel
            .as_ref()
            .and_then(|k| k.dkms_built.as_ref())
            .unwrap();
        assert!(series_not_covered(spec, &system).is_some());

        // The plan still holds it, and not the stack.
        let planned = hyprnux_droplet_core::engine::plan::plan(
            &discovery,
            &read.hardware().unwrap(),
            &system,
            &State::new(),
            Edition::Community,
        )
        .unwrap();
        let steps: Vec<&str> = planned.steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(steps, ["camera-ipu6", "camera-ov08x40-cvs"]);
        assert!(planned.result.blocked.is_empty());
        let excluded: Vec<String> = planned
            .result
            .excluded
            .iter()
            .map(|e| format!("{} {:?}", e.name, e.reason))
            .collect();
        assert_eq!(
            excluded,
            strings(&[
                "camera-libcamera ExcludedByMoreSpecific",
                "camera-ipu6-stack ExcludedByMoreSpecific",
            ])
        );
    }

    // The development machine with a system copy of
    // camera-ipu6. Without `local_apply`, the system copy is planned and
    // the local droplets are listed, never planned. With it, the local
    // copy wins the name and the local droplets are planned.
    #[test]
    fn test_local_apply_wins_over_the_system_copy() {
        use std::os::unix::fs::PermissionsExt;

        let acpi = [
            ("OVTI08F4:00", "OVTI08F4", "15"),
            ("INTC10E0:00", "INTC10E0", "15"),
        ];
        let with_system = |extra: &str| {
            let root = machine_with(&[IPU6], &acpi, extra);
            let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).join("../droplets/camera-ipu6");
            let system = root.join("usr/share/hyprnux/droplets/camera-ipu6");
            std::fs::create_dir_all(&system).unwrap();
            std::fs::copy(shipped.join("droplet.yaml"), system.join("droplet.yaml")).unwrap();
            for entry in [
                "",
                "usr",
                "usr/share",
                "usr/share/hyprnux",
                "etc",
                "etc/hyprnux",
            ] {
                let path = root.join(entry);
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            root
        };
        let source_of = |root: &Path, name: &str| {
            let read = ReadOptions {
                droplets_dir: None,
                sysroot: Some(root.to_path_buf()),
            };
            let discovery = read.discover().unwrap();
            let found = discovery
                .droplets
                .iter()
                .find(|d| d.droplet.name.as_str() == name)
                .unwrap();
            (found.source.label(), found.is_local_applied())
        };

        let off = with_system("");
        let read = ReadOptions {
            droplets_dir: None,
            sysroot: Some(off.to_path_buf()),
        };
        let discovery = read.discover().unwrap();
        assert_eq!(discovery.warnings().count(), 1);
        let result = resolver::resolve_discovered(
            &discovery,
            &read.hardware().unwrap(),
            Some(&read.system_facts()),
            Edition::Community,
        )
        .unwrap();
        let selected: Vec<_> = result.to_apply.iter().map(|n| n.to_string()).collect();
        assert_eq!(selected, vec!["camera-ipu6"]);
        assert_eq!(
            source_of(&off, "camera-ipu6"),
            ("system".to_string(), false)
        );
        assert!(result
            .excluded
            .iter()
            .any(|e| e.name.as_str() == "camera-ov08x40-cvs"
                && matches!(e.reason, resolver::ExclusionReason::NonSystemSource { .. })));

        let on = with_system("local_apply: true\n");
        let read = ReadOptions {
            droplets_dir: None,
            sysroot: Some(on.to_path_buf()),
        };
        let discovery = read.discover().unwrap();
        assert!(discovery
            .warnings()
            .all(|w| w.to_string().contains("the local source")));
        let result = resolver::resolve_discovered(
            &discovery,
            &read.hardware().unwrap(),
            Some(&read.system_facts()),
            Edition::Community,
        )
        .unwrap();
        let selected: Vec<_> = result.to_apply.iter().map(|n| n.to_string()).collect();
        assert_eq!(selected, vec!["camera-ipu6", "camera-ov08x40-cvs"]);
        assert_eq!(source_of(&on, "camera-ipu6"), ("local".to_string(), true));
    }

    // An invalid droplet fails validate; a warning does not
    #[test]
    fn test_validate_report_splits_errors_and_warnings() {
        let discovery = Discovery {
            droplets: Vec::new(),
            issues: vec![
                Issue {
                    path: PathBuf::from("/d/broken/droplet.yaml"),
                    kind: IssueKind::Invalid("bad".to_string()),
                },
                Issue {
                    path: PathBuf::from("/d/link"),
                    kind: IssueKind::SymlinkSkipped,
                },
            ],
            ..Default::default()
        };
        let (errors, warnings) = validate_report(&discovery);
        assert_eq!(
            errors,
            vec!["/d/broken/droplet.yaml: invalid droplet: bad".to_string()]
        );
        assert_eq!(
            warnings,
            vec!["/d/link: symbolic link, not followed".to_string()]
        );
    }

    // `status` says it once when repos.yaml still lists repositories, and
    // says nothing when the list is empty or absent. The repositories are
    // not read: a bad entry does not stop the file from loading.
    #[test]
    fn test_status_notes_legacy_repos_once() {
        let scratch = crate::test_dirs::scratch("cli-status-repos-");
        let path = scratch.join("repos.yaml");
        let load = |text: &str| {
            std::fs::write(&path, text).unwrap();
            RepoConfig::load_from(path.to_str().unwrap()).unwrap()
        };

        let old = load("repos:\n  - name: official\n    url: http://example.invalid/d.git\n");
        let note = legacy_repos_note(&old).unwrap();
        assert_eq!(
            note,
            "Git repositories listed in repos.yaml are no longer used; you can remove them."
        );
        assert_eq!(note.matches("repos.yaml").count(), 1);
        assert!(!note.contains("terminal"));
        assert_eq!(legacy_repos_note(&load("repos: []\n")), None);
        assert_eq!(legacy_repos_note(&load("local_dirs: [/srv/d]\n")), None);
    }
}

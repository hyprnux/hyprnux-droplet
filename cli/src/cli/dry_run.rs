//! `install --dry-run`: what `install` does, read only and without root
//! It prints the plan of the core library, the one
//! the real `install` applies: same discovery rules, same
//! resolution, same checks, same steps in the same order. For each droplet
//! to apply it lists the packages to add, the patches, the files and the
//! checks run. It writes nothing. Its one process is the read-only pacman
//! listing of pending system updates, started without root and only on the
//! real root (never with `--sysroot` or `--droplets-dir`); a droplet the
//! real install would set aside for them is set aside here too. The boot
//! image (initramfs) stays « not checked ».

use colored::Colorize;

use hyprnux_droplet_core::core::droplet::Droplet;
use hyprnux_droplet_core::core::system::BlockReason;
use hyprnux_droplet_core::core::types::DropletName;
use hyprnux_droplet_core::engine::plan::{
    self, names, plan_with_updates, DropletAction, DropletStep, Plan,
};

use super::info::{blocked_lines, boot_image_unchecked, plan_json};
use super::sources::{print_issues, say_if_unknown, ReadOptions};

fn step_json(step: &DropletStep, droplet: &Droplet) -> serde_json::Value {
    let kernel = droplet.kernel.clone().unwrap_or_default();
    serde_json::json!({
        "name": step.name,
        "version": step.version,
        // What the step does: install, upgrade, downgrade or
        // repair, and the version the state records for all but an install
        // (null then). The first-boot script reads `action` only.
        "action": step.action.as_str(),
        "from_version": step.from_version,
        "source": step.source,
        // The droplets it requires: the first-boot script skips
        // it when one of them failed.
        "requires": names(&droplet.requires),
        "packages": {
            "add": step.packages_to_add,
            "present": step.packages_present,
        },
        "patches": step.patches.iter().map(|p| serde_json::json!({
            "target": p.target,
            "mode": p.mode,
            "file": p.file,
        })).collect::<Vec<_>>(),
        "files": step.files.iter().map(|f| serde_json::json!({
            "target": f.target,
            "mode": f.mode,
            "source": f.source,
        })).collect::<Vec<_>>(),
        "checks": {
            "kernel_min": droplet.kernel_min().map(|v| v.to_string()),
            "kernels": step.checked_kernels,
            "modules_in_tree": names(&kernel.modules_in_tree),
            "modules_not_external": names(&kernel.modules_not_external),
            "packages_absent": names(&droplet.packages.absent),
        },
    })
}

/// What a step does besides installing, after its version: ` (upgrade from
/// v2)`, ` (downgrade from v6)`, ` (repair, recorded at v2)`. Empty for an
/// install.
fn action_note(step: &DropletStep) -> String {
    let Some(from) = step.from_version else {
        return String::new();
    };
    match step.action {
        DropletAction::Install => String::new(),
        DropletAction::Upgrade => format!(" (upgrade from v{from})"),
        DropletAction::Downgrade => format!(" (downgrade from v{from})"),
        DropletAction::Repair => format!(" (repair, recorded at v{from})"),
    }
}

/// `install --dry-run --json`: the `plan` JSON (`selected`, `excluded`,
/// `blocked`, `boot_image`) plus what `install` does. Stable keys. The key
/// `updates_pending` is `true` when a blocked droplet is set aside for
/// pending system updates, and absent otherwise: the first-boot script reads
/// it, since an empty `apply` then does not mean there is nothing to apply.
/// The key `catalog_unavailable` lists the droplets applied from the
/// catalogue that the plan leaves alone because the catalogue does not serve
/// them now; it is absent when there are none, so that a machine without a
/// catalogue has the output it always had. The first-boot script reads only
/// `apply` and `updates_pending`.
pub fn dry_run_json(run: &Plan) -> serde_json::Value {
    let mut output = plan_json(&run.result, &run.droplets);
    let updates_pending = run
        .result
        .blocked
        .iter()
        .any(|b| b.reasons.contains(&BlockReason::SystemUpdateNeeded));
    let apply: Vec<_> = run
        .steps
        .iter()
        .filter_map(|s| {
            run.droplets
                .iter()
                .find(|d| d.name.as_str() == s.name)
                .map(|d| step_json(s, d))
        })
        .collect();
    if let Some(map) = output.as_object_mut() {
        map.insert("dry_run".to_string(), serde_json::Value::Bool(true));
        map.insert("apply".to_string(), serde_json::json!(apply));
        map.insert(
            "already_applied".to_string(),
            serde_json::json!(run.already_applied),
        );
        map.insert(
            "installed_packages".to_string(),
            serde_json::json!(if run.packages_known {
                "read"
            } else {
                "unreadable"
            }),
        );
        if updates_pending {
            map.insert("updates_pending".to_string(), serde_json::Value::Bool(true));
        }
        if !run.catalog_unavailable.is_empty() {
            map.insert(
                "catalog_unavailable".to_string(),
                serde_json::json!(run.catalog_unavailable),
            );
        }
    }
    output
}

/// `install --dry-run` as text.
pub fn dry_run_lines(run: &Plan) -> Vec<String> {
    let mut lines = vec![format!(
        "[DRY RUN] Would install {} droplet(s); nothing is changed",
        run.steps.len()
    )
    .bold()
    .to_string()];
    lines.extend(plan_lines(run));
    lines
}

/// The steps, then what is skipped, excluded or blocked: the body of the
/// dry run, and what the real install shows before it applies the steps.
pub fn plan_lines(run: &Plan) -> Vec<String> {
    let mut lines = Vec::new();
    for step in &run.steps {
        lines.push(format!(
            "  {} {} v{}{} [{}]",
            "→".cyan(),
            step.name.green(),
            step.version,
            action_note(step),
            step.source
        ));
        if !step.packages_to_add.is_empty() {
            lines.push(format!(
                "    packages to add: {}",
                step.packages_to_add.join(", ")
            ));
        }
        if !step.packages_present.is_empty() {
            lines.push(format!(
                "    already installed: {}",
                step.packages_present.join(", ")
            ));
        }
        for patch in &step.patches {
            lines.push(format!(
                "    patch {} ({}, from {})",
                patch.target, patch.mode, patch.file
            ));
        }
        for file in &step.files {
            lines.push(format!(
                "    file {} ({}, from {})",
                file.target, file.mode, file.source
            ));
        }
        if !step.checked_kernels.is_empty() {
            lines.push(format!(
                "    checks passed on kernel(s): {}",
                step.checked_kernels.join(", ")
            ));
        }
    }

    if !run.packages_known {
        lines.push(
            "  ! installed packages not readable: every package is listed as to add".to_string(),
        );
    }

    if !run.already_applied.is_empty() {
        lines.push(String::new());
        lines.push(format!("Already applied ({})", run.already_applied.len()));
        for name in &run.already_applied {
            lines.push(format!("  {name}"));
        }
    }

    if !run.catalog_unavailable.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "Applied from the catalog, which does not serve them now ({})",
            run.catalog_unavailable.len()
        ));
        for name in &run.catalog_unavailable {
            lines.push(format!("  {name}"));
        }
    }

    if !run.result.excluded.is_empty() {
        lines.push(String::new());
        lines.push(format!("Excluded ({})", run.result.excluded.len()));
        for ex in &run.result.excluded {
            lines.push(format!("  {} - {:?}", ex.name, ex.reason));
        }
    }

    if !run.result.blocked.is_empty() {
        lines.push(String::new());
        lines.push(
            format!("Blocked ({})", run.result.blocked.len())
                .red()
                .bold()
                .to_string(),
        );
        for line in blocked_lines(&run.result) {
            lines.push(format!("  {line}"));
        }
    }

    if boot_image_unchecked(&run.result, &run.droplets) {
        lines.push(String::new());
        lines.push(
            "Boot image (initramfs): not checked (read with root by check-compat)".to_string(),
        );
    }
    lines
}

/// `install --dry-run`: no root needed, honours `--droplets-dir` and
/// `--sysroot` like `plan`; `only` and `upgrades_only` narrow it as the real
/// install does.
pub fn cmd_install_dry_run(
    json: bool,
    read: &ReadOptions,
    only: Option<&DropletName>,
    upgrades_only: bool,
) -> anyhow::Result<()> {
    let hardware = read.hardware()?;
    let system = read.system_facts();
    let state = read.state()?;
    let edition = read.edition()?;
    let (discovery, _) = read.discover_with_catalog(Some(edition), &state.applied_droplets)?;
    print_issues(&discovery);
    for note in &system.notes {
        eprintln!("{} {}", "!".yellow(), note);
    }

    // With a read flag nothing is asked, so nothing is said either.
    let updates = read.updates();
    if !read.is_set() {
        say_if_unknown(updates);
    }

    let mut run = plan_with_updates(&discovery, &hardware, &system, &state, edition, updates)?;
    if let Some(name) = only {
        run = plan::only(run, name, &state, edition)?;
    }
    if upgrades_only {
        run = plan::upgrades_only(run, &state);
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&dry_run_json(&run))?);
    } else {
        for line in dry_run_lines(&run) {
            println!("{line}");
        }
    }
    // The same warning as the real install, per local droplet.
    for line in super::actions::local_warnings(&run, &discovery) {
        eprintln!("{} {}", "!".yellow(), line);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyprnux_droplet_core::catalog::anchors::Signer;
    use hyprnux_droplet_core::catalog::index::WithdrawalReason;
    use hyprnux_droplet_core::catalog::store::Retained;
    use hyprnux_droplet_core::core::discovery::{DiscoveredDroplet, Discovery, DropletSource};
    use hyprnux_droplet_core::core::edition::Edition;
    use hyprnux_droplet_core::core::system::{self, SystemFacts, SystemUpdates};
    use hyprnux_droplet_core::engine::plan::plan;
    use hyprnux_droplet_core::engine::state::{AppliedDroplet, DropletStatus, State};
    use hyprnux_droplet_core::DropletError;
    use std::path::{Path, PathBuf};

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/fixtures")
            .join(name)
    }

    fn camera_options() -> ReadOptions {
        ReadOptions {
            droplets_dir: Some(fixture("droplets-ipu6")),
            sysroot: Some(fixture("sysfs-ipu6")),
        }
    }

    fn camera_run(system: &SystemFacts, state: &State) -> Plan {
        camera_run_with(system, state, SystemUpdates::Unknown)
    }

    fn camera_run_with(system: &SystemFacts, state: &State, updates: SystemUpdates) -> Plan {
        let read = camera_options();
        let discovery = read.discover().unwrap();
        plan_with_updates(
            &discovery,
            &read.hardware().unwrap(),
            system,
            state,
            Edition::Community,
            updates,
        )
        .unwrap()
    }

    // `install --dry-run --json` on the fixtures, as a user, against a
    // golden file: packages to add, checks run, boot image « not checked ».
    #[test]
    fn test_dry_run_json_matches_golden_file() {
        let read = camera_options();
        let run = camera_run(&read.system_facts(), &read.state().unwrap());
        let golden = std::fs::read_to_string(fixture("golden/install-dry-run-ipu6.json")).unwrap();
        let expected: serde_json::Value = serde_json::from_str(&golden).unwrap();
        let actual = dry_run_json(&run);
        assert_eq!(
            actual,
            expected,
            "{}",
            serde_json::to_string_pretty(&actual).unwrap()
        );
    }

    // A droplet the catalogue withdrew is left out of the plan alone: the dry
    // run is still made, the droplet has no step, and `excluded` says why.
    #[test]
    fn test_dry_run_leaves_out_a_withdrawn_droplet_and_says_why() {
        let read = camera_options();
        let mut found = read.discover().unwrap();
        found.catalog.withdrawn = vec![Retained {
            signer: Signer::Hyprnux,
            name: DropletName::new("intel-ipu6-camera".to_string()).unwrap(),
            below: None,
            reason: WithdrawalReason::Vulnerable,
            note: None,
            replaced_by: None,
        }];
        let run = plan_with_updates(
            &found,
            &read.hardware().unwrap(),
            &read.system_facts(),
            &State::new(),
            Edition::Community,
            SystemUpdates::Unknown,
        )
        .unwrap();

        assert!(run.steps.is_empty());
        let json = dry_run_json(&run);
        assert_eq!(json["apply"], serde_json::json!([]));
        let excluded = &json["excluded"];
        assert!(excluded
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "intel-ipu6-camera" && e["reason"] == "Withdrawn"));
        assert!(json.get("catalog_unavailable").is_none());
    }

    // The key `catalog_unavailable` is there only when the plan leaves a
    // droplet applied from the catalogue alone, and then it changes nothing
    // the first-boot script reads: `apply` and `updates_pending`.
    #[test]
    fn test_dry_run_lists_catalog_unavailable_only_when_there_is_one() {
        let read = camera_options();
        let mut run = camera_run(&read.system_facts(), &State::new());
        let before = dry_run_json(&run);
        let plain = dry_run_lines(&run).join("\n");
        assert!(before.get("catalog_unavailable").is_none());
        assert!(!plain.contains("does not serve"), "{plain}");

        run.catalog_unavailable = vec!["from-catalog".to_string()];
        let json = dry_run_json(&run);
        let listed = &json["catalog_unavailable"];
        assert_eq!(listed, &serde_json::json!(["from-catalog"]));
        assert_eq!(json["apply"], before["apply"]);
        assert_eq!(json.get("updates_pending"), before.get("updates_pending"));
        let text = dry_run_lines(&run).join("\n");
        assert!(text.contains("Applied from the catalog"), "{text}");
        assert!(text.contains("  from-catalog"), "{text}");
    }

    // With system updates pending, the camera droplet adds packages, so the
    // dry run sets it aside as the real install does: no step, a blocked
    // droplet with its reason and remedy, in JSON and in text. With nothing
    // pending the output is the golden file.
    #[test]
    fn test_dry_run_shows_a_droplet_set_aside_for_pending_updates() {
        let read = camera_options();
        let facts = read.system_facts();
        let run = camera_run_with(&facts, &State::new(), SystemUpdates::Pending);

        assert!(run.steps.is_empty());
        let json = dry_run_json(&run);
        assert_eq!(json["apply"], serde_json::json!([]));
        assert_eq!(json["blocked"][0]["name"], "intel-ipu6-camera");
        let reasons = &json["blocked"][0]["reasons"];
        let reason = reasons[0]["reason"].as_str().unwrap();
        assert!(reason.contains("system updates are pending"), "{reason}");
        let text = dry_run_lines(&run).join("\n");
        assert!(text.contains("Blocked (1)"), "{text}");
        assert!(text.contains("remedy: "), "{text}");
        assert_eq!(json["updates_pending"], true);

        let run = camera_run_with(&facts, &State::new(), SystemUpdates::UpToDate);
        let golden = std::fs::read_to_string(fixture("golden/install-dry-run-ipu6.json")).unwrap();
        let expected: serde_json::Value = serde_json::from_str(&golden).unwrap();
        assert_eq!(dry_run_json(&run), expected);
    }

    // The key `updates_pending` is there, true, only when a droplet is set
    // aside for pending updates: not with the updates current or unknown,
    // nor with a droplet blocked for another reason.
    #[test]
    fn test_dry_run_json_says_updates_pending_only_when_a_droplet_waits_for_them() {
        let read = camera_options();
        let facts = read.system_facts();

        let run = camera_run_with(&facts, &State::new(), SystemUpdates::Pending);
        assert_eq!(run.result.blocked.len(), 1);
        assert_eq!(dry_run_json(&run)["updates_pending"], true);

        for updates in [SystemUpdates::UpToDate, SystemUpdates::Unknown] {
            let run = camera_run_with(&facts, &State::new(), updates);
            assert!(dry_run_json(&run).get("updates_pending").is_none());
        }

        let mut facts = facts;
        let index = facts.kernels.as_mut().unwrap()[0].modules.as_mut().unwrap();
        *index = system::ModuleIndex::parse(
            "7.3.0-1-test",
            "updates/dkms/ov08x40.ko.zst:\n",
            "kernel/drivers/usb/misc/usbio.ko\n\
             kernel/drivers/gpio/gpio-usbio.ko\n\
             kernel/drivers/i2c/busses/i2c-usbio.ko\n",
        );
        let run = camera_run_with(&facts, &State::new(), SystemUpdates::UpToDate);
        assert!(!run.result.blocked.is_empty());
        assert!(dry_run_json(&run).get("updates_pending").is_none());
    }

    // `install --dry-run --only` of a droplet set aside is refused the way
    // the real install refuses it, with the reason.
    #[test]
    fn test_dry_run_only_refuses_a_set_aside_droplet() {
        let read = camera_options();
        let facts = read.system_facts();
        let state = State::new();
        let run = camera_run_with(&facts, &state, SystemUpdates::Pending);
        let name = DropletName::new("intel-ipu6-camera".to_string()).unwrap();
        let error = plan::only(run, &name, &state, Edition::Community).unwrap_err();
        let text = error.to_string();
        assert!(matches!(error, DropletError::InstallRefused(_)), "{text}");
        assert!(text.contains("system updates are pending"), "{text}");
    }

    // Text: the same facts, and the boot image is never called free.
    #[test]
    fn test_dry_run_text_lists_packages_and_checks() {
        let read = camera_options();
        let run = camera_run(&read.system_facts(), &State::new());
        let text = dry_run_lines(&run).join("\n");
        assert!(text.contains("intel-ipu6-camera"), "{text}");
        assert!(
            text.contains("packages to add: libcamera-ipa, pipewire-libcamera"),
            "{text}"
        );
        assert!(text.contains("already installed: libcamera"), "{text}");
        assert!(
            text.contains("checks passed on kernel(s): 7.3.0-1-test"),
            "{text}"
        );
        assert!(
            text.contains("Boot image (initramfs): not checked"),
            "{text}"
        );
        assert!(!text.contains("free"), "{text}");
    }

    // The real install runs this same plan, so the dry run has no
    // notice any more, in text or JSON; the golden file has none either.
    #[test]
    fn test_dry_run_has_no_notice() {
        let read = camera_options();
        let run = camera_run(&read.system_facts(), &State::new());
        assert!(dry_run_json(&run).get("notice").is_none());
        let text = dry_run_lines(&run).join("\n");
        assert!(
            !text.contains("legacy scan") && !text.contains("Notice"),
            "{text}"
        );
        let golden = std::fs::read_to_string(fixture("golden/install-dry-run-ipu6.json")).unwrap();
        assert!(!golden.contains("notice") && !golden.contains("post_apply"));
    }

    // A droplet with system checks is never listed to apply when the checks
    // fail: here the root has no bootable kernel and no pacman database.
    #[test]
    fn test_dry_run_never_applies_a_droplet_whose_checks_fail() {
        let empty = SystemFacts::read(&fixture("droplets-ipu6"));
        assert!(empty.kernels.as_ref().is_ok_and(Vec::is_empty) && empty.packages.is_err());
        let run = camera_run(&empty, &State::new());

        assert!(run.steps.is_empty());
        assert!(run.result.to_apply.is_empty());
        let json = dry_run_json(&run);
        assert_eq!(json["apply"], serde_json::json!([]));
        assert_eq!(json["installed_packages"], "unreadable");
        // `min` is set and no kernel can boot: excluded, never applied.
        assert_eq!(json["excluded"][0]["name"], "intel-ipu6-camera");
        assert!(json["excluded"][0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("KernelTooOld"));
    }

    // A failing module check blocks the droplet in the dry run too, with
    // its remedy; the boot image stays « not checked ».
    #[test]
    fn test_dry_run_shows_blocked_droplet() {
        let mut facts = camera_options().system_facts();
        let index = facts.kernels.as_mut().unwrap()[0].modules.as_mut().unwrap();
        *index = system::ModuleIndex::parse(
            "7.3.0-1-test",
            "updates/dkms/ov08x40.ko.zst:\n",
            "kernel/drivers/usb/misc/usbio.ko\n\
             kernel/drivers/gpio/gpio-usbio.ko\n\
             kernel/drivers/i2c/busses/i2c-usbio.ko\n",
        );
        let run = camera_run(&facts, &State::new());

        assert!(run.steps.is_empty());
        let json = dry_run_json(&run);
        assert_eq!(json["apply"], serde_json::json!([]));
        assert_eq!(json["blocked"][0]["name"], "intel-ipu6-camera");
        assert_eq!(json["boot_image"], "not-checked");
        let text = dry_run_lines(&run).join("\n");
        assert!(text.contains("updates/dkms/ov08x40.ko.zst"), "{text}");
        assert!(text.contains("remedy: "), "{text}");
    }

    // `install` leaves a droplet alone when it is applied whole at the
    // shipped version (version 1 here): so does the dry run. Another
    // version is an upgrade or a downgrade and a partial record a repair
    // (see the replacement test below).
    #[test]
    fn test_dry_run_skips_applied_droplet() {
        let mut state = State::new();
        state.add_droplet(AppliedDroplet {
            name: DropletName::new("intel-ipu6-camera".to_string()).unwrap(),
            version: 1,
            applied_at: chrono::Utc::now(),
            patches: Vec::new(),
            packages_added: Vec::new(),
            packages_listed: Vec::new(),
            repo: "official".to_string(),
            source_sha256: None,
            files: Vec::new(),
            dirs: Vec::new(),
            status: Default::default(),
            run: String::new(),
        });
        let run = camera_run(&camera_options().system_facts(), &state);

        assert!(run.steps.is_empty());
        assert_eq!(run.already_applied, vec!["intel-ipu6-camera".to_string()]);
        let json = dry_run_json(&run);
        assert_eq!(json["selected"][0], "intel-ipu6-camera");
        assert_eq!(json["apply"], serde_json::json!([]));
        assert_eq!(json["already_applied"][0], "intel-ipu6-camera");
        assert!(dry_run_lines(&run)
            .join("\n")
            .contains("Already applied (1)"));
    }

    /// The camera fixture, shipped at `version`.
    fn camera_run_at(version: u32, state: &State) -> Plan {
        let read = camera_options();
        let path = fixture("droplets-ipu6/intel-ipu6-camera/droplet.yaml");
        let yaml = std::fs::read_to_string(&path).unwrap().replacen(
            "version: 1",
            &format!("version: {version}"),
            1,
        );
        let droplet = Droplet::from_yaml_str(&yaml, &path).unwrap();
        let discovery = Discovery {
            droplets: vec![DiscoveredDroplet {
                droplet,
                path,
                source: DropletSource::Dir,
                access: None,
            }],
            issues: Vec::new(),
            ..Default::default()
        };
        plan(
            &discovery,
            &read.hardware().unwrap(),
            &read.system_facts(),
            state,
            Edition::Community,
        )
        .unwrap()
    }

    /// A state that records the camera fixture at `version`.
    fn camera_recorded(version: u32, status: DropletStatus) -> State {
        let mut state = State::new();
        state.add_droplet(AppliedDroplet {
            name: DropletName::new("intel-ipu6-camera".to_string()).unwrap(),
            version,
            applied_at: chrono::Utc::now(),
            patches: Vec::new(),
            packages_added: Vec::new(),
            packages_listed: Vec::new(),
            repo: "official".to_string(),
            source_sha256: None,
            files: Vec::new(),
            dirs: Vec::new(),
            status,
            run: String::new(),
        });
        state
    }

    // Each step says what it does, in the JSON (`action`, and
    // `from_version`, null for an install) and in the text, so that a plan
    // that upgrades, downgrades or repairs is never read as an install.
    #[test]
    fn test_dry_run_names_install_upgrade_downgrade_and_repair() {
        let step_of = |run: &Plan| dry_run_json(run)["apply"][0].clone();

        let run = camera_run_at(6, &State::new());
        let step = step_of(&run);
        assert_eq!(step["action"], "install");
        assert!(step["from_version"].is_null(), "{step}");
        let text = dry_run_lines(&run).join("\n");
        assert!(text.contains(" v6 ["), "{text}");
        assert!(
            !text.contains("upgrade") && !text.contains("repair"),
            "{text}"
        );

        let run = camera_run_at(6, &camera_recorded(2, DropletStatus::Applied));
        let step = step_of(&run);
        assert_eq!(step["action"], "upgrade");
        assert_eq!(step["from_version"], 2);
        assert_eq!(step["version"], 6);
        let text = dry_run_lines(&run).join("\n");
        assert!(text.contains("v6 (upgrade from v2)"), "{text}");
        assert!(!text.contains("Already applied"), "{text}");

        let run = camera_run_at(2, &camera_recorded(6, DropletStatus::Applied));
        let step = step_of(&run);
        assert_eq!(step["action"], "downgrade");
        assert_eq!(step["from_version"], 6);
        assert_eq!(step["version"], 2);
        let text = dry_run_lines(&run).join("\n");
        assert!(text.contains("v2 (downgrade from v6)"), "{text}");

        let run = camera_run_at(2, &camera_recorded(2, DropletStatus::Partial));
        let step = step_of(&run);
        assert_eq!(step["action"], "repair");
        assert_eq!(step["from_version"], 2);
        let text = dry_run_lines(&run).join("\n");
        assert!(text.contains("v2 (repair, recorded at v2)"), "{text}");

        // A whole record of the shipped version has no step.
        let run = camera_run_at(2, &camera_recorded(2, DropletStatus::Applied));
        assert_eq!(dry_run_json(&run)["apply"], serde_json::json!([]));
        assert_eq!(
            dry_run_json(&run)["already_applied"][0],
            "intel-ipu6-camera"
        );
    }

    fn nvidia_discovery(droplet: &Droplet) -> Discovery {
        Discovery {
            droplets: vec![DiscoveredDroplet {
                droplet: droplet.clone(),
                path: fixture("nvidia/droplet.yaml"),
                source: DropletSource::Dir,
                access: None,
            }],
            issues: Vec::new(),
            ..Default::default()
        }
    }

    // Without a pacman database every package is listed as to add, and
    // the report says so.
    #[test]
    fn test_dry_run_unreadable_packages_lists_every_package() {
        let mut facts = camera_options().system_facts();
        let droplet = Droplet::from_yaml(&fixture("nvidia/droplet.yaml")).unwrap();
        facts.packages = Err("not readable".to_string());
        let discovery = nvidia_discovery(&droplet);
        let mut hw = camera_options().hardware().unwrap();
        hw.pci_devices[0].vendor = droplet_vendor(&droplet);

        // The nvidia fixture is limited to the community, pro and
        // enterprise editions.
        let run = plan(&discovery, &hw, &facts, &State::new(), Edition::Pro).unwrap();
        assert_eq!(run.steps.len(), 1, "{:?}", run.result);
        let step = &run.steps[0];
        assert_eq!(step.packages_to_add, names(&droplet.packages.install));
        assert!(step.packages_present.is_empty());
        // No kernel check: no kernel listed.
        assert!(step.checked_kernels.is_empty());
        // Patches sorted by target.
        let targets: Vec<_> = step.patches.iter().map(|p| p.target.as_str()).collect();
        let mut sorted = targets.clone();
        sorted.sort();
        assert_eq!(targets, sorted);
        assert_eq!(step.patches.len(), droplet.patches.len());

        let json = dry_run_json(&run);
        assert_eq!(json["installed_packages"], "unreadable");
        assert_eq!(json["boot_image"], "not-needed");
        assert!(dry_run_lines(&run)
            .join("\n")
            .contains("installed packages not readable"));
    }

    // The dry run of the nvidia fixture shows its one patch target,
    // the droplet's own 40-droplet file, in the stable JSON; no script key
    // is left.
    #[test]
    fn test_dry_run_shows_the_40_droplet_target() {
        let facts = camera_options().system_facts();
        let droplet = Droplet::from_yaml(&fixture("nvidia/droplet.yaml")).unwrap();
        let discovery = nvidia_discovery(&droplet);
        let mut hw = camera_options().hardware().unwrap();
        hw.pci_devices[0].vendor = droplet_vendor(&droplet);

        let run = plan(&discovery, &hw, &facts, &State::new(), Edition::Pro).unwrap();
        let json = dry_run_json(&run);
        assert_eq!(
            json["apply"][0]["patches"],
            serde_json::json!([{
                "target": "/etc/hyprnux/hyprland.d/40-droplet-nvidia.lua",
                "mode": "append",
                "file": "patches/hyprland.lua",
            }])
        );
        assert!(json["apply"][0].get("post_apply_script").is_none());
        assert!(dry_run_lines(&run).join("\n").contains(
            "patch /etc/hyprnux/hyprland.d/40-droplet-nvidia.lua (append, from patches/hyprland.lua)"
        ));
    }

    // The nvidia fixture now lists `community` (was `core`): it is
    // planned in the community edition too.
    #[test]
    fn test_nvidia_fixture_planned_in_community() {
        let facts = camera_options().system_facts();
        let droplet = Droplet::from_yaml(&fixture("nvidia/droplet.yaml")).unwrap();
        let mut hw = camera_options().hardware().unwrap();
        hw.pci_devices[0].vendor = droplet_vendor(&droplet);
        let discovery = nvidia_discovery(&droplet);
        let run = plan(&discovery, &hw, &facts, &State::new(), Edition::Community).unwrap();
        assert_eq!(run.steps.len(), 1);
    }

    // The dry run shows a droplet with patches and files, each with its
    // target, mode and source.
    #[test]
    fn test_dry_run_shows_droplet_with_patches_and_files() {
        let facts = camera_options().system_facts();
        let hw = camera_options().hardware().unwrap();
        let vendor = hw.pci_devices[0].vendor.to_string();
        let droplet = Droplet::from_yaml_str(
            &format!(
                "name: cam\nversion: 1\ndescription: \"test\"\n\
                 selectors:\n  - type: pci\n    vendor: \"{vendor}\"\n\
                 patches:\n  /etc/hyprnux/hyprland.d/40-droplet-cam.lua:\n    \
                 mode: append\n    file: patches/p.lua\n\
                 files:\n  - source: files/x.yaml\n    target: /etc/libcamera/ipa/x.yaml\n"
            ),
            Path::new("droplet.yaml"),
        )
        .unwrap();
        let discovery = Discovery {
            droplets: vec![DiscoveredDroplet {
                droplet,
                path: PathBuf::from("cam/droplet.yaml"),
                source: DropletSource::Dir,
                access: None,
            }],
            issues: Vec::new(),
            ..Default::default()
        };

        let run = plan(&discovery, &hw, &facts, &State::new(), Edition::Community).unwrap();
        assert_eq!(run.steps.len(), 1);
        assert_eq!(run.steps[0].name, "cam");
        let text = dry_run_lines(&run).join("\n");
        assert!(
            text.contains(
                "patch /etc/hyprnux/hyprland.d/40-droplet-cam.lua (append, from patches/p.lua)"
            ),
            "{text}"
        );
        assert!(
            text.contains("file /etc/libcamera/ipa/x.yaml (0644, from files/x.yaml)"),
            "{text}"
        );
        assert_eq!(
            dry_run_json(&run)["apply"][0]["files"],
            serde_json::json!([{
                "target": "/etc/libcamera/ipa/x.yaml",
                "mode": "0644",
                "source": "files/x.yaml",
            }])
        );
    }

    /// A discovered droplet named `name`, from `source`, matching the
    /// camera fixture, with `tail` added to its YAML.
    fn from_source(name: &str, source: DropletSource, tail: &str) -> DiscoveredDroplet {
        let hw = camera_options().hardware().unwrap();
        let vendor = hw.pci_devices[0].vendor.to_string();
        let droplet = Droplet::from_yaml_str(
            &format!(
                "name: {name}\nversion: 1\ndescription: \"test\"\n\
                 selectors:\n  - type: pci\n    vendor: \"{vendor}\"\n{tail}"
            ),
            Path::new("droplet.yaml"),
        )
        .unwrap();
        DiscoveredDroplet {
            droplet,
            path: PathBuf::from(format!("{name}/droplet.yaml")),
            source,
            access: None,
        }
    }

    // A system droplet `a` that requires `b`, where `b` comes from a local
    // folder read without applying it: `b` is left out before the resolution,
    // so it does not satisfy the requirement and `a` gets no step; the run
    // names both.
    #[test]
    fn test_local_droplet_satisfies_no_requirement() {
        let facts = camera_options().system_facts();
        let hw = camera_options().hardware().unwrap();
        let discovery = Discovery {
            droplets: vec![
                from_source("a", DropletSource::System, "requires: [b]\n"),
                from_source("b", DropletSource::Dir, ""),
            ],
            issues: Vec::new(),
            ..Default::default()
        };
        let error = match plan(&discovery, &hw, &facts, &State::new(), Edition::Community) {
            Ok(run) => panic!("a planned with b from a local folder: {:?}", run.steps),
            Err(e) => e.to_string(),
        };
        assert!(error.contains("'a'") && error.contains("'b'"), "{error}");
    }

    // A local droplet next to the system ones is listed in
    // `excluded` with its source, never as a step, and conflicts with no
    // system droplet.
    #[test]
    fn test_local_droplet_listed_excluded_never_planned() {
        let facts = camera_options().system_facts();
        let hw = camera_options().hardware().unwrap();
        let discovery = Discovery {
            droplets: vec![
                from_source("a", DropletSource::System, ""),
                from_source("b", DropletSource::Dir, "conflicts: [a]\n"),
            ],
            issues: Vec::new(),
            ..Default::default()
        };
        let run = plan(&discovery, &hw, &facts, &State::new(), Edition::Community).unwrap();
        let steps: Vec<_> = run.steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(steps, vec!["a"]);
        let json = dry_run_json(&run);
        assert_eq!(json["excluded"][0]["name"], "b");
        assert_eq!(
            json["excluded"][0]["reason"],
            "NonSystemSource { source: \"local\" }"
        );
    }

    // Each droplet to apply carries what it requires, in the plan
    // order (required first); `--only` keeps one step and refuses a droplet
    // whose requirement is not applied, as the real install does.
    #[test]
    fn test_dry_run_requires_and_only() {
        let facts = camera_options().system_facts();
        let hw = camera_options().hardware().unwrap();
        let discovery = Discovery {
            droplets: vec![
                from_source("face-gaze", DropletSource::System, "requires: [face]\n"),
                from_source("face", DropletSource::System, ""),
                from_source("colour", DropletSource::System, ""),
            ],
            issues: Vec::new(),
            ..Default::default()
        };
        let run = plan(&discovery, &hw, &facts, &State::new(), Edition::Community).unwrap();
        let json = dry_run_json(&run);
        let apply: Vec<_> = json["apply"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| (a["name"].as_str().unwrap(), a["requires"].clone()))
            .collect();
        let face = apply.iter().position(|(n, _)| *n == "face").unwrap();
        let gaze = apply.iter().position(|(n, _)| *n == "face-gaze").unwrap();
        assert!(face < gaze, "{apply:?}");
        assert_eq!(apply[gaze].1, serde_json::json!(["face"]));
        assert_eq!(apply[face].1, serde_json::json!([]));

        let error = plan::only(
            run.clone(),
            &DropletName::new("face-gaze".to_string()).unwrap(),
            &State::new(),
            Edition::Community,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("requires face"), "{error}");
        let narrowed = plan::only(
            run,
            &DropletName::new("colour".to_string()).unwrap(),
            &State::new(),
            Edition::Community,
        )
        .unwrap();
        let json = dry_run_json(&narrowed);
        assert_eq!(json["apply"].as_array().unwrap().len(), 1);
        assert_eq!(json["apply"][0]["name"], "colour");
    }

    /// A whole record of the system droplet `name`, at `version`.
    fn system_record(name: &str, version: u32) -> AppliedDroplet {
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
            status: DropletStatus::Applied,
            run: String::new(),
        }
    }

    // `install --dry-run --upgrade-only` shows the plan the real run applies:
    // the upgrade of a droplet applied whole, and neither the install of a
    // droplet nothing records nor a droplet already at its shipped version.
    #[test]
    fn test_dry_run_upgrade_only_shows_the_upgrades_alone() {
        let facts = camera_options().system_facts();
        let hw = camera_options().hardware().unwrap();
        let discovery = Discovery {
            droplets: vec![
                from_source("face", DropletSource::System, ""),
                from_source("colour", DropletSource::System, ""),
                from_source("depth", DropletSource::System, ""),
            ],
            issues: Vec::new(),
            ..Default::default()
        };
        let mut state = State::new();
        state.add_droplet(system_record("face", 0));
        state.add_droplet(system_record("colour", 1));
        let run = plan(&discovery, &hw, &facts, &state, Edition::Community).unwrap();
        let mut actions: Vec<String> = dry_run_json(&run)["apply"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| format!("{} {}", a["name"].as_str().unwrap(), a["action"]))
            .collect();
        actions.sort();
        assert_eq!(actions, vec!["depth \"install\"", "face \"upgrade\""]);

        let json = dry_run_json(&plan::upgrades_only(run, &state));
        let apply = json["apply"].as_array().unwrap();
        assert_eq!(apply.len(), 1, "{json}");
        assert_eq!(apply[0]["name"], "face");
        assert_eq!(apply[0]["action"], "upgrade");
        assert_eq!(apply[0]["from_version"], 0);
    }

    /// The fingerprint reader droplet this package ships, alone in a
    /// discovery.
    fn reader_discovery() -> Discovery {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../droplets/fingerprint-reader/droplet.yaml");
        Discovery {
            droplets: vec![DiscoveredDroplet {
                droplet: Droplet::from_yaml(&path).unwrap(),
                path,
                source: DropletSource::Dir,
                access: None,
            }],
            issues: Vec::new(),
            ..Default::default()
        }
    }

    // With a reader and fprintd already installed, the dry run lists the
    // droplet and adds no package; without fprintd it adds it; without a
    // reader the droplet is not in the plan.
    #[test]
    fn test_dry_run_of_the_fingerprint_droplet_adds_no_installed_package() {
        let discovery = reader_discovery();
        let mut hw = camera_options().hardware().unwrap();
        hw.fingerprint_reader = true;
        let mut facts = camera_options().system_facts();

        facts.packages = Ok(["fprintd".to_string()].into_iter().collect());
        let run = plan(&discovery, &hw, &facts, &State::new(), Edition::Community).unwrap();
        assert_eq!(run.steps.len(), 1, "{:?}", run.result);
        let step = &run.steps[0];
        assert_eq!(step.name.as_str(), "fingerprint-reader");
        assert!(step.packages_to_add.is_empty());
        assert_eq!(step.packages_present, ["fprintd"]);
        assert!(step.patches.is_empty() && step.files.is_empty());
        let text = dry_run_lines(&run).join("\n");
        assert!(text.contains("already installed: fprintd"), "{text}");
        assert!(!text.contains("packages to add"), "{text}");

        facts.packages = Ok(Default::default());
        let run = plan(&discovery, &hw, &facts, &State::new(), Edition::Community).unwrap();
        assert_eq!(run.steps[0].packages_to_add, ["fprintd"]);
        let text = dry_run_lines(&run).join("\n");
        assert!(text.contains("packages to add: fprintd"), "{text}");

        hw.fingerprint_reader = false;
        let run = plan(&discovery, &hw, &facts, &State::new(), Edition::Community).unwrap();
        assert!(run.steps.is_empty(), "{:?}", run.result);
    }

    /// The PCI vendor the first selector of `droplet` asks for.
    fn droplet_vendor(droplet: &Droplet) -> hyprnux_droplet_core::core::types::PciVendorId {
        use hyprnux_droplet_core::core::selector::Selector;
        match &droplet.selectors[0] {
            Selector::Pci { vendor, .. } => vendor.clone(),
            other => panic!("unexpected selector {other:?}"),
        }
    }
}

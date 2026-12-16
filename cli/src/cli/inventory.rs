//! `inventory`: what this computer has and what each droplet would do about
//! it. The command is read-only and needs no root, except with the hidden
//! `--write` (below). With `--json` it prints the typed value of the core
//! (`core::inventory`, schema 1, described in `docs/SETTINGS-CONTRACT.md`);
//! without it, a short English summary for a person.
//!
//! Unlike `status`, which is made to be pasted into a public report and
//! shows device counts only, `inventory` names the maker and the model of the
//! machine: the user reads their own computer in their own Settings. It never
//! shows the BIOS version or the CPU.
//!
//! The Settings pages run as the person in a sandbox that reads neither
//! `/sys`, `/etc` nor `/var` and cannot start this command, so root writes
//! the same value as `inventory.json` in the run folder (see
//! `docs/SETTINGS-CONTRACT.md`): `inventory --write` at boot, and
//! [`refresh`] after every command that changes the state and after the
//! pacman hook. Reading takes no run lock of the engine and starts no
//! network: the state is one file replaced by a rename, and the one process
//! is the read-only listing of pending updates, which the hook does not ask
//! (it runs while pacman holds its transaction).

use std::path::Path;

use colored::Colorize;
use hyprnux_droplet_core::catalog::overlay::{lay_over_system, system_block};
use hyprnux_droplet_core::catalog::reader::CatalogRead;
use hyprnux_droplet_core::core::devices;
use hyprnux_droplet_core::core::discovery::{discover, install_sources_for, Discovery};
use hyprnux_droplet_core::core::edition::Edition;
use hyprnux_droplet_core::core::inventory::{self, Inventory};
use hyprnux_droplet_core::core::system::SystemUpdates;
use hyprnux_droplet_core::engine::operation::{OperationWriter, INVENTORY_FILE};
use hyprnux_droplet_core::engine::state::State;
use hyprnux_droplet_core::repo::config::RepoConfig;

use super::sources::{print_issues, ReadOptions};

/// Who asks for the inventory file to be written again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refresh {
    /// A command that changed the state, or `op`, once it has ended.
    AfterChange,
    /// The pacman hook, which runs while pacman holds its transaction: no
    /// process is started, and a machine with no edition is skipped in
    /// silence, as the compatibility check that comes with it does.
    Hook,
}

pub fn cmd_inventory(json: bool, read: &ReadOptions, write: bool) -> anyhow::Result<()> {
    if write {
        return cmd_inventory_write(json, read);
    }
    let edition = read.edition()?;
    let state = read.state()?;
    let inventory = collect(read, edition, &state)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&inventory)?);
    } else {
        for line in inventory_lines(&inventory) {
            println!("{line}");
        }
    }

    Ok(())
}

/// `inventory --write`, run as root by the boot unit: the value `--json`
/// gives for this machine, written as `inventory.json`. It reads `/` only and
/// prints nothing on standard output. What stops it from building the
/// inventory (no edition, an unreadable state) is an error, so that the unit
/// shows as failed; a file that cannot be written is a warning on standard
/// error and never changes the exit code.
fn cmd_inventory_write(json: bool, read: &ReadOptions) -> anyhow::Result<()> {
    if json || read.is_set() {
        anyhow::bail!(
            "--write reads this machine at / only: it takes no --json, --droplets-dir or --sysroot"
        );
    }
    let edition = Edition::for_real_install()?;
    let state = State::load()?;
    write_collected(
        &OperationWriter::system(),
        &ReadOptions::default(),
        edition,
        &state,
        true,
        true,
    )
}

/// Builds the inventory and publishes it. `Err` only when it could not be
/// built; the write is [`publish`], which never fails the caller.
fn write_collected(
    writer: &OperationWriter,
    read: &ReadOptions,
    edition: Edition,
    state: &State,
    ask_pacman: bool,
    say: bool,
) -> anyhow::Result<()> {
    let inventory = collect_with(read, edition, state, ask_pacman, say)?;
    publish(writer, &inventory);
    Ok(())
}

/// Writes `inventory.json`. A failure is one line on standard error, in the
/// form of `check-compat`'s, and nothing more: `false` says it, and no caller
/// lets it change an exit code.
fn publish(writer: &OperationWriter, inventory: &Inventory) -> bool {
    match writer.write_inventory(inventory) {
        Ok(()) => true,
        Err(error) => {
            not_written(&error);
            false
        }
    }
}

fn not_written(error: &dyn std::fmt::Display) {
    eprintln!("inventory: {INVENTORY_FILE} is not written ({error})");
}

/// Writes `inventory.json` again, as root, after something changed. It is
/// called once, by `execute`, after the commands that change the state, by
/// `op` before it closes its file, and by `check-compat`: the state is
/// already written when it runs, whether the change succeeded or not. Every
/// failure is a warning on standard error; nothing here changes an exit
/// code. It takes no run lock, and the hook does not even ask pacman.
pub(super) fn refresh(mode: Refresh) {
    let edition = match Edition::for_real_install() {
        Ok(edition) => edition,
        Err(_) if mode == Refresh::Hook => return,
        Err(error) => return not_written(&error),
    };
    let state = match State::load() {
        Ok(state) => state,
        Err(error) => return not_written(&error),
    };
    let ask_pacman = mode == Refresh::AfterChange;
    let read = ReadOptions::default();
    if let Err(error) = write_collected(
        &OperationWriter::system(),
        &read,
        edition,
        &state,
        ask_pacman,
        false,
    ) {
        not_written(&format!("the inventory cannot be built: {error}"));
    }
}

/// Reads the machine and the droplet sources, then assembles the inventory.
/// The edition and the state come from the caller, so a test can give its
/// own; the command reads them the way every read-only command does. Nothing
/// is written.
pub(super) fn collect(
    read: &ReadOptions,
    edition: Edition,
    state: &State,
) -> anyhow::Result<Inventory> {
    collect_with(read, edition, state, true, true)
}

/// [`collect`], with a say in what it asks and prints. `ask_pacman` false
/// leaves the listing of pending updates unasked (its answer is then
/// `Unknown`, as under a read flag); `say` false keeps the discovery issues,
/// the notes and the warnings off standard error, for a caller whose own
/// command has already printed them.
fn collect_with(
    read: &ReadOptions,
    edition: Edition,
    state: &State,
    ask_pacman: bool,
    say: bool,
) -> anyhow::Result<Inventory> {
    let root = read.sysroot.as_deref().unwrap_or(Path::new("/"));
    let hardware = read.hardware()?;
    let system = read.system_facts();
    // Asked only on the real root, silently: Settings calls the inventory
    // often, and a droplet an install would set aside for pending system
    // updates shows the same code here.
    let updates = if ask_pacman {
        read.updates()
    } else {
        SystemUpdates::Unknown
    };
    let scan = devices::scan(root);
    let (found, catalog) = discover_droplets(read, edition, state, say)?;
    if say {
        print_issues(&found);
        for note in &system.notes {
            eprintln!("{} {}", "!".yellow(), note);
        }
    }
    let mut inventory =
        inventory::assemble(edition, &hardware, &scan, &found, &system, state, updates);
    // The block of the catalogue is a view of the store as it was read just
    // now, so it is set here, where the read is, and not by the assembly.
    inventory.catalog = catalog.as_ref().and_then(system_block);
    Ok(inventory)
}

/// The droplets the inventory talks about. A read flag moves the read, as for
/// `plan`: `--droplets-dir` is the only source, `--sysroot` moves the system
/// folder. With no flag the sources are exactly the ones a real install
/// reads (the system folder, and the `local_apply` folders root allowed in
/// repos.yaml), so a droplet the inventory calls available is one `install`
/// would apply.
///
/// With no read flag the catalogue of the machine is laid over what the
/// sources found, as it is for an install, and what the store said comes
/// back for the `catalog` block. With a read flag there is none: the store
/// is the machine's, not the tree's.
fn discover_droplets(
    read: &ReadOptions,
    edition: Edition,
    state: &State,
    say: bool,
) -> anyhow::Result<(Discovery, Option<CatalogRead>)> {
    if read.is_set() {
        return Ok((discover(&read.sources()?), None));
    }
    let (local, warning) = RepoConfig::for_real_install();
    if let (true, Some(warning)) = (say, warning) {
        eprintln!("{} {}", "!".yellow(), warning);
    }
    let found = discover(&install_sources_for(local.as_ref()));
    let laid = lay_over_system(found, edition, &state.applied_droplets);
    Ok((laid.discovery, Some(laid.read)))
}

/// The word of a closed value as the JSON spells it.
fn word(value: serde_json::Result<serde_json::Value>) -> String {
    match value {
        Ok(serde_json::Value::String(word)) => word,
        _ => "?".to_string(),
    }
}

/// `inventory` as text: the computer, one line per device, one per droplet
/// with its state, then the last run. The same content as the JSON, less the
/// fields only a program reads.
pub(super) fn inventory_lines(inventory: &Inventory) -> Vec<String> {
    let machine = &inventory.machine;
    let named: Vec<&str> = [
        &machine.vendor,
        &machine.model,
        &machine.version,
        &machine.family,
    ]
    .into_iter()
    .flatten()
    .map(String::as_str)
    .collect();
    let computer = if named.is_empty() {
        "unknown".to_string()
    } else {
        named.join(", ")
    };

    let mut lines = vec![
        format!("Computer: {computer}"),
        format!("Edition: {}", inventory.edition),
    ];
    if inventory.resolution_error {
        lines.push(
            "Note: the droplets conflict or miss a requirement; states below follow \
             the hardware and the edition only"
                .to_string(),
        );
    }

    lines.push(String::new());
    lines.push(
        format!("Devices ({})", inventory.devices.len())
            .bold()
            .to_string(),
    );
    if inventory.devices.is_empty() {
        lines.push("  None".to_string());
    }
    for device in &inventory.devices {
        let mut line = format!(
            "  {} ({}): {}",
            device.name,
            device.id,
            word(serde_json::to_value(device.state))
        );
        if let Some(driver) = &device.driver {
            line.push_str(&format!(", driver {driver}"));
        }
        if let (Some(droplet), Some(state)) = (&device.droplet, device.droplet_state) {
            line.push_str(&format!(
                ", droplet {droplet} ({})",
                word(serde_json::to_value(state))
            ));
        }
        lines.push(line);
    }

    lines.push(String::new());
    lines.push(
        format!("Droplets ({})", inventory.droplets.len())
            .bold()
            .to_string(),
    );
    if inventory.droplets.is_empty() {
        lines.push("  None".to_string());
    }
    for droplet in &inventory.droplets {
        let mut line = format!(
            "  {}: {}",
            droplet.name,
            word(serde_json::to_value(droplet.state))
        );
        if let Some(family) = droplet.family {
            line.push_str(&format!(" [{}]", family.as_str()));
        }
        if !droplet.blocked.is_empty() {
            let codes: Vec<String> = droplet
                .blocked
                .iter()
                .map(|code| word(serde_json::to_value(code)))
                .collect();
            line.push_str(&format!(", blocked: {}", codes.join(", ")));
        }
        if !droplet.shipped {
            line.push_str(", no longer shipped");
        }
        lines.push(line);
    }

    lines.push(String::new());
    match &inventory.last_run {
        None => lines.push("Last run: none".to_string()),
        Some(last) if last.undoable => lines.push(format!(
            "Last run: {}, can be undone ({})",
            last.at,
            last.droplets.join(", ")
        )),
        Some(last) => {
            let reason = last
                .reason
                .map_or_else(|| "?".to_string(), |r| word(serde_json::to_value(r)));
            lines.push(format!(
                "Last run: {}, cannot be undone ({reason})",
                last.at
            ));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyprnux_droplet_core::core::types::{DropletName, PackageName};
    use hyprnux_droplet_core::engine::state::{AppliedDroplet, StateSnapshot};
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    /// Set `HYPRNUX_BLESS_INVENTORY=1` to write the golden file from the
    /// current output instead of comparing with it. Review the diff of
    /// `tests/golden/inventory-v1.json` before committing it: it is the
    /// contract with Settings.
    const BLESS_VAR: &str = "HYPRNUX_BLESS_INVENTORY";

    /// The golden file. It is not under `tests/fixtures/`.
    fn golden_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/golden/inventory-v1.json")
    }

    /// Creates `relative` under `root` one folder at a time, each 0755 whatever
    /// the umask, so the droplet source passes its owner and mode checks.
    fn make_dir(root: &Path, relative: &str) -> PathBuf {
        let mut dir = root.to_path_buf();
        for part in relative.split('/') {
            dir.push(part);
            if !dir.exists() {
                std::fs::create_dir(&dir).unwrap();
            }
            std::fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        }
        dir
    }

    /// Writes `text` to `relative` under `root`, 0644.
    fn put(root: &Path, relative: &str, text: &str) {
        let (folder, name) = relative.rsplit_once('/').unwrap();
        let path = make_dir(root, folder).join(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
    }

    /// One PCI device (Intel, `device`, `class`) with an optional driver link.
    fn add_pci(root: &Path, slot: &str, device: &str, class: &str, driver: Option<&str>) {
        let base = format!("sys/bus/pci/devices/{slot}");
        put(root, &format!("{base}/vendor"), "0x8086\n");
        put(root, &format!("{base}/device"), &format!("0x{device}\n"));
        put(root, &format!("{base}/class"), &format!("0x{class}\n"));
        if let Some(driver) = driver {
            // Like sysfs: a link to the driver's folder, never followed.
            std::os::unix::fs::symlink(
                format!("../../../../bus/pci/drivers/{driver}"),
                root.join(&base).join("driver"),
            )
            .unwrap();
        }
    }

    /// A droplet of the system folder of the test tree.
    fn add_droplet(root: &Path, name: &str, yaml: &str) {
        put(
            root,
            &format!("usr/share/hyprnux/droplets/{name}/droplet.yaml"),
            yaml,
        );
    }

    /// A made-up machine: an IPU6 camera bridge with its driver, an integrated
    /// GPU and a Wi-Fi adapter with theirs, an infrared sensor known to ACPI
    /// only, firmware texts (BIOS and CPU included, to see them stay out), a
    /// package database, and three droplets: one applied (see
    /// [`golden_state`]), one available, one for another edition.
    fn golden_tree() -> crate::test_dirs::Scratch {
        let root = crate::test_dirs::scratch("cli-inventory-");

        add_pci(&root, "0000:00:05.0", "7d19", "048000", Some("intel-ipu6"));
        add_pci(&root, "0000:00:02.0", "7d55", "030000", Some("i915"));
        add_pci(&root, "0000:00:14.3", "272b", "028000", Some("iwlwifi"));
        put(&root, "sys/bus/acpi/devices/HIMX1092:00/hid", "HIMX1092\n");
        put(&root, "sys/bus/acpi/devices/HIMX1092:00/status", "15\n");

        let dmi = "sys/class/dmi/id";
        put(&root, &format!("{dmi}/sys_vendor"), "Example Vendor\n");
        put(&root, &format!("{dmi}/product_name"), "21XX0000\n");
        put(
            &root,
            &format!("{dmi}/product_version"),
            "Example Laptop 1\n",
        );
        put(&root, &format!("{dmi}/bios_version"), "X.Y.Z\n");
        put(
            &root,
            "proc/cpuinfo",
            "vendor_id\t: ExampleCpuVendor\ncpu family\t: 6\nmodel\t\t: 1\nmodel name\t: Example CPU Model\n",
        );

        put(
            &root,
            "usr/share/hwdata/pci.ids",
            "# made-up names\n8086  Intel Corporation\n\t272b  Example Wi-Fi Adapter\n\t7d19  Example IPU Camera Bridge\n\t7d55  Example Integrated Graphics\n",
        );
        make_dir(&root, "var/lib/pacman/local/hyprnux-camera-stack-1.0-1");

        add_droplet(
            &root,
            "camera-ipu6",
            "name: camera-ipu6\nversion: 1\ndescription: \"Camera settings for the Intel IPU6 camera bridge\"\nfamily: camera\nselectors:\n  - type: pci\n    vendor: \"8086\"\n    device: \"7d19\"\npackages:\n  install:\n    - hyprnux-camera-stack\n",
        );
        add_droplet(
            &root,
            "camera-hm1092-ir",
            "name: camera-hm1092-ir\nversion: 1\ndescription: \"Built-in infrared camera behind the IPU6 camera bridge\"\nfamily: infrared\nrequires: [camera-ipu6]\nselectors:\n  - type: pci\n    vendor: \"8086\"\n    device: \"7d19\"\n  - type: acpi\n    hid: HIMX1092\npackages:\n  install:\n    - hyprnux-camera-ir-dkms\n",
        );
        add_droplet(
            &root,
            "wifi-pro-tuning",
            "name: wifi-pro-tuning\nversion: 1\ndescription: \"Wi-Fi tuning for managed fleets\"\nfamily: wifi\nconditions:\n  edition: [pro]\nselectors:\n  - type: pci\n    vendor: \"8086\"\n    device: \"272b\"\npackages:\n  install:\n    - hyprnux-wifi-tuning\n",
        );
        root
    }

    /// The state of that machine: `camera-ipu6` applied by one install run.
    fn golden_state() -> State {
        let at: chrono::DateTime<chrono::Utc> = "2026-12-07T09:30:00Z".parse().unwrap();
        let command = "0123456789abcdef0123456789abcdef";
        let mut state = State::new();
        state.applied_droplets = vec![AppliedDroplet {
            name: DropletName::new("camera-ipu6".to_string()).unwrap(),
            version: 1,
            applied_at: at,
            patches: Vec::new(),
            packages_added: vec![PackageName::new("hyprnux-camera-stack".to_string()).unwrap()],
            packages_listed: Vec::new(),
            repo: "system".to_string(),
            source_sha256: None,
            files: Vec::new(),
            dirs: Vec::new(),
            status: Default::default(),
            run: command.to_string(),
        }];
        state.history = vec![StateSnapshot {
            timestamp: at,
            operation: "install".to_string(),
            droplets: vec!["camera-ipu6".to_string()],
            command: command.to_string(),
        }];
        state
    }

    /// What the command computes for [`golden_tree`]: the same `collect` it
    /// calls, with the edition and the state given.
    fn golden_inventory() -> Inventory {
        let tree = golden_tree();
        let read = ReadOptions {
            droplets_dir: None,
            sysroot: Some(tree.to_path_buf()),
        };
        collect(&read, Edition::Community, &golden_state()).unwrap()
    }

    // The JSON of `inventory --json` is the contract with Settings: this
    // file is its schema 1 on a made-up machine. A change that moves it
    // either is a mistake or raises the schema (see docs/SETTINGS-CONTRACT.md).
    #[test]
    fn test_inventory_matches_golden_file() {
        let inventory = golden_inventory();
        let golden = golden_path();

        // Bless path: write the file instead of comparing with it. The typed
        // value is written as is, so the keys keep the contract's order.
        if std::env::var_os(BLESS_VAR).is_some_and(|v| v == "1") {
            std::fs::create_dir_all(golden.parent().unwrap()).unwrap();
            let text = serde_json::to_string_pretty(&inventory).unwrap();
            std::fs::write(&golden, format!("{text}\n")).unwrap();
            return;
        }

        let expected: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&golden).unwrap()).unwrap();
        let actual = serde_json::to_value(&inventory).unwrap();
        assert_eq!(
            actual,
            expected,
            "{BLESS_VAR}=1 rewrites {}; actual output:\n{}",
            golden.display(),
            serde_json::to_string_pretty(&actual).unwrap()
        );
        // No catalog yet: the key is absent, which Settings reads as "none".
        assert!(actual.get("catalog").is_none());
    }

    // The text names the computer, then a line per device and per droplet.
    #[test]
    fn test_inventory_text_lists_devices_and_droplets() {
        let text = inventory_lines(&golden_inventory()).join("\n");
        for expected in [
            "Computer: Example Vendor, 21XX0000, Example Laptop 1",
            "Edition: community",
            "Devices (4)",
            "Example IPU Camera Bridge (pci:0000:00:05.0): applied, driver intel-ipu6, droplet camera-ipu6 (applied)",
            "Built-in infrared camera (HIMX1092) (acpi:HIMX1092): available, droplet camera-hm1092-ir (available)",
            "Example Integrated Graphics (pci:0000:00:02.0): kernel_driver, driver i915",
            "Droplets (3)",
            "camera-ipu6: applied [camera]",
            "camera-hm1092-ir: available [infrared]",
            "wifi-pro-tuning: other_edition [wifi]",
            "Last run: 2026-12-07T09:30:00Z, can be undone (camera-ipu6)",
        ] {
            assert!(text.contains(expected), "{expected} missing in\n{text}");
        }
        for hidden in ["X.Y.Z", "ExampleCpuVendor", "Example CPU Model"] {
            assert!(!text.contains(hidden), "{hidden} in\n{text}");
        }
    }

    // A tree with nothing in it gives an empty inventory, never an error.
    #[test]
    fn test_inventory_of_an_empty_tree_is_empty() {
        let tree = crate::test_dirs::scratch("cli-inventory-empty-");
        let read = ReadOptions {
            droplets_dir: None,
            sysroot: Some(tree.to_path_buf()),
        };
        let inventory = collect(&read, Edition::Pro, &State::new()).unwrap();
        assert_eq!(inventory.edition, "pro");
        assert!(inventory.devices.is_empty());
        assert!(inventory.droplets.is_empty());
        assert_eq!(inventory.last_run, None);
        assert_eq!(inventory.machine.vendor, None);
        let text = inventory_lines(&inventory).join("\n");
        assert!(text.contains("Computer: unknown"), "{text}");
        assert!(text.contains("Last run: none"), "{text}");
    }

    /// The state word of the droplet `name` in an inventory's JSON.
    fn droplet_state(value: &serde_json::Value, name: &str) -> String {
        let row = value["droplets"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["name"] == name))
            .unwrap_or_else(|| panic!("{name} is not in the inventory"));
        row["state"].as_str().unwrap().to_string()
    }

    /// The names in `dir`, sorted.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    // The file is the value `--json` gives, as a file `0644` of root's
    // folder: after a change of the state, the next write holds the new
    // state, replaced whole, with no other file left but the lock.
    #[test]
    fn test_the_written_file_follows_the_state() {
        use std::os::unix::fs::MetadataExt;
        let tree = golden_tree();
        let read = ReadOptions {
            droplets_dir: None,
            sysroot: Some(tree.to_path_buf()),
        };
        let out = crate::test_dirs::scratch("cli-inventory-out-");
        let uid = std::fs::metadata(&*out).unwrap().uid();
        let folder = out.join("run");
        let writer = OperationWriter::new(folder.clone(), uid);
        let path = folder.join(INVENTORY_FILE);
        let read_back = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
        };

        write_collected(
            &writer,
            &read,
            Edition::Community,
            &State::new(),
            false,
            false,
        )
        .unwrap();
        let before = read_back();
        assert_eq!(droplet_state(&before, "camera-ipu6"), "available");

        // The install ran: the state now records the droplet.
        let state = golden_state();
        write_collected(&writer, &read, Edition::Community, &state, false, false).unwrap();
        let after = read_back();
        assert_eq!(droplet_state(&after, "camera-ipu6"), "applied");
        let expected = collect(&read, Edition::Community, &state).unwrap();
        assert_eq!(after, serde_json::to_value(&expected).unwrap());
        assert_eq!(after["schema"], 1);

        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o644);
        assert_eq!(names_in(&folder), [".lock", "inventory.json"]);
    }

    // A file that cannot be written is a warning for the caller to ignore:
    // the write says `false`, the build still returns `Ok`, and nothing is
    // left in the folder, whether it is writable by others or another
    // user's.
    #[test]
    fn test_a_write_that_fails_changes_nothing_for_the_caller() {
        use std::os::unix::fs::MetadataExt;
        let tree = golden_tree();
        let read = ReadOptions {
            droplets_dir: None,
            sysroot: Some(tree.to_path_buf()),
        };
        let out = crate::test_dirs::scratch("cli-inventory-fail-");
        let uid = std::fs::metadata(&*out).unwrap().uid();
        let folder = out.join("run");
        std::fs::create_dir(&folder).unwrap();
        std::fs::set_permissions(&folder, Permissions::from_mode(0o777)).unwrap();
        let state = State::new();
        let inventory = collect_with(&read, Edition::Community, &state, false, false).unwrap();

        let open = OperationWriter::new(folder.clone(), uid);
        assert!(!publish(&open, &inventory));
        assert!(write_collected(&open, &read, Edition::Community, &state, false, false).is_ok());

        std::fs::set_permissions(&folder, Permissions::from_mode(0o755)).unwrap();
        let stranger = OperationWriter::new(folder.clone(), uid + 1);
        assert!(!publish(&stranger, &inventory));
        assert!(
            write_collected(&stranger, &read, Edition::Community, &state, false, false).is_ok()
        );
        assert!(names_in(&folder).is_empty(), "{:?}", names_in(&folder));

        // A clean folder is written, and says so.
        assert!(publish(&OperationWriter::new(folder, uid), &inventory));
    }

    // `--write` reads this machine at `/` only: a read flag or `--json` is
    // refused before anything is read or written.
    #[test]
    fn test_write_takes_no_read_option_and_no_json() {
        let with = |droplets_dir, sysroot| ReadOptions {
            droplets_dir,
            sysroot,
        };
        let cases = [
            (false, with(Some(PathBuf::from("/d")), None)),
            (false, with(None, Some(PathBuf::from("/r")))),
            (true, ReadOptions::default()),
        ];
        for (json, read) in cases {
            let error = cmd_inventory(json, &read, true).unwrap_err().to_string();
            assert!(error.contains("--write"), "{error}");
        }
    }

    // The refresh takes no run lock, and the hook alone never asks pacman:
    // it runs while pacman holds its transaction.
    #[test]
    fn test_the_refresh_takes_no_run_lock_and_the_hook_asks_no_pacman() {
        let source = include_str!("inventory.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        for marker in [
            "RunLock",
            "lock_and_resume",
            "take_lock",
            "take_state",
            "resume_run",
            ".lock(",
            "Command::new",
            "curl",
        ] {
            assert!(!code.contains(marker), "{marker} in inventory.rs");
        }
        assert!(code.contains("let ask_pacman = mode == Refresh::AfterChange;"));
    }
}

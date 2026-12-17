# hyprnux-droplet Implementation Summary

## Project Status: ✅ COMPLETE

All 10 phases of the implementation plan have been successfully completed.

## Implementation Overview

### Phase 0: Project Setup ✅
- Cargo project initialized with all dependencies
- Module structure created (core, engine, repo, catalog, cli)
- Error handling with thiserror
- Comprehensive .gitignore

### Phase 1: Core Types ✅
- **Newtype wrappers** for type safety:
  - `DropletName`, `DropletVersion`
  - `PciVendorId`, `PciDeviceId`, `PciClass`
- **Selector enum** with matching logic:
  - PCI device matching (vendor, device, class, with an optional `not`)
  - DMI info matching with glob patterns
  - CPU info matching
  - ACPI and `family` (fingerprint reader) selectors
  - the `or` selector
- **Droplet struct** with YAML parsing and validation
- Unit tests covering all type operations

### Phase 2: Hardware Detection ✅
- **PCI device detection** from `/sys/bus/pci/devices`
- **DMI info detection** from `/sys/class/dmi/id`
- **CPU info detection** from `/proc/cpuinfo`
- Helper functions for sysfs/procfs reading
- Mock filesystem tests using tempfile

### Phase 3: Resolution Engine ✅
- **Scoring system**: Base 50 + bonuses for specificity
- **Exclusion handling**: Higher score wins
- **Conflict detection**: Explicit conflicts between droplets
- **Dependency validation**: Missing requirement detection
- **Topological sort**: Kahn's algorithm for correct order
- **Circular dependency detection**
- Resolution tests

### Phase 4: Patch Engine ✅
- **Marker-based patching**: `-- >>> DROPLET:name:BEGIN` and `-- <<< DROPLET:name:END` (Lua comments)
- **One patch mode left**: `append`, into the droplet's own
  `/etc/hyprnux/hyprland.d/40-droplet-<name>.lua`, created only; the
  prepend, insert and replace-block modes are refused on load
- **Reversible operations**: Clean patch removal
- **Checksum verification**: SHA256 integrity
- **Atomic file operations**: a staging folder, then a rename
- Patcher tests

### Phase 5: State Management ✅
- **YAML persistence** at `/etc/hyprnux/droplets/state.yaml`
- **AppliedDroplet tracking**: patches, packages, timestamps
- **History snapshots**: Last 10 runs; the droplets of one install share a command id
- **No backup copy**: written through a staging folder and a rename, `0644`, root-owned, 1 MiB at most
- **Undo**: disables every droplet of the last install, last applied first
- State management tests

### Phase 6: Repository config ✅
- **Repository configuration**: YAML-based at `/etc/hyprnux/droplets/repos.yaml`; it keeps `local_dirs`, `local_apply` and `local_owners`. A `repos` list written by an older version is read as it is and never used

### Phase 7: Package Management ✅
- **Pacman wrapper** (`engine/packages.rs`, `Pacman`):
  - started by `/usr/bin/pacman` only, environment cleared to
    `PATH=/usr/bin` and `LC_ALL=C`, folder `/`, input `/dev/null`
  - install: `-S --needed --noconfirm --`; only the packages it added
    (read from the pacman local database before and after) are recorded
  - remove: `-R --noconfirm --`, the added packages only
  - installed packages read from the local database, never by asking pacman
  - the one read-only query: `-Qu`, the pending updates, same path, environment,
    folder and input; its output is read with a bound, its error is dropped
- **Script execution** (removed since, kept here as history):
  - execute_script (from file)
  - execute_script_content (from string)
  - Automatic chmod +x
  - Phase tracking for errors
- Package tests (the script tests went with the script runner)

### Phase 8: CLI Implementation ✅
- **Info commands**:
  - `status`: Hardware + applied droplets
  - `list`: Available droplets (with --matching)
  - `plan`: Installation plan with resolution
  - `validate`: YAML validation
  - `inventory`: the hardware and droplets as JSON, for Settings
- **Repo commands**:
  - `list`: Show the local droplet folders
  - `local add/remove`: edit `local_dirs` of repos.yaml
  - `add/remove/sync`: refused with an error
- **Action commands**:
  - `install`: Full droplet application
  - `disable`: Remove its patch and files by proof + the packages it added
  - `upgrade`: Reinstall (no network)
  - `enable`: Force-enable one droplet
  - `undo`: Disable every droplet of the last install
  - Hidden: `op` (one change for Settings), `resume` (replay an interrupted run), `catalog` (the droplet catalogue)
  - `check-compat`: Pacman hook: reports applied droplets whose kernel modules are missing (never fails the transaction)
- **Features**:
  - JSON output support
  - Colored terminal output
  - Dry-run mode
  - Root privilege checking

### Phase 9: Distribution ✅
- **PKGBUILD**: Complete Arch package definition (now in the hyprnux-packages repository)
- **Pacman hook**: Post-transaction compatibility check
- **Systemd integration**:
  - first boot, resume, upgrade, inventory and catalogue units, and drop-ins for the first-boot assistant (`systemd/`); there is no timer
- **Default configuration**: repos.yaml.example
- **Documentation**: Comprehensive README.md

### Phase 10: Testing & Hardening ✅
- **Passing tests** across all modules
- **Release build verified**
- **Type safety** with newtype wrappers
- **Error handling** with thiserror
- **Memory safety** with Rust guarantees
- **Atomic operations** for file writes
- **Removal by proof** for the patch and files (no backup copies)

## Test Coverage

The tests are in the source files and in `tests/`; `cargo test --workspace` runs them (see [DEVELOPMENT.md](DEVELOPMENT.md)).

## Documentation

```
Documentation: ../README.md, IMPLEMENTATION.md (this file), the other files of docs/, inline docs
```

## Architecture Highlights

### Type Safety
- Newtype wrappers prevent mixing incompatible values
- Strong typing for PCI IDs, versions, names
- Compile-time guarantees

### Error Handling
- Comprehensive DropletError enum
- Proper error propagation with ?
- Detailed error messages with context

### Modularity
- Clear separation: core, engine, repo, catalog, cli
- Each module has focused responsibility
- Easy to extend and maintain

### Testability
- Unit tests in source files
- Mock filesystem for hardware tests
- Isolated test cases

### Safety
- Atomic file operations
- No backup copies: the patch and files are removed only while unchanged
- Reversible operations
- State tracking

## File Structure

The workspace layout, crate by crate, is in [WORKSPACE.md](WORKSPACE.md). The files the package installs besides the binaries:

```
hyprnux-droplet/
├── README.md                  # User documentation
├── CONTRIBUTING.md            # Rules for a change
├── docs/                      # Developer documentation (this file included)
├── droplets/                  # Hardware droplets shipped by the package
├── firstboot/
│   └── firstboot.sh          # The first-boot script
├── hooks/
│   ├── hyprnux-droplet.hook          # Pacman hook: check-compat
│   └── hyprnux-droplet-catalog.hook  # Pacman hook: catalogue search after a system update
├── systemd/                   # Units and drop-ins: first boot, resume, upgrade, inventory, catalogue
├── sysusers.d/, tmpfiles.d/   # The fetch user and the runtime folder
├── polkit/                    # The polkit policy of the Settings actions
├── settings/                  # The Settings pages, the helper and the live provider
└── config/
    └── repos.yaml.example    # Default config
```

## First-boot unit

`hyprnux-desktop` depends on this package, so every Hyprnux installation has `hyprnux-droplet-firstboot.service`, enabled by the package itself. It runs once the first-boot assistant is done (`/etc/hyprnux/.first-boot-done`): the assistant ends without a restart, and drop-ins this package adds to `hyprnux-firstboot.service` and to its console fallback, `hyprnux-firstboot-console.service` (`OnSuccess=`), start the unit in that same boot; later boots start it from its link until it is done. Never in the live ISO, and the login screen never waits for it.

A machine that has no such marker never runs the unit, even after it receives this package at an update. The engine needs the `hyprnux-edition-*` package of the edition, which sets the edition.

A run that a power cut or a crash left half done is finished at the next boot by `hyprnux-droplet-resume.service` (`hyprnux-droplet resume`), which starts only when the journal `/etc/hyprnux/droplets/journal.yaml` exists, before the unit above. It runs beside the login screen, which does not wait for it; the run lock keeps any other run out until the replay has ended.

### The script

`/usr/lib/hyprnux-droplet/firstboot` first reads `hyprnux-droplet install --dry-run --json`: the droplets to apply, in order (required ones first), each with its `requires` and its `action` (`install`, `upgrade`, `downgrade` or `repair`: the journal names it, the command run is the same; a plan without the field reads as an install). Then it runs `pacman -Sy`, `pacman -S --needed archlinux-keyring hyprnux-keyring` (the keyrings first, as the build image does) and `pacman -Su` once (so that the kernel is current when DKMS builds; the headers come with the droplets' own packages, `-Su` only upgrades what is installed), reads the plan again, since the update can bring a droplet or a kernel that makes one eligible, and runs one `hyprnux-droplet install --only <name>` per droplet.

With nothing to apply at first, it writes its marker and never starts pacman or the inhibitor: a machine with no covered hardware runs no system update here, unless that first plan carries `updates_pending: true` (droplets set aside until the system is current): then it goes on to the update and the second read decides, and when that second plan still says `updates_pending: true` the marker is not written at that boot (counted in `firstboot-attempts/.pending`; the fifth boot in a row gives up on those droplets, with a warning).

Every pacman call and every install runs under a blocking shutdown inhibitor (`systemd-inhibit --what=shutdown`, reason "Hyprnux installe les pilotes de votre matériel"): a shutdown or restart asked from the session is refused while it holds. Sleep is not blocked (a closed lid suspends pacman, it does not cut it).

A stop (`systemctl stop`, a shutdown that gets past the inhibitor) sends SIGINT to the script alone (`KillMode=mixed`): it lets the pacman or the install in progress finish, starts nothing more, counts nothing, writes no marker and logs "arrêt demandé, reprise au prochain démarrage"; the next boot goes on. The unit has 20 minutes (`TimeoutStopSec`) before systemd kills it.

Before every pacman step and every install the script looks at `/var/lib/pacman/db.lck`. If it exists while a pacman runs, or while any process keeps it open (libalpm holds it for the whole transaction; the script scans `/proc/*/fd`), it waits, 10 minutes at most, and counts nothing. With no pacman and no process holding it, the lock is an orphan (left by a cut pacman, whatever the clock says): the script removes it and says so in the journal; `firstboot --retry` does the same.

A stop between `pacman -Sy` and `pacman -Su` leaves the databases refreshed and the system not yet updated: do not install a package alone before the next boot, which runs the whole sequence again (`pacman -Syu` finishes it at once).

### Failures and counts

A droplet that fails blocks only the droplets that require it, which are skipped; the others still go. Attempts are counted per droplet: at its third failure a droplet is abandoned with its dependants, and what was applied stays applied. A droplet the engine says has no driver for the installed kernel series is "not applicable": nothing is counted and it is not tried again.

A failure before any droplet was tried (the plan, `pacman -Sy` that reached the servers but failed, for instance on a signature or a corrupt database, the keyring step or `pacman -Su`) consumes no droplet attempt and never writes the marker; it is counted on its own, and after five boots in a row the script pauses with a warning line at each boot and runs nothing.

Offline counts nothing and the next boot tries again. The test is strict: every `error:` line of pacman must be a download that did not reach a server (name, route, connection, time out), or the summary pacman writes after it ("failed to retrieve some files", "failed to synchronize all databases"); one other error line (a file conflict, a missing dependency, a full disk, a bad signature) makes it an ordinary failure, counted. The boots in a row that ended offline are counted apart (`firstboot-attempts/.offline`), never paused: from the fifth, each boot logs a warning with the `firstboot --retry` command. A pacman step that succeeds resets that count. The marker is written once nothing is left to try.

Everything goes to the journal, with each failed droplet, its exit code and its last line, and each skipped droplet with its prerequisite: `journalctl -u hyprnux-droplet-firstboot`.

### Restart flag

When the update or a droplet changed the kernel or installed or changed a DKMS package, the computer must restart for the modules to load (the camera drivers included): the script writes `/run/reboot-required` and `/run/reboot-required.pkgs` (names of the packages; `/run` is cleared by the restart) and ends its journal with a restart request. Nothing else in the distribution shows that flag yet.

### `install --only`

`install --only <name>` applies that droplet alone, whatever its action (install, upgrade, downgrade or repair), when it matches this machine and every droplet it requires is applied whole (a requirement recorded `partial` is not: repair it first with `install --only` on it); otherwise it refuses, with a non-zero exit, and changes nothing. The name is checked before anything else. It works with `--dry-run` and `--json`.

### Files

The unit's files are in `/var/lib/hyprnux/droplets`: `firstboot-done` (nothing left to try), `firstboot-attempts/` (one count per droplet that failed, `.run` for the boots that failed before any droplet, `.offline` for the boots in a row that ended offline) and `firstboot-output` (the last command's output). The engine's own state stays `/etc/hyprnux/droplets/state.yaml`.

`--retry` clears the counts and the marker and starts the unit. `disable` leaves the marker, so the next boot does not apply the droplets again; `firstboot --retry` lets it. A DKMS module goes with its package (Arch's DKMS removal hook).

## Upgrade, downgrade, repair

### Pending system updates

Before installing anything, the engine asks pacman, with the read-only `pacman -Qu` (it reads the databases already on disk and uses no network), whether system updates are waiting. If they are, each droplet whose install would run `pacman -S` (a package to add, or a DKMS package to install again, as a repair does) is set aside alone, with a message to update the system first (`sudo pacman -Syu`), and the others go on: nothing is installed by halves. A package held back with `IgnorePkg` does not count. When pacman cannot answer, the install goes on as before, with one warning line. `check-compat` never asks.

### Decision and take-out

`install` reads each droplet's record in the state and chooses install, upgrade, downgrade, repair or nothing (the table is in the [README](../README.md)). The plan names it: the JSON has `action` and `from_version` (null for an install) on each step.

Upgrade, downgrade and the repair of a `partial` record go the same way. The old version is taken out the way `disable` does it: each patch file and each file only while it is still what the install wrote, then the packages only the old version added and the new one does not list. The new version is then laid down by the ordinary journaled install. The packages both versions list stay installed and stay the droplet's own: a later `disable` removes them.

A droplet with `kernel.dkms_built` and no bootable kernel of that series fails first, with the old version untouched (exit 20, "not applicable"; exit 1 when the record is `partial`, a repair being still to finish), even when `skip_when_uncovered` names its DKMS package: that key is for a first laying down only.

### Repair of a module that is not built

A droplet the state records whole, at the shipped version, is a repair as well when a bootable kernel of its `kernel.dkms_built` series has no built copy of a module (a kernel update came after the build). That repair is not a replacement: nothing is taken out or laid down, and no patch, file or record is touched. Only the droplet's DKMS packages, the names in `packages.install` that end in `-dkms`, are installed again, without `--needed`, which makes DKMS build for every kernel with headers, and the check runs once more. The plan gives it a step only when the droplet lists at least one `-dkms` package and every one is installed; otherwise the droplet stays listed as already applied.

With system updates waiting, this reinstall is a `pacman -S` like any other: the droplet is set aside with the message to update the system first, and the reinstall itself asks again right before pacman and installs nothing while updates wait. If pacman fails or the module is still not built, the run reports the failure for that droplet (exit 1), the record stays applied whole and nothing else is changed. A series no kernel has gets no step, since only a new package can follow it.

### When the take-out is blocked

If the take-out finds a file or a patch file edited by hand (or a patch recorded without a creation proof), nothing of the new version is laid down: the droplet stays recorded `partial` with only what is left, naming the new version, the exit is 1, and the message gives the way out: the file to remove (copy it elsewhere first to keep its changes), then `sudo hyprnux-droplet install --only <name>` again, which repairs the droplet and lays the new version down. If the new version fails to lay down, it is rolled back, the droplet is recorded `partial` with the packages both versions list, and the next plan proposes a repair. The record, `partial` and naming the new version, stays all the time between the take-out and the new record (so the plan repairs the droplet from the new copy, even when the catalogue no longer lists the old one), so a cut at any point is resumed by the next writing command, then the plan says repair (or nothing, when the cut came after the new record was written), and a `disable` still removes the packages both versions list.

The removal of the old version has no history entry of its own: the install is the entry. `undo` after it therefore disables the version now applied; it does not bring the old one back. The route in the code is described in [CONTRIBUTING.md](../CONTRIBUTING.md).

### The boot upgrade

A machine already past its first boots (its `firstboot-done` marker is written) still receives the newer versions of the droplets it has applied: a second boot unit, `hyprnux-droplet-upgrade.service`, runs at every boot and upgrades only those droplets. It never installs a droplet the machine does not have or one you disabled, and it never repairs, downgrades or updates the system. A droplet whose upgrade cannot run (pacman is busy, the network is down) stays at its version, and the next boot tries again. The same upgrade can be done by hand with `sudo hyprnux-droplet upgrade`, or `install` or `install --only <name>`, which do more than the boot unit does.

## Local droplet folders

`local_dirs` entries are absolute, without `.` or `..`. `list`, `plan`, `validate` and `install --dry-run` read them after the system folder, at their own path (also under `--sysroot`), as `[local]`. The first source wins a name: system, then local; the copy ignored is reported. A local folder must be owned by root or by the user running the command, without a group or other write bit; when root reads, root alone, so a user's checkout is refused whole. The real `install` never reads them. While the system folder holds a droplet, `plan` lists a matching local droplet as `NonSystemSource`; with no system droplet, it plans the local ones as a preview. `--droplets-dir` stays the only source and ignores `local_dirs`.

**Applying local droplets (development machine only).** With `local_apply: true`, `install` (and `upgrade`) read the `local_dirs` folders too, first: a local droplet wins its name over the system copy, for every command (`list` shows `[local, applied]`, `plan` the source of each selected droplet, the losing copy is reported). Each local droplet applied prints a warning with its folder; the state records it as `repo: local:<folder>`. A folder not owned by root is still refused when root reads, unless its owner is in `local_owners`. Both keys are believed only from a `repos.yaml` owned by root, not writable by group or others, every folder above it too; otherwise they are dropped with a warning. Write them with one root line, idempotent: `hyprnux-droplet repo local add <dir> --apply --allow-user-owned` (`repo local remove <dir>` undoes it). Risk: whoever can write in that folder, or in a folder above it, gets root at the next `install`.

## State

State is stored in `/etc/hyprnux/droplets/state.yaml` (`0644`, root-owned, written by rename, no backup copy) and includes:

- Applied droplets with versions, `applied` or `partial` with the reason
- A proof of each patch and file written, so it is removed only while unchanged, and the folders the droplet created
- The packages each install added (only those are ever removed)
- Run history (last 10 runs); the droplets of one install share a command id, which `undo` reverts

## Pacman hook

The package installs a pacman hook that runs `hyprnux-droplet check-compat --quiet` after packages are installed, upgraded or removed. The `check-compat` command checks each applied droplet against the kernels the machine can boot, prints one line for each droplet that may no longer work (for example a DKMS module not built for a new kernel), writes `/run/org.hyprnux.droplet/compat.json` as root so that Settings looks again (and `inventory.json`, see below), and always exits 0 so that it never fails the transaction.

## Inventory file for Settings

The Settings pages run as the person in a sandbox that reads neither `/sys`, `/etc` nor `/var`, so they cannot run `hyprnux-droplet inventory --json`. Root writes its value as `/run/org.hyprnux.droplet/inventory.json` (the same path rules, lock and rename as `operation.json`, at most 1 MiB): at every boot by `hyprnux-droplet-inventory.service` (`inventory --write`, hidden, root only, no read flag), after every command that changes the state (`execute` in `cli/mod.rs` calls `inventory::refresh` once, success or failure), after `op install|remove|undo` just before the operation file closes, and by `check-compat`. The write after a pacman transaction asks pacman nothing. A write that fails is one line on standard error and never changes an exit code. The file is described in section 6 of `SETTINGS-CONTRACT.md`.

## Key Features Delivered

✅ Automatic hardware detection (PCI, DMI, CPU)
✅ Declarative YAML-based droplet definitions
✅ Intelligent conflict resolution with scoring
✅ Reversible marker-based file patching
✅ Package management integration
✅ State tracking with history
✅ Comprehensive CLI with JSON output
✅ Pacman hook integration
✅ Systemd units for first boot, resume, upgrade, inventory and the catalogue
✅ Complete test coverage
✅ Production-ready packaging

## Next Steps (Future Enhancements)

1. **Web UI**: Optional web interface for droplet management
2. **Metrics**: Collect usage statistics (opt-in)
3. **Advanced Selectors**: More hardware matching options
4. **Rollback**: Multi-level undo with snapshots
5. **Performance**: Optimize large repository scanning

## Conclusion

The `hyprnux-droplet` project is **complete and production-ready**. All planned features have been implemented, tested, and documented. The codebase is clean, well-structured, and follows Rust best practices. The tool is ready for packaging and deployment in Hyprnux systems.

**Final Status**: ✅ ALL PHASES COMPLETE
**Test Results**: ✅ PASSING (`cargo test --workspace`)
**Build Status**: ✅ SUCCESS

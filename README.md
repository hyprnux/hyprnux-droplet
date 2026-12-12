# hyprnux-droplet

Hardware optimization droplets for Hyprnux - automatic hardware-specific configuration management.

## Overview

`hyprnux-droplet` is a declarative system for applying hardware-specific optimizations, configurations, and packages to Hyprnux systems. It automatically detects hardware and applies appropriate "droplets" (configuration bundles) based on your system's characteristics.

## Features

- **Hardware Detection**: Automatic detection of PCI devices, DMI info, and CPU characteristics
- **Declarative Configuration**: YAML-based droplet definitions with selectors
- **Conflict Resolution**: Intelligent resolution engine with scoring and dependency management
- **Reversible Changes**: one Lua fragment per droplet (`40-droplet-<name>.lua`) and whole files under a closed allow-list, each removed only while it is unchanged; a droplet that fails during install is rolled back
- **Package Management**: pacman by its fixed path; only the packages an install added are ever removed
- **State Tracking**: YAML state with the last 10 runs, written by rename, no backup copy; `undo` disables every droplet of the last install
- **Git Repository Management**: Clone and sync droplet repositories over `https://` only, by `/usr/bin/git` with a cleared environment and no hooks (repositories are not signed yet)
- **No Scripts**: a droplet never runs a program; `scripts:` is refused on load
- **Pacman Hook Integration**: A hook runs `check-compat` after package changes, which reports applied droplets whose kernel modules no longer match the kernels

## Project Structure

This project uses a Cargo workspace with three packages:

- **`core/`** - Shared library (`hyprnux-droplet-core`)
- **`cli/`** - Command-line interface (`hyprnux-droplet`)
- **`gui/`** - Graphical interface (`hyprnux-droplet-gui`)

See [WORKSPACE.md](WORKSPACE.md) for detailed architecture information.

## Building

### Prerequisites

```bash
# Arch Linux / Hyprnux
sudo pacman -S rust cargo git
```

### Build from Source

```bash
# Build all binaries (CLI + GUI)
cargo build --release --workspace

# Build only CLI (smaller, no GUI dependencies)
cargo build --release -p hyprnux-droplet

# Build only GUI
cargo build --release -p hyprnux-droplet-gui

# Build only core library
cargo build --release -p hyprnux-droplet-core
```

Binaries will be in `target/release/`:
- `hyprnux-droplet` (4.6 MB) - CLI
- `hyprnux-droplet-gui` (16 MB) - GUI

### Build and Install via PKGBUILD

The recipe (`PKGBUILD`) is in the `hyprnux-packages` repository, in the folder `hyprnux-droplet`. It builds from an export of this repository laid in the same folder (`git archive` of a commit, never a clone), which Hyprnux's packaging tooling does.

The recipe creates two packages:
- `hyprnux-droplet` - CLI + core functionality
- `hyprnux-droplet-gui` - GUI (optional, depends on hyprnux-droplet)

## Running

### CLI

```bash
# Run from source (debug build)
cargo run -p hyprnux-droplet -- status

# Run from source (release build)
cargo run --release -p hyprnux-droplet -- status

# Run installed binary
hyprnux-droplet status
```

### GUI

```bash
# Run from source
cargo run -p hyprnux-droplet-gui

# Run installed binary
hyprnux-droplet-gui

# Or launch from application menu (after installing package)
```

## Usage

### Basic Commands

```bash
# Show system status and applied droplets
hyprnux-droplet status

# Show this computer's hardware and its droplets, as the Settings app reads
# them (no root; --json for the contract in SETTINGS-CONTRACT.md)
hyprnux-droplet inventory

# List available droplets
hyprnux-droplet list

# Show installation plan
hyprnux-droplet plan

# Install droplets based on hardware detection; a droplet already applied at
# another version is upgraded or downgraded to the shipped one, a partial one
# is repaired (a whole one whose DKMS module is not built has its DKMS
# packages installed again), see "Upgrade, downgrade, repair" below
sudo hyprnux-droplet install

# Validate droplet configurations
hyprnux-droplet validate
```

### Repository Management

```bash
# List configured repositories
sudo hyprnux-droplet repo list

# Add a custom repository (--channel is the branch to check out, default: stable).
# https:// only: http, ssh, git, file and ext:: URLs are refused, and so is a
# channel starting with '-'; the name is ASCII letters, digits, '-' and '_'.
sudo hyprnux-droplet repo add custom https://github.com/user/droplets.git --channel main

# Sync all repositories
sudo hyprnux-droplet repo sync

# Remove a repository
sudo hyprnux-droplet repo remove custom
```

### Droplet Management

```bash
# Disable a specific droplet: its patch and files (kept if changed since the
# install) and the packages its install added
sudo hyprnux-droplet disable nvidia-optimus

# Count the packages managed by droplets (orphan detection is not implemented yet)
sudo hyprnux-droplet cleanup --dry-run

# Sync the repositories, then install: the same plan, so an applied droplet
# whose shipped version differs is brought to it
sudo hyprnux-droplet upgrade

# Undo the last install: disable each droplet it applied, last first
# (--dry-run lists them). Run it again if a droplet stays partial.
sudo hyprnux-droplet undo
```

### At the first boots

`hyprnux-desktop` depends on this package, so every Hyprnux installation has
`hyprnux-droplet-firstboot.service`, enabled by the package itself. It runs
once the first-boot assistant is done (`/etc/hyprnux/.first-boot-done`): the
assistant ends without a restart, and drop-ins this package adds to
`hyprnux-firstboot.service` and to its console fallback,
`hyprnux-firstboot-console.service` (`OnSuccess=`), start the unit in that
same boot; later boots start it from its link until it is done. Never in the
live ISO, and the login screen never waits for it.

A machine that has no such marker (installed by hand, or before the
assistant existed) never runs the unit, even after it receives this package
at an update: there, apply the droplets yourself with
`sudo hyprnux-droplet install` (`hyprnux-droplet plan` shows them; the engine
needs the `hyprnux-edition-*` package of your edition, which sets the edition).
After the `-Syu` that brings this package to a machine that has the marker,
`sudo systemctl start hyprnux-droplet-firstboot.service` runs the unit at
once; otherwise it starts at the next boot.

A run that a power cut or a crash left half done is finished at the next boot by
`hyprnux-droplet-resume.service` (`hyprnux-droplet resume`), which starts only
when the journal `/etc/hyprnux/droplets/journal.yaml` exists, before the unit
above. It runs beside the login screen, which does not wait for it; the run
lock keeps any other run out until the replay has ended.

Its script, `/usr/lib/hyprnux-droplet/firstboot`, first reads
`hyprnux-droplet install --dry-run --json`: the droplets to apply, in order
(required ones first), each with its `requires` and its `action` (`install`,
`upgrade`, `downgrade` or `repair`: the journal names it, the command run is
the same; a plan without the field reads as an install). Then it runs `pacman -Sy`,
`pacman -S --needed archlinux-keyring hyprnux-keyring` (the keyrings first,
as the build image does) and `pacman -Su` once (so that the kernel is
current when DKMS builds; the headers come with the droplets' own packages,
`-Su` only upgrades what is installed), reads the plan again, since the update can bring a droplet or a
kernel that makes one eligible, and runs one
`hyprnux-droplet install --only <name>` per droplet. With nothing to apply
at first, it writes its marker and never starts pacman or the inhibitor:
a machine with no covered hardware runs no system update here, unless that
first plan carries `updates_pending: true` (droplets set aside until the
system is current): then it goes on to the update and the second read
decides, and when that second plan still says `updates_pending: true` the
marker is not written at that boot (counted in `firstboot-attempts/.pending`;
the fifth boot in a row gives up on those droplets, with a warning). Every pacman call and every install runs under a blocking
shutdown inhibitor
(`systemd-inhibit --what=shutdown`, reason "Hyprnux installe les pilotes de
votre matériel"): a shutdown or restart asked from the session is refused
while it holds. Sleep is not blocked (a closed lid suspends pacman, it does
not cut it).

A stop (`systemctl stop`, a shutdown that gets past the inhibitor) sends
SIGINT to the script alone (`KillMode=mixed`): it lets the pacman or the
install in progress finish, starts nothing more, counts nothing, writes no
marker and logs "arrêt demandé, reprise au prochain démarrage"; the next
boot goes on. The unit has 20 minutes (`TimeoutStopSec`) before systemd
kills it.

Before every pacman step and every install the script looks at
`/var/lib/pacman/db.lck`. If it exists while a pacman runs, or while any
process keeps it open (libalpm holds it for the whole transaction; the
script scans `/proc/*/fd`), it waits, 10 minutes at most, and counts
nothing. With no pacman and no process holding it, the lock is an orphan
(left by a cut pacman, whatever the clock says): the script removes it and
says so in the journal; `firstboot --retry` does the same.

A stop between `pacman -Sy` and `pacman -Su` leaves the databases refreshed
and the system not yet updated: do not install a package alone before the
next boot, which runs the whole sequence again (`pacman -Syu` finishes it
at once).

A droplet that fails blocks only the droplets that require it, which are
skipped; the others still go. Attempts are counted per droplet: at its third
failure a droplet is abandoned with its dependants, and what was applied
stays applied. A droplet the engine says has no driver for the installed
kernel series is "not applicable": nothing is counted and it is not tried
again. A failure before any droplet was tried (the plan, `pacman -Sy` that
reached the servers but failed, for instance on a signature or a corrupt
database, the keyring step or `pacman -Su`) consumes no droplet
attempt and never writes the marker; it is counted on its own, and after
five boots in a row the script pauses with a warning line at each boot and
runs nothing. Offline counts nothing and the next boot tries again. It is
strict: every `error:` line of pacman must be a download that did not reach
a server (name, route, connection, time out), or the summary pacman writes
after it ("failed to retrieve some files", "failed to synchronize all
databases"); one other error line (a file conflict, a missing dependency, a
full disk, a bad signature) makes it an ordinary failure, counted. The boots
in a row that ended offline are counted apart (`firstboot-attempts/.offline`),
never paused: from the fifth, each boot logs a warning with the
`firstboot --retry` command. A pacman step that succeeds resets that count. The marker is written once nothing is left to try.
Everything goes to the journal, with each failed droplet, its exit code and
its last line, and each skipped droplet with its prerequisite:
`journalctl -u hyprnux-droplet-firstboot`.

When the update or a droplet changed the kernel or installed or changed a
DKMS package, the computer must restart for the modules to load (the camera
drivers included): the script writes `/run/reboot-required` and
`/run/reboot-required.pkgs` (names of the packages; `/run` is cleared by the
restart) and ends its journal with a restart request. Nothing else in the
distribution shows that flag yet.

`install --only <name>` applies that droplet alone, whatever its action
(install, upgrade, downgrade or repair), when it matches this machine and
every droplet it requires is applied whole (a requirement recorded `partial`
is not: repair it first with `install --only` on it); otherwise it refuses,
with a non-zero exit, and changes nothing. The name is checked before
anything else. It works with `--dry-run` and `--json`.

Its files are in `/var/lib/hyprnux/droplets`: `firstboot-done` (nothing left
to try), `firstboot-attempts/` (one count per droplet that failed, `.run` for
the boots that failed before any droplet, `.offline` for the boots in a row
that ended offline) and `firstboot-output` (the last
command's output). The engine's own state stays
`/etc/hyprnux/droplets/state.yaml`.

```bash
# Turn it off (the link ships in /usr/lib, so mask rather than disable)
sudo systemctl mask hyprnux-droplet-firstboot.service

# Try again after it gave up or paused: one command, which clears its counts
# and its marker and starts the unit (follow it with journalctl)
sudo /usr/lib/hyprnux-droplet/firstboot --retry

# Or apply one droplet directly
sudo hyprnux-droplet install --only <name>

# Revert what it applied: one install per droplet, so disable each one,
# the last applied first (undo only reverts the last of them)
hyprnux-droplet status
sudo hyprnux-droplet disable <name>
```

`disable` removes the packages the droplet's install named and added, never
what they pulled in (`pacman -R`, not `-Rs`): `dkms`, `gcc` or
`linux-headers` stay, and `pacman -Qdtq` lists them. A DKMS module goes with
its package (Arch's DKMS removal hook). The marker stays, so the next boot
does not apply the droplets again; `firstboot --retry` lets it.

### Upgrade, downgrade, repair

Before installing anything, the engine asks pacman, with the read-only
`pacman -Qu` (it reads the databases already on disk and uses no network),
whether system updates are waiting. If they are, each droplet whose install
would run `pacman -S` (a package to add, or a DKMS package to install again,
as a repair does) is set aside alone, with a message to update the system
first (`sudo pacman -Syu`), and the others go on: nothing is installed by
halves. A package held back with `IgnorePkg` does not count. When pacman
cannot answer, the install goes on as before, with one warning line.
`check-compat` never asks.

`install` (and `upgrade`, which runs it after syncing the repositories)
reads each droplet's record in the state and decides:

| Record | Action |
|---|---|
| none | install |
| whole, same version as the shipped copy | nothing: listed under "Already applied" (a repair by reinstall alone when its DKMS module is not built, see below) |
| whole, another version | upgrade, or downgrade when the shipped copy is older: the shipped copy always wins |
| `partial` (a cut, a failed install, a disable that kept something) | repair |

The plan names it: `install --dry-run` prints `v6 (upgrade from v2)`,
`v2 (downgrade from v6)` or `v2 (repair, recorded at v2)`, and its JSON has
`action` and `from_version` (null for an install) on each step.

Upgrade, downgrade and the repair of a `partial` record go the same way.
The old version is taken out the way `disable` does it: each patch file and
each file only while it is still what the install wrote, then the packages
only the old version added and the new one does not list. The new version is
then laid down by the ordinary journaled install. The packages both versions
list stay installed and stay the droplet's own: a later `disable` removes them. A droplet with
`kernel.dkms_built` and no bootable kernel of that series fails first, with
the old version untouched (exit 20, "not applicable"; exit 1 when the
record is `partial`, a repair being still to finish), even when
`skip_when_uncovered` names its DKMS package: that key is for a first
laying down only.

A droplet the state records whole, at the shipped version, is a repair as
well when a bootable kernel of its `kernel.dkms_built` series has no built
copy of a module (a kernel update came after the build). That repair is not a
replacement: nothing is taken out or laid down, and no patch, file or record
is touched. Only the droplet's DKMS packages, the names in `packages.install`
that end in `-dkms`, are installed again, without `--needed`, which makes DKMS
build for every kernel with headers, and the check runs once more. The plan
gives it a step only when the droplet lists at least one `-dkms` package and
every one is installed; otherwise the droplet stays listed as already
applied. With system updates waiting, this reinstall is a `pacman -S` like
any other: the droplet is set aside with the message to update the system
first, and the reinstall itself asks again right before pacman and installs
nothing while updates wait. If pacman fails or the module is still not built, the run reports
the failure for that droplet (exit 1), the record stays applied whole and
nothing else is changed. A series no kernel has gets no step, since only a new
package can follow it.

If the take-out finds a file or a patch file edited by hand (or a patch
recorded without a creation proof), nothing of the new version is laid down:
the droplet stays recorded `partial` with only what is left, the exit is 1,
and the message gives the way out: the file to remove (copy it elsewhere
first to keep its changes), then `sudo hyprnux-droplet install --only <name>`
again, which repairs the droplet and lays the new version down. If the new
version fails to lay down, it is rolled back, the droplet is recorded
`partial` with the packages both versions list, and the next plan proposes a
repair. A cut at any point is resumed by the next writing command, then the
plan says install or repair.

The removal of the old version has no history entry of its own: the install
is the entry. `undo` after it therefore disables the version now applied; it
does not bring the old one back.

A machine already past its first boots (its `firstboot-done` marker is
written) still receives the newer versions of the droplets it has applied:
a second boot unit, `hyprnux-droplet-upgrade.service`, runs at every boot and
upgrades only those droplets. It never installs a droplet the machine does
not have or one you disabled, and it never repairs, downgrades or updates the
system. A droplet whose upgrade cannot run (pacman is busy, the network is
down) stays at its version, and the next boot tries again. The same
upgrade can be done by hand with `sudo hyprnux-droplet upgrade`, or `install`
or `install --only <name>`, which do more than the boot unit does.

## Repository Structure

Droplet repositories should organize each droplet in its own directory with all related files:

```
droplets-repo/
├── nvidia-rtx4090/
│   ├── droplet.yaml              # Main droplet definition
│   └── patches/
│       └── hyprland.lua          # The droplet's Lua fragment
│
└── camera-example/
    ├── droplet.yaml
    └── files/
        ├── camera.yaml           # → /etc/libcamera/ipa/<folder>/<name>.yaml
        └── 51-camera.conf        # → /etc/wireplumber/wireplumber.conf.d/<name>.conf
```

No script is ever run: a `droplet.yaml` with `scripts:` is refused.

**Droplet File Naming:**
- `droplet.yaml` - The only file name read as a droplet. Use one per directory.

`list`, `plan`, `validate`, `install --dry-run` and the real `install` share one walk, which ignores a `*.droplet.yaml` file. Only droplets of the system source (`/usr/share/hyprnux/droplets`) are installed; a droplet of a git cache is listed and planned, never installed.

Files with other names (e.g., `config.yaml`, `*.conf`) are ignored by the scanner and can be used as payloads: a patch `file:` or a `files:` `source`, 64 KiB at most each.

## Droplet Structure

Droplets are YAML files that define hardware-specific configurations:

```yaml
name: nvidia-optimus
version: 1
description: "NVIDIA Optimus laptop configuration"

selectors:
  - type: pci
    vendor: "10de"  # NVIDIA
    class: "0300"   # VGA controller

  - type: dmi
    product_name: "*Laptop*"

packages:
  install:
    - nvidia
    - nvidia-prime
    - bbswitch

patches:                      # at most one: the droplet's own Lua fragment
  /etc/hyprnux/hyprland.d/40-droplet-nvidia-optimus.lua:
    mode: append                # append only
    file: patches/hyprland.lua

files:                          # whole files, created only, under the allow-list
  - source: files/51-nvidia.conf
    target: /etc/wireplumber/wireplumber.conf.d/51-nvidia.conf
    mode: "0644"                # 0644 (default), 0640 or 0600

requires:
  - base-nvidia

excludes_when_present:
  - nouveau-only
```

## Configuration

### Repository Configuration

Edit `/etc/hyprnux/droplets/repos.yaml`:

```yaml
repos:
  - name: official
    url: https://github.com/hyprnux/droplets.git
    branch: main
    enabled: true

cache_dir: /var/lib/hyprnux/droplets

# Optional, never set by default: local droplet folders, such as
# the droplets/ folder of a checkout of this repository on a development machine.
local_dirs:
  - /srv/dev/hyprnux-droplet/droplets
```

`local_dirs` entries are absolute, without `.` or `..`. `list`, `plan`,
`validate` and `install --dry-run` read them after the system folder and
before the git caches, at their own path (also under `--sysroot`), as
`[local]`. The first source wins a name: system, then local, then git; the
copy ignored is reported. A local folder must be owned by root or by the
user running the command, without a group or other write bit; when root
reads, root alone, so a user's checkout is refused whole. The real
`install` never reads them. While the system folder holds a droplet,
`plan` lists a matching local droplet as `NonSystemSource`; with no system
droplet, it plans the local ones as a preview. `--droplets-dir` stays the
only source and ignores `local_dirs`.

**Applying local droplets (development machine only).** With
`local_apply: true`, `install` (and `upgrade`) read the `local_dirs` folders
too, first: a local droplet wins its name over the system copy, for every
command (`list` shows `[local, applied]`, `plan` the source of each
selected droplet, the losing copy is reported). Each local droplet applied
prints a warning with its folder; the state records it as
`repo: local:<folder>`. A folder not owned by root is still refused when
root reads, unless its owner is in `local_owners`. Both keys are believed
only from a `repos.yaml` owned by root, not writable by group or others,
every folder above it too; otherwise they are dropped with a warning.
Write them with one root line, idempotent:
`hyprnux-droplet repo local add <dir> --apply --allow-user-owned`
(`repo local remove <dir>` undoes it). Risk: whoever can write in that
folder, or in a folder above it, gets root at the next `install`.

### State Management

State is stored in `/etc/hyprnux/droplets/state.yaml` (`0644`, root-owned, written by rename, no backup copy) and includes:
- Applied droplets with versions, `applied` or `partial` with the reason
- A proof of each patch and file written, so it is removed only while unchanged, and the folders the droplet created
- The packages each install added (only those are ever removed)
- Run history (last 10 runs); the droplets of one install share a command id, which `undo` reverts

## Creating Droplets

For detailed information on creating and maintaining droplets, see the [Droplet Maintainer Guide](DROPLET-MAINTAINER-GUIDE.md).

Quick reference:
- Each droplet should be in its own directory
- Name the main file `droplet.yaml`
- Keep its patch and files colocated with the droplet
- Use relative paths to reference files within the droplet directory

## Development

### Quick Start

```bash
# Clone and build
git clone https://github.com/hyprnux/hyprnux-droplet.git
cd hyprnux-droplet
cargo build --workspace

# Run CLI in development
cargo run -p hyprnux-droplet -- status

# Run GUI in development
cargo run -p hyprnux-droplet-gui
```

### Testing

```bash
# Run all tests
cargo test --workspace

# Run tests for specific package
cargo test -p hyprnux-droplet-core
cargo test -p hyprnux-droplet

# Run with output
cargo test --workspace -- --nocapture
```

### Development Workflow

```bash
# Check code
cargo check --workspace

# Format code
cargo fmt --all

# Lint
cargo clippy --workspace -- -D warnings

# Watch for changes and rebuild
cargo watch -x "build --workspace"

# Clean build artifacts
cargo clean
```

### Adding Features

**Core functionality** (hardware detection, droplet logic):
```bash
cd core/src/
# Edit files in core/, engine/, repo/
```

**CLI commands**:
```bash
cd cli/src/cli/
# Edit actions.rs, info.rs, or repo.rs
```

**GUI views**:
```bash
cd gui/src/
# Edit app.rs or add new view modules
```

### Workspace Structure

```
hyprnux-droplet/
├── Cargo.toml              # Workspace root
├── core/                   # Core library
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── core/           # Droplet, hardware, resolver
│       ├── engine/         # Patcher, files, packages, journal, state
│       ├── error.rs
│       └── repo/           # Repository management
├── cli/                    # CLI binary
│   ├── Cargo.toml
│   └── src/
│       ├── main.rs
│       └── cli/            # Command handlers
│           ├── actions.rs  # install, enable, disable, etc.
│           ├── dry_run.rs  # install --dry-run
│           ├── info.rs     # status, list, plan, validate
│           ├── inventory.rs # inventory (hardware and droplets for Settings)
│           ├── mod.rs      # Command routing
│           ├── repo.rs     # Repository commands
│           └── sources.rs  # --droplets-dir and --sysroot options
└── gui/                    # GUI binary
    ├── Cargo.toml
    └── src/
        ├── main.rs
        ├── app.rs          # Iced application
        ├── types.rs        # GUI data types
        └── views/          # One module per view
```

### Dependencies

Shared dependencies are defined in the workspace root `Cargo.toml`:
- Core: `serde`, `walkdir`, `regex`, `sha2`, `chrono`
- CLI: `clap`, `colored`, `libc`
- GUI: `iced` (with tokio and advanced features)

### Debugging

```bash
# Run with debug logging
RUST_LOG=debug cargo run -p hyprnux-droplet -- status

# Run with backtrace
RUST_BACKTRACE=1 cargo run -p hyprnux-droplet -- install

# Use rust-gdb for debugging
rust-gdb target/debug/hyprnux-droplet
```

### Performance Profiling

```bash
# Build with profiling
cargo build --release --workspace

# Profile with perf (Linux)
perf record target/release/hyprnux-droplet status
perf report
```

## Pacman Hook

The package installs a pacman hook that runs `hyprnux-droplet check-compat --quiet` after packages are installed, upgraded or removed. The `check-compat` command checks each applied droplet against the kernels the machine can boot, prints one line for each droplet that may no longer work (for example a DKMS module not built for a new kernel), writes `/run/hyprnux-droplet/compat.json` as root so that Settings looks again, and always exits 0 so that it never fails the transaction.

## The signed catalogue

Besides the droplets that ship in the package, a machine can learn of new droplets, and of withdrawn ones, from a signed catalogue. It looks for it at the first boot, after a system update, and when Settings asks to check now, never on a timer. The part that talks to the network has no privilege and decides nothing; a second step, as root and without network, checks the signature and every digest before anything counts. The automatic search can be switched off, and a day without network is a result, not an error.

## Install the packages

The packages built from this code install with pacman from the Hyprnux repository, once it is added (next section).

## Add the Hyprnux repository

Hyprnux has its own pacman repository, named `hyprnux-testing`. It is signed, so pacman can check every package. You add it once per machine, in three steps:

1. **Show the key and check the fingerprint.** Get the repository key and look at it:

   ```bash
   curl -fsSLO https://www.hyprnux.org/hyprnux.gpg
   gpg --show-keys hyprnux.gpg
   ```

   `pub` is the first line of the key's description; the line under it must read:

   ```text
   BF3FA18AE63F226028A83A2E3DA59F85B9821E2C
   ```

   That line is the key's fingerprint, its identifier. If yours is different, stop.

2. **Trust the key.** Tell pacman to trust it:

   ```bash wrap
   sudo pacman-key --add hyprnux.gpg
   sudo pacman-key --lsign-key BF3FA18AE63F226028A83A2E3DA59F85B9821E2C
   ```

3. **Add the repository to `pacman.conf`.** Add this to `/etc/pacman.conf`, above the line `[core]`. Hyprnux's own packages are found first, because pacman takes a package from the first repository that has it.

   ```ini
   [hyprnux-testing]
   SigLevel = Required DatabaseRequired
   Server = https://repo.hyprnux.org/$repo/os/$arch
   ```

## Licenses

The three crates (`core`, `cli`, `gui`) are MIT, as their `Cargo.toml` says. The folders without a `Cargo.toml`:

| Folder | License | License text |
|---|---|---|
| `config` | MIT | `LICENSE-MIT` |
| `droplets` | MIT | `LICENSE-MIT` |
| `firstboot` | MIT | `LICENSE-MIT` |
| `hooks` | MIT | `LICENSE-MIT` |
| `systemd` | MIT | `LICENSE-MIT` |
| `tests` | MIT | `LICENSE-MIT` |

The `LICENSE-MIT` file at the top holds the text.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Please make sure all tests pass before sending a change.

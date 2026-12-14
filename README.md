# hyprnux-droplet

Hardware optimization droplets for Hyprnux: automatic, reversible, hardware-specific configuration.

## Overview

`hyprnux-droplet` detects the hardware of a Hyprnux machine and applies the matching "droplets". A droplet is a small YAML bundle: the packages to install, one Lua fragment for Hyprland, and a few configuration files. It comes with a command line tool (`hyprnux-droplet`) and an optional window (`hyprnux-droplet-gui`).

## Features

- **Hardware detection**: PCI and ACPI devices, DMI information and CPU characteristics
- **Declarative droplets**: YAML definitions with hardware selectors, dependencies and conflicts
- **Reversible changes**: `disable` removes what a droplet added, and only while it is unchanged; a droplet that fails during install is rolled back; `undo` reverts the last install
- **Upgrade, downgrade, repair**: a droplet applied at another version, or left half done, is brought to the shipped one
- **Signed catalogue**: new and withdrawn droplets arrive in a signed catalogue, checked before anything counts
- **Git repositories**: extra droplet repositories, cloned over `https://` only
- **No scripts**: a droplet never runs a program; `scripts:` is refused on load
- **Pacman hook**: reports applied droplets whose kernel modules no longer match the installed kernels

## Install

### Add the Hyprnux repository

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

### Install the packages

```bash
# The command line tool, the pacman hook and the default configuration
sudo pacman -Syu hyprnux-droplet

# The window (optional)
sudo pacman -S hyprnux-droplet-gui
```

Every Hyprnux installation already has `hyprnux-droplet`: `hyprnux-desktop` depends on it.

### The signed catalogue

Besides the droplets that ship in the package, a machine can learn of new droplets, and of withdrawn ones, from a signed catalogue. It looks for it at the first boot, after a system update, and when Settings asks to check now, never on a timer. The part that talks to the network has no privilege and decides nothing; a second step, as root and without network, checks the signature and every digest before anything counts. The automatic search can be switched off, and a day without network is a result, not an error.

## Usage

### Basic commands

```bash
# Show system status and applied droplets
hyprnux-droplet status

# Show this computer's hardware and its droplets, as the Settings app reads
# them (no root; --json for the contract in docs/SETTINGS-CONTRACT.md)
hyprnux-droplet inventory

# List available droplets
hyprnux-droplet list

# Show installation plan
hyprnux-droplet plan

# Validate droplet configurations
hyprnux-droplet validate

# Install the droplets that match this hardware (see "Upgrade, downgrade, repair")
sudo hyprnux-droplet install
```

`status`, `inventory`, `list`, `plan`, `validate` and `install --dry-run` need no root and change nothing. `--json` and `--dry-run` are global flags.

### Window

```bash
hyprnux-droplet-gui
```

The window shows the dashboard, the hardware, the droplets, the install plan, the repositories and the settings. It changes nothing by itself: where a change is needed, it shows the command line to run. See [docs/GUI-README.md](docs/GUI-README.md).

### Repository management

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

A droplet from a git repository is listed and planned, never installed.

### Droplet management

```bash
# Disable a specific droplet: its patch and files (kept if changed since the
# install) and the packages its install added
sudo hyprnux-droplet disable nvidia-optimus

# Install one droplet alone, if it matches this machine and what it requires
# is applied
sudo hyprnux-droplet install --only <name>

# Install again: an applied droplet whose shipped version differs is brought
# to it (this does not reach the network; `repo sync` does)
sudo hyprnux-droplet upgrade

# Undo the last install: disable each droplet it applied, last first
# (--dry-run lists them). Run it again if a droplet stays partial.
sudo hyprnux-droplet undo

# Count the packages managed by droplets
sudo hyprnux-droplet cleanup --dry-run
```

`disable` removes the packages the droplet's install added, never what they pulled in (`pacman -R`, not `-Rs`): `dkms`, `gcc` or `linux-headers` stay, and `pacman -Qdtq` lists them.

### At the first boots

The package enables `hyprnux-droplet-firstboot.service`. It runs once, after the first-boot assistant is done, applies the droplets that match the hardware, and never runs in the live ISO. The login screen never waits for it. While it runs, a shutdown or restart asked from the session is refused. When a kernel or a DKMS package changed, restart the computer so the modules load (the camera drivers included).

```bash
# Follow what it did, with each failed droplet and why
journalctl -u hyprnux-droplet-firstboot

# Turn it off (the link ships in /usr/lib, so mask rather than disable)
sudo systemctl mask hyprnux-droplet-firstboot.service

# Try again after it gave up or paused
sudo /usr/lib/hyprnux-droplet/firstboot --retry

# Or apply one droplet directly
sudo hyprnux-droplet install --only <name>

# Revert what it applied: one install per droplet, so disable each one,
# the last applied first (undo only reverts the last of them)
hyprnux-droplet status
sudo hyprnux-droplet disable <name>
```

- A machine without the first-boot marker `/etc/hyprnux/.first-boot-done` (installed by hand, or before the assistant existed) never runs the unit. There, run `sudo hyprnux-droplet install`; `hyprnux-droplet plan` shows what it will do. The engine needs the `hyprnux-edition-*` package of your edition, which sets the edition.
- After the `-Syu` that brings this package to a machine that has the marker, `sudo systemctl start hyprnux-droplet-firstboot.service` runs the unit at once; otherwise it starts at the next boot.
- A droplet that fails blocks only the droplets that require it. At its third failure it is given up, and what was applied stays applied. Offline, nothing is counted and the next boot tries again. After five boots in a row that failed before any droplet was tried, the unit pauses with a warning at each boot until you run `firstboot --retry`.
- A run cut by a power loss or a crash is finished at the next boot by `hyprnux-droplet-resume.service`.
- Updates already waiting: a droplet that needs a package from pacman is set aside until the system is current (`sudo pacman -Syu`), and the others go on.

How the script works step by step is in [docs/IMPLEMENTATION.md](docs/IMPLEMENTATION.md).

### Upgrade, downgrade, repair

`install` (and `upgrade`, which runs it) reads each droplet's record and decides:

| Record | Action |
|---|---|
| none | install |
| whole, same version as the shipped copy | nothing: listed under "Already applied" (a repair when its DKMS module is not built for a kernel) |
| whole, another version | upgrade, or downgrade when the shipped copy is older: the shipped copy always wins |
| `partial` (a cut, a failed install, a disable that kept something) | repair |

The plan names the action:

```bash
hyprnux-droplet install --dry-run
# v6 (upgrade from v2)
# v2 (downgrade from v6)
# v2 (repair, recorded at v2)
```

The JSON form has `action` and `from_version` (null for an install) on each step.

- Before installing anything, `install` asks pacman whether system updates are waiting. If they are, each droplet that needs a package installed is set aside with a message to run `sudo pacman -Syu` first, and the others go on.
- The packages both versions list stay installed and stay the droplet's own: a later `disable` removes them.
- If a file or patch was edited by hand, nothing of the new version is laid down. The droplet stays `partial`, the exit code is 1, and the message names the file to remove (copy it elsewhere first to keep your changes). Then run `sudo hyprnux-droplet install --only <name>` again.
- If the new version fails to lay down, it is rolled back, the droplet is recorded `partial`, and the next plan proposes a repair.
- `undo` after a replacement disables the version now applied; it does not bring the old one back.
- A machine past its first boots still receives newer versions of the droplets it has applied: `hyprnux-droplet-upgrade.service` runs at every boot and upgrades only those. It never installs a new droplet, never touches one you disabled, and never repairs, downgrades or updates the system. A droplet it cannot upgrade (pacman busy, no network) stays at its version until the next boot.

Exit codes and the engine's steps are in [docs/IMPLEMENTATION.md](docs/IMPLEMENTATION.md).

## Configuration

### Repositories

Edit `/etc/hyprnux/droplets/repos.yaml` (the example `config/repos.yaml.example` in this repository shows the format):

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

`local_dirs` entries are absolute paths. `list`, `plan`, `validate` and `install --dry-run` read them as `[local]`, as a preview; the real `install` never does, unless you turn on `local_apply` on a development machine:

```bash
# Development machine only: whoever can write in that folder, or in a folder
# above it, gets root at the next install
sudo hyprnux-droplet repo local add <dir> --apply --allow-user-owned
sudo hyprnux-droplet repo local remove <dir>
```

The ownership rules of local folders are in [docs/IMPLEMENTATION.md](docs/IMPLEMENTATION.md).

### Edition

The edition (`community`, `pro` or `enterprise`) comes from the `hyprnux-edition-*` package of your edition. The commands that only read take `HYPRNUX_EDITION` first, to preview another edition:

```bash
HYPRNUX_EDITION=pro hyprnux-droplet plan
```

### State

What was applied is recorded in `/etc/hyprnux/droplets/state.yaml`: the applied droplets with their versions (`applied` or `partial` with the reason), the packages each install added, and the last 10 runs. `hyprnux-droplet status` shows it.

### Pacman hook

After packages are installed, upgraded or removed, the hook runs `hyprnux-droplet check-compat --quiet`. It prints one line for each applied droplet that may no longer work (for example a DKMS module not built for a new kernel) and always exits 0, so it never fails the transaction.

## Compatibility

- **Distribution**: Hyprnux (Arch Linux base), all three editions; it works through `pacman`, `git` (for repositories) and systemd units
- **Hardware**: droplets match PCI, ACPI and DMI devices. The package ships droplets for Intel IPU6 cameras (`camera-ipu6`, `camera-ipu6-stack`, `camera-ov08x40-cvs`, `camera-hm1092-ir`, `camera-libcamera`) and the HM1092 face sensor (`face-ipu6-hm1092`); the HM1092 ones need kernel 7.3 or later
- **Window**: Wayland; the glass effect uses the compositor blur when Hyprland provides it
- **Settings**: the Hyprnux Settings app reads this tool through `inventory --json`, and stays optional ([docs/SETTINGS-CONTRACT.md](docs/SETTINGS-CONTRACT.md))

## Documentation

- [docs/DROPLET-MAINTAINER-GUIDE.md](docs/DROPLET-MAINTAINER-GUIDE.md): create, test and maintain droplets (file layout, YAML fields, patterns)
- [docs/SETTINGS-CONTRACT.md](docs/SETTINGS-CONTRACT.md): the contract between the engine and the Settings app
- [docs/GUI-README.md](docs/GUI-README.md): the window, its views and its limits
- [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md): build from source, tests, workflow, debugging, profiling
- [docs/WORKSPACE.md](docs/WORKSPACE.md): the Cargo workspace and the shipped files
- [docs/IMPLEMENTATION.md](docs/IMPLEMENTATION.md): how the engine, the first-boot script and the replacement of a droplet work
- [CONTRIBUTING.md](CONTRIBUTING.md): rules for a change, commits, review and pull requests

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

See [CONTRIBUTING.md](CONTRIBUTING.md). Please make sure all tests pass before sending a change; [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) says how to run them.

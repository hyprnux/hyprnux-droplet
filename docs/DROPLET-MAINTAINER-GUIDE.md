# Droplet Maintainer Guide

This guide is for maintainers who want to create, update, or contribute droplets to a hyprnux-droplet repository.

## Table of Contents

- [Repository Structure](#repository-structure)
- [Creating a Droplet](#creating-a-droplet)
- [Droplet File Naming](#droplet-file-naming)
- [Droplet YAML Specification](#droplet-yaml-specification)
- [Best Practices](#best-practices)
- [Testing Droplets](#testing-droplets)
- [Common Patterns](#common-patterns)

## Repository Structure

### Recommended Organization

**Option 1: Directory-based (for droplets with supporting files)**

Each droplet in its own directory with all related files:

```
droplets-repo/
├── nvidia-rtx4090/
│   ├── droplet.yaml              # Main droplet definition
│   └── patches/
│       └── hyprland.lua          # The droplet's Lua fragment
│
├── camera-example/
│   ├── droplet.yaml
│   └── files/
│       ├── camera.yaml           # → /etc/libcamera/ipa/<folder>/<name>.yaml
│       └── 51-camera.conf        # → /etc/wireplumber/wireplumber.conf.d/<name>.conf
```

A simple droplet with no extra files is still a folder holding one
`droplet.yaml`. No command reads `<name>.droplet.yaml` files (see Droplet
File Naming).

**Option 2: Organized by category**

```
droplets-repo/
├── gpu/
│   ├── nvidia-optimus/
│   │   └── droplet.yaml
│   └── intel-arc-a770/
│       ├── droplet.yaml
│       └── patches/hyprland.lua
└── network/
    └── intel-wifi-ax210/
        └── droplet.yaml
```

**Payload files** (tuning files, config fragments) go under the droplet's
`files/` folder, which discovery never walks:

```
intel-ipu6-camera/
├── droplet.yaml
└── files/
    └── ov08x40.yaml      # never read as a droplet
```

### Key Principles

1. **Self-contained**: Each droplet directory contains everything it needs
2. **Relative paths**: Reference files relative to the droplet directory
3. **Clear naming**: Use descriptive directory names (vendor-model-variant)
4. **Colocated files**: Keep its patch and files with the droplet; a
   droplet never ships a script (`scripts:` is refused on load)

## Droplet File Naming

A file is a droplet only when it is named `droplet.yaml`. Discovery
(`core/src/core/discovery.rs`, used by `list`, `plan`, `validate`,
`install --dry-run` and the real `install`):

- reads `droplet.yaml` files only; any other `.yaml` (`config.yaml`,
  `*.droplet.yaml`, tuning files) is ignored;
- never walks `files/` folders, hidden folders (`.git`) or folders more
  than 6 levels deep (reported);
- never follows a symbolic link (reported as a warning);
- refuses a `droplet.yaml` over 256 KiB, not UTF-8, or invalid; every such
  file is reported with its path, never dropped silently.

**Sources, in priority order:**

1. `/usr/share/hyprnux/droplets/`, installed by a signed package. Every
   folder and `droplet.yaml` there must be owned by root and not writable
   by group or others, or it is refused. `hyprnux-droplet` itself ships
   the hardware droplets of its `droplets/<name>/droplet.yaml` there.
2. The `local_dirs` folders of `repos.yaml` (development machines), read as a
   preview unless `local_apply` is set.

The same name in both: the system copy wins, the local copy is ignored with
a warning. The same name twice in one source: every copy is refused. A name held twice among the local folders is refused
there and never hides the system copy.

**Reading another tree:** `--droplets-dir <DIR>` reads only that folder
(handy to validate a droplet before packaging it); `--sysroot <DIR>` reads
hardware, system droplets, `repos.yaml`, the kernel modules and the DKMS
tree (`var/lib/dkms`) under DIR.

Only system droplets are installed: the real `install` reads a
payload (a patch `file:` or a `files:` `source`) from the folder its
`droplet.yaml` was read from, still open, without following a link, owner
root, not writable by group or others, 64 KiB at most. A droplet of
`--droplets-dir` has no such folder, so it is listed and planned, never
installed.

## Creating a Droplet

### Step 1: Create Directory Structure

```bash
mkdir -p my-droplets/my-hardware
cd my-droplets/my-hardware
```

### Step 2: Identify Hardware

Use `lspci`, `dmidecode`, or `lscpu` to find hardware identifiers:

```bash
# For PCI devices (GPU, network, etc.)
lspci -nn | grep -i nvidia
# Output: 01:00.0 VGA compatible controller [0300]: NVIDIA Corporation [10de:2684]
#         Vendor: 10de, Device: 2684, Class: 0300

# For system info
dmidecode -t system
# Output: Manufacturer: Framework, Product Name: Laptop 13

# For CPU
lscpu | grep "Model name"
```

### Step 3: Create droplet.yaml

```yaml
name: my-hardware
version: 1
description: "Brief description of what this droplet does"
family: graphics   # What kind of hardware this is, see "Family"

selectors:
  - type: pci
    vendor: "10de"      # NVIDIA
    device: "2684"      # RTX 4090
    class: "0300"       # VGA controller

packages:
  install:
    - package-name
    - another-package
  suggest_remove:
    - conflicting-package

patches:
  /etc/hyprnux/hyprland.d/40-droplet-my-hardware.lua:   # only its own name
    mode: append
    file: patches/hyprland.lua

requires:
  - base-driver

excludes_when_present:
  - conflicting-droplet

conflicts:
  - incompatible-droplet
```

### Step 4: Add Supporting Files

```bash
# Create the Lua fragment (64 KiB at most)
mkdir patches
cat > patches/hyprland.lua << 'EOF'
-- settings for this hardware
EOF
```

## Droplet YAML Specification

### Required Fields

```yaml
name: unique-droplet-name    # Alphanumeric with dashes
version: 1                   # Integer version number
description: "What it does"  # Brief description
selectors: [...]             # At least one selector required
```

### Family

```yaml
family: camera               # One word from the closed list below
```

`family` says what kind of hardware the droplet is about. `inventory` groups
devices and droplets by it, and Settings shows it as the droplet's subtitle.
The list is closed:

| Value | Hardware |
|-------|----------|
| `camera` | Color cameras, built-in or external |
| `infrared` | Infrared sensors, such as the one face authentication reads |
| `fingerprint` | Fingerprint readers |
| `graphics` | Graphics cards and integrated graphics |
| `wifi` | Wi-Fi adapters |
| `audio` | Sound cards and audio codecs |

The key is optional for the engine: a droplet without it loads, and its
family is `null` in the inventory. Every droplet this package ships sets it,
and a test fails when one does not, so set it on yours too. An unknown value
(`family: scanner`, `family: Camera`) fails to load, like an unknown edition:
a typo never puts a droplet in a group nobody sees. The family has no effect
on which droplets match or in what order they apply.

### Selectors

#### PCI Selector (GPU, Network, etc.)

```yaml
selectors:
  - type: pci
    vendor: "10de"           # Required: 4-digit hex
    device: "2684"           # Optional: 4-digit hex
    class: "0300"            # Optional: 4-digit hex (VGA=0300, Network=0200)
```

#### DMI Selector (System/Motherboard)

```yaml
selectors:
  - type: dmi
    sys_vendor: "Framework"      # Matches when the vendor contains this text
    product_name: "Laptop*"      # Glob pattern: * matches anything
    bios_version: "03."          # Matches when the BIOS version contains this text
```

All three fields are optional. Only these fields exist: any other key is
ignored without an error.

#### CPU Selector

```yaml
selectors:
  - type: cpu
    vendor: "GenuineIntel"       # or "AuthenticAMD"; matches when the vendor ID contains this text
    family: 6                    # CPU family, a number (not quoted)
    model: 151                   # CPU model, a number (not quoted)
```

All three fields are optional. Only these fields exist: any other key (for
example a model name) is ignored without an error, so the selector is broader
than written.

#### ACPI Selector (Sensors, Bridges, etc.)

```yaml
selectors:
  - type: acpi
    hid: OVTI08F4                # Required: exact ACPI ID, no glob
    status: present              # Optional: present (default) or functional
```

- Reads `hid` and `status` under `/sys/bus/acpi/devices/` (no root needed).
- `hid`: 4 upper-case letters or digits then 4 hex digits (`OVTI08F4`), or a
  PNP ID (`PNP0C02`). Anything else fails to load. Unknown fields fail too.
- Matches when one node has this `hid` and its status passes: no `status`
  file counts as present; `0` never matches; `present` needs bit `0x01`;
  `functional` needs bits `0x01`, `0x02` and `0x08`.
- The status is read again on every run, never cached.

#### Family Selector (Fingerprint Reader)

```yaml
selectors:
  - type: family
    family: fingerprint          # Required: the only word accepted
```

- Matches when a USB device of the machine is listed in the fingerprint
  reader file of the systemd hardware database
  (`/usr/lib/udev/hwdb.d/60-autosuspend-fingerprint-reader.hwdb`, one
  `usb:vVVVVpPPPP*` line per reader). Sysfs and this file are read without root, and
  the result is read again on every run.
- `family` is required and takes `fingerprint` only. Any other word
  (`camera`, `graphics`, a typo) fails to load, and so does any unknown
  field: a wider rule would select almost every machine.
- A reader missing from the hardware database is not seen, and being in the
  database does not mean libfprint can drive it. A missing or unreadable
  database or sysfs means no reader, never an error.
- This is the `type: family` selector, not the top-level `family:` key
  above: the key labels the droplet, the selector decides whether it
  matches. A droplet usually sets both.
- Inventory: a USB device of the family fingerprint is linked to the
  droplets with this rule (an `or` is searched), so the droplet names it in
  `device_ids`. The rule adds nothing to `targets[]`.
- The rule needs `droplet.yaml` format 2 (`DROPLET_FORMAT`); an engine that
  reads format 1 skips a version that uses it.
- To try it on a hand-made tree for `--sysroot`, give the tree the USB device
  (`sys/bus/usb/devices/<name>/idVendor` and `idProduct`) and the hwdb file
  under the same root: without the file, no device is a reader.

#### OR Selector (Match Any)

```yaml
selectors:
  - type: or
    or:
      - type: pci
        vendor: "10de"
        device: "2684"
      - type: pci
        vendor: "10de"
        device: "2704"
```

#### Excluding a PCI device (`not`)

There is no `not` selector type. A `pci` selector takes a `not` flag instead:

```yaml
selectors:
  - type: pci
    vendor: "1002"
    class: "0300"
    not: true       # Matches only when no AMD GPU is present
```

### Packages

```yaml
packages:
  install:
    - nvidia              # Packages to install
    - nvidia-utils
  suggest_remove:
    - nouveau             # Suggested for removal, never removed
```

`absent` lists packages that must not be installed, for example a DKMS
package that brings back an out-of-tree copy of a module. An installed one
blocks the droplet; the engine never removes it, it only shows a remedy.

```yaml
packages:
  absent: [example-camera-dkms]   # lower-case letters, digits, @._+-
```

### Kernel Version and Modules

These checks only read; the engine never loads, removes or rebuilds a
module. They run on every **bootable** kernel, a folder
`/usr/lib/modules/<release>/` that holds a `vmlinuz` file, never on the
running kernel.

```yaml
conditions:
  kernel:
    min: "6.19.8"          # X.Y or X.Y.Z, optionally -rcN (7.3-rc2 < 7.3)
kernel:
  modules_in_tree: [ov08x40, usbio, gpio_usbio, i2c_usbio]
  modules_not_external: [intel_ipu6_psys]
```

- `conditions.kernel.min`: the droplet is excluded (`KernelTooOld`) when no
  bootable kernel is at least `min`. Module checks then run only on the
  kernels that meet it.
- `modules_in_tree`: each module must be in `modules.builtin`, or under
  `kernel/` in `modules.dep`. A copy anywhere else (`updates/dkms/`,
  `extra/`), or a copy under `kernel/` that the DKMS tree records as
  installed for that kernel, blocks the droplet (`ModuleMasked`, with a
  remedy); a module found nowhere blocks it too (`ModuleMissing`).
- `modules_not_external`: no DKMS copy of the module in `modules.dep`
  (`ExternalModule`): a copy outside `kernel/`, or a copy under `kernel/`
  that the DKMS tree (`/var/lib/dkms`) records as installed for that kernel.
- Module names use `a-z`, `0-9`, `_` and `-`; `-` and `_` are the same.
  Unknown fields in `kernel:` or `conditions.kernel:` fail to load.
- `plan` cannot read the boot image (initramfs) without root: it says
  « not checked », never « free ».
- A command that reads no system facts (the GUI) never
  applies a droplet with these checks (`SystemNotChecked`).

### Patches

A droplet has at most one patch: its own Lua fragment.

```yaml
patches:
  /etc/hyprnux/hyprland.d/40-droplet-<name>.lua:   # <name> = this droplet's name
    mode: append                                     # the only mode
    file: patches/hyprland.lua                       # in the droplet folder
```

- The target must be `/etc/hyprnux/hyprland.d/40-droplet-<its own name>.lua`;
  any other path, and any mode other than `append`, fails to load.
- `install` creates that file, `0644`, holding the block between
  `-- >>> DROPLET:<name>:BEGIN` and `-- <<< DROPLET:<name>:END`. It never
  edits an existing file, never creates a folder and keeps no backup.
- The fragment is 64 KiB at most.
- `disable` deletes the file only while it is still exactly what was
  written. A changed file is kept and the droplet stays `partial`.

### Files

`files:` places whole files:

```yaml
files:
  - source: files/camera.yaml                     # in the droplet folder
    target: /etc/libcamera/ipa/simple/camera.yaml
    mode: "0644"                                  # 0644 (default), 0640 or 0600
```

- Allowed targets, and nothing else: `/etc/libcamera/ipa/<name>.yaml`,
  `/etc/libcamera/ipa/<folder>/<name>.yaml`, and
  `/etc/wireplumber/wireplumber.conf.d/<name>.conf`. A name or folder is
  never `.`, `..` or empty. `/etc/hyprnux/droplets/` stays refused to both
  lists.
- A file is created only, never over an existing one; 64 KiB at most.
- Missing folders are created only from the closed list:
  `/etc/libcamera`, `/etc/libcamera/ipa`, `/etc/libcamera/ipa/<folder>`,
  `/etc/wireplumber`, `/etc/wireplumber/wireplumber.conf.d`, in `0755`.
  Only the folders this droplet created are recorded.
- `disable` deletes a file only while it is exactly what was written, and a
  recorded folder only while it is empty. Anything else is kept, and the
  droplet stays `partial` with the reason; run `disable` again once it is
  resolved.

### Scripts

`scripts:` is refused on load in every source: a droplet never runs a
program. Put what a script would do in the patch, `files:` or a package.

### Dependencies

```yaml
requires:
  - base-nvidia           # Must be applied first
  - common-gpu

excludes_when_present:
  - nouveau-only          # Excludes nouveau-only when both match and this droplet scores higher

conflicts:
  - amd-gpu               # Cannot coexist with this
```

A droplet scores 50, plus 10 per selector, plus 20 when it lists
`excludes_when_present`, plus 15 when it has a `dmi` selector, plus 5 when a
`pci` selector has a `device`. When the scores are equal or the declaring
droplet scores lower, both droplets are applied.

### Edition Conditions

```yaml
conditions:
  edition: [pro, enterprise]   # Apply only in these editions
```

The droplet applies only when the current edition is in the list:
`community`, `pro` or `enterprise`, any other value fails to load.
The real `install` reads the edition from `VARIANT_ID` in
`/usr/lib/hyprnux/os-release` only, and refuses when `HYPRNUX_EDITION` is set
and disagrees. The read commands (`plan`, `install --dry-run`, the GUI) take
`HYPRNUX_EDITION` first, else that file; no command takes `community` in
silence. Without `conditions.edition` it applies in every edition. There is no exclude list: to skip an edition, list
the others.

## Best Practices

### 1. Naming Conventions

- **Droplet names**: `vendor-model-variant` (e.g., `nvidia-rtx4090-laptop`)
- **Directory names**: Match droplet name
- **File references**: Use relative paths from droplet directory

### 2. Selector Specificity

```yaml
# Good: Specific enough to avoid conflicts
selectors:
  - type: pci
    vendor: "10de"
    device: "2684"    # Specific GPU model

# Bad: Too broad, will match many devices
selectors:
  - type: pci
    vendor: "10de"    # Matches ALL NVIDIA devices
```

### 3. Version Management

- Increment `version` when making changes
- Document changes in git commit messages
- Use semantic versioning mentally (1=major, 2=minor changes)

### 4. No Scripts

A droplet never runs a program (`scripts:` is refused). What it changes is
declared: its Lua fragment, its `files:`, its packages. That is what lets
`disable` and `undo` take it back.

### 5. Idempotency

`install` skips a droplet already in the state file at the shipped
`version`, and refuses to create a file that already exists: a second run
changes nothing. A droplet recorded at another `version`, or `partial`, is
upgraded, downgraded or repaired instead (README, "Upgrade, downgrade,
repair"), so a new `version` does reach the machines that applied the old
one.

### 6. File Permissions

```bash
# Payloads: not writable by group or others, or the install refuses them
chmod 644 patches/*.lua files/*
```

## Testing Droplets

### Local Testing

```bash
# 1. List the droplets of a folder, matching this machine
hyprnux-droplet list --matching --droplets-dir /path/to/droplets

# 2. Plan installation, then see what install would do (no root needed)
hyprnux-droplet plan
hyprnux-droplet install --dry-run
```

A droplet read from a folder is listed and planned, never installed: only
the system source (`/usr/share/hyprnux/droplets`, from a package) is. To try
one for real, package it, then run `sudo hyprnux-droplet install`, and
`sudo hyprnux-droplet undo` to take the whole install back.

### Validation

```bash
# Validate every droplet in a folder (exit code 1 on any error)
hyprnux-droplet validate --droplets-dir /path/to/droplets

# Plan them against a hand-made sysfs tree instead of this machine
hyprnux-droplet plan --droplets-dir /path/to/droplets --sysroot /path/to/sysfs-tree

# What install would do there: packages to add, patches, checks (no root)
hyprnux-droplet install --dry-run --json --droplets-dir /path/to/droplets --sysroot /path/to/sysfs-tree

# Check hardware detection (device counts only: status never shows DMI or CPU)
hyprnux-droplet status --json | jq .hardware

# What the Settings app reads: devices, droplets and their states (no root)
hyprnux-droplet inventory --json | jq '.droplets[] | {name, state}'
```

`inventory --json` gives the vendor and the model; `status` gives neither.
The fields of `inventory --json` are described in [SETTINGS-CONTRACT.md](SETTINGS-CONTRACT.md).

### Testing in VM

1. Create a VM with matching hardware (or use PCI passthrough)
2. Install hyprnux-droplet
3. Package your droplet and install the package
4. Verify droplet applies correctly
5. Test removal/undo functionality

## Common Patterns

### GPU Droplet

```yaml
name: nvidia-rtx4090
version: 1
description: "NVIDIA RTX 4090 driver and configuration"

selectors:
  - type: pci
    vendor: "10de"
    device: "2684"
    class: "0300"

packages:
  install:
    - nvidia
    - nvidia-utils
    - nvidia-settings
  suggest_remove:
    - nouveau

patches:
  /etc/hyprnux/hyprland.d/40-droplet-nvidia-rtx4090.lua:
    mode: append
    file: patches/hyprland.lua
```

### Laptop-Specific Droplet

```yaml
name: framework-laptop-13
version: 1
description: "Framework Laptop 13 optimizations"

selectors:
  - type: dmi
    sys_vendor: "Framework"
    product_name: "Laptop 13*"

packages:
  install:
    - tlp
    - powertop

patches:
  /etc/hyprnux/hyprland.d/40-droplet-framework-laptop-13.lua:
    mode: append
    file: patches/hyprland.lua
```

### Network Card Droplet

```yaml
name: intel-wifi-ax210
version: 1
description: "Intel AX210 WiFi 6E firmware and config"

selectors:
  - type: pci
    vendor: "8086"
    device: "2725"
    class: "0280"

packages:
  install:
    - linux-firmware
    - iwd
```

### Multi-Device Droplet (Optimus)

```yaml
name: nvidia-optimus
version: 1
description: "NVIDIA Optimus laptop configuration"

selectors:
  - type: pci
    vendor: "10de"
    class: "0300"
  - type: pci
    vendor: "8086"
    class: "0300"
  - type: dmi
    product_name: "*Laptop*"

packages:
  install:
    - nvidia
    - nvidia-prime
    - bbswitch

requires:
  - nvidia-base

excludes_when_present:
  - nvidia-desktop
```

## Contributing

When contributing droplets to a repository:

1. **Test thoroughly** on real hardware
2. **Document** what hardware it targets
3. **Follow naming conventions**
4. **Keep it minimal** - only include necessary packages/configs
5. **Make it reversible** - `disable` removes its patch and files (kept while changed) and the packages its install added; `undo` does that for every droplet of the last install
6. **Check for conflicts** - ensure it doesn't break other droplets
7. **Version appropriately** - start at version 1

## Troubleshooting

### Droplet Not Detected

```bash
# Check if file is named correctly (only droplet.yaml is read)
ls -la */droplet.yaml

# Verify selectors match your hardware
hyprnux-droplet list --matching

# Check YAML syntax
yamllint droplet.yaml
```

### Patches Not Applying

- The target must be `/etc/hyprnux/hyprland.d/40-droplet-<its own name>.lua`, mode `append`
- A `files:` target must be on the allow-list and must not exist yet
- Payloads: in the droplet folder, not links, not writable by group or others, 64 KiB at most
- Only system droplets are installed; `hyprnux-droplet validate` names the refused field

## Resources

- [Main Documentation](../README.md)
- [Implementation Details](IMPLEMENTATION.md)
- [Development](DEVELOPMENT.md)
- [Example Repository](https://github.com/hyprnux/droplets)

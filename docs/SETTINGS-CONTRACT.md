# Contract between the engine and Hyprnux Settings

This file is the public contract between `hyprnux-droplet` and the Hyprnux
Settings app. Settings never reads the engine's files (the state, the
journal, the droplet folders) and does not run the engine to read: its pages
run as the person, in a sandbox that reads neither `/sys`, `/etc` nor `/var`,
so they read the files that root writes in `/run/org.hyprnux.droplet` in the
formats below (the inventory, the operation file, the compatibility file and
the status of the catalogue). The only thing Settings asks the engine to do is
a change, through `hyprnux-droplet op ...`, run as root by its helper (section
4). Anything not described here is not part of the contract and can change in
any release.

The contract has one version number per document, `schema`. The inventory
(`hyprnux-droplet inventory --json`, and the file of section 6), the operation
file (section 4) and the compatibility file (section 5) are all at schema 1. The engine carries the
contract in this file and in its golden file,
[`tests/golden/inventory-v1.json`](../tests/golden/inventory-v1.json), which the
test `test_inventory_matches_golden_file` compares with the real output on a
made-up machine.

## 1. Version rules

1. `schema` is an integer. Settings accepts `schema == 1` only; any other
   value makes the source unavailable.
2. Without changing `schema`, the engine may:
   - add an optional key, at any level (Settings ignores keys it does not
     know);
   - add a value to a closed list that has a fallback in section 2.
3. Everything else raises `schema` to 2: removing or renaming a key, changing
   the type or the meaning of a key, a new value in a closed list that has no
   fallback.
4. When a schema 2 ships, the engine keeps the schema 1 output behind
   `inventory --json --schema 1` for at least one release of Settings. Nothing
   implements that yet.
5. The reader of a closed list must not reject a value it does not know. A
   plain enumeration that fails on an unknown word would make the whole source
   fail; every closed list needs a catch-all variant that applies the fallback
   of section 2.

All words in closed lists are written in snake_case.

## 2. Closed lists and their fallbacks

| Field | Values in schema 1 | Fallback for an unknown value |
|-------|--------------------|-------------------------------|
| `droplets[].state` | `partial`, `applied`, `available`, `blocked`, `other_edition` | Unavailable group, no action |
| `devices[].state` | `applied`, `available`, `kernel_driver`, `unsupported` | As `unsupported` |
| `family` (device or droplet) | `camera`, `infrared`, `fingerprint`, `graphics`, `wifi`, `audio`, or `null` | As `null` (no subtitle) |
| `bus` | `pci`, `usb`, `acpi` | Shown as is, in the report only |
| `droplets[].source` | `system`, `local`, `catalog` | As `local` (English description) |
| `blocked[]` | `kernel_too_old`, `no_boot_kernel`, `kernels_unreadable`, `module_index_unreadable`, `module_masked`, `module_missing`, `external_module`, `package_present`, `packages_unreadable`, `system_update_needed`, `withdrawn`, `requires_withdrawn`, `catalog_unresolvable`, `needs_newer_engine` | Generic "blocked for another reason" |
| `withdrawn.reason` | `malicious`, `vulnerable`, `superseded`, `broken`, `other` | As `other` |
| `last_run.reason` | `null`, `nothing`, `last_was_remove`, `last_was_resume`, `legacy_entry`, `other` | As `other` |
| `compat[]` (optional key) | `module_not_built`, `kernel_series_not_covered`, `kernel_too_old`, `no_boot_kernel`, `kernels_unreadable`, `module_index_unreadable`, `module_masked`, `module_missing`, `external_module` | Not repairable, generic text |
| `catalog.state` (optional block) | `verified`, `stale`, `invalid`, `absent`, `no_anchor` | As `absent` |
| `catalog.last_check.result` (optional block) | `never_checked`, `admitted`, `unchanged`, `unreachable`, `http_error`, `too_large`, `bad_signature`, `off`, `fetch_failed`, `invalid`, `no_anchor`, `stale`, `clock`, `local_not_chosen`, `below_floor`, `bad_files`, `store_full`, `store_error` | Generic text, as for the other closed lists |
| Operation file `verb` | `install`, `remove`, `undo`, `sync` | Generic "operation in progress" label, no step text |
| Operation file `step` | `queued`, `planning`, `applying`, `removing`, `fetching`, `finishing`, `null` | No text |
| Operation file `result` | `ok`, `partial`, `busy`, `not_applicable`, `refused`, `failed`, `interrupted`, `null` | As `failed` |

The `catalog.state` and `catalog.last_check.result` rows and the catalogue
values of `blocked[]` (`withdrawn`, `requires_withdrawn`,
`catalog_unresolvable`, `needs_newer_engine`) are produced by the engine from
the signed catalogue (section 4). The words of
`catalog.last_check.result` are the `outcome` words of the catalogue status
file (section 4) with their hyphens written as underscores, plus
`never_checked` for a machine where no admission has run. The `sync` verb and
the `fetching` step are produced since `op sync` exists (section 4). Of the
`compat[]` codes only
`module_not_built` can be repaired by installing the droplet again; every other
code, and any code a reader does not know, is not repairable and gets a
generic text. The texts shown for the codes belong to the Settings page the
`hyprnux-droplet` package ships, not to the Settings app. `kernel_too_old` has
its own text, and so has `system_update_needed`, which is a `blocked[]` code and
not a `compat[]` one. In French and in English:

- `kernel_too_old`: "Noyau trop ancien. Mettez le système à jour." and "Kernel too old. Update the system."
- `system_update_needed`: "Mettez d'abord le système à jour." and "Update the system first."

Like the others, these texts belong to that page, not to the Settings app.

## 3. `inventory --json`, schema 1

`hyprnux-droplet inventory` needs no root and writes nothing (the hidden
`--write` of section 6 is the one exception, for root). `--sysroot DIR`
and `--droplets-dir DIR` move the reads, as for `plan`. With no flag, the
droplets read are the ones a real `install` reads (the system folder and the
local folders root allowed with `local_apply`). The edition
is read like any read-only command: `HYPRNUX_EDITION`, else the edition file
of the system. Without `--json` the command prints a short English summary
for a person.

### Example

Trimmed to one device of each bus and one droplet. The complete output of a
made-up machine is the golden file.

```json
{
  "schema": 1,
  "edition": "community",
  "resolution_error": false,
  "machine": {
    "vendor": "Example Vendor",
    "model": "21XX0000",
    "version": "Example Laptop 1",
    "family": null
  },
  "devices": [
    {
      "id": "pci:0000:00:05.0",
      "family": "camera",
      "name": "Intel Corporation Example IPU Camera Bridge",
      "bus": "pci",
      "hw_id": "8086:7d19",
      "driver": "intel-ipu6",
      "state": "applied",
      "droplet": "camera-ipu6",
      "droplet_state": "applied"
    },
    {
      "id": "acpi:HIMX1092",
      "family": "infrared",
      "name": "Built-in infrared camera (HIMX1092)",
      "bus": "acpi",
      "hw_id": "HIMX1092",
      "driver": null,
      "state": "available",
      "droplet": "camera-hm1092-ir",
      "droplet_state": "available"
    }
  ],
  "droplets": [
    {
      "name": "camera-hm1092-ir",
      "state": "available",
      "family": "infrared",
      "source": "system",
      "shipped": true,
      "withdrawn": null,
      "catalog_unavailable": false,
      "description": "Built-in infrared camera behind the IPU6 camera bridge",
      "blocked": [],
      "editions": ["community", "pro", "enterprise"],
      "targets": [
        { "kind": "pci", "id": "8086:7d19" },
        { "kind": "acpi", "id": "HIMX1092" }
      ],
      "device_ids": ["acpi:HIMX1092"],
      "requires": ["camera-ipu6"],
      "required_by": [],
      "changes": {
        "packages": ["hyprnux-camera-ir-dkms"],
        "files": [],
        "patches": []
      }
    }
  ],
  "last_run": {
    "at": "2026-12-07T09:30:00Z",
    "droplets": ["camera-ipu6"],
    "undoable": true,
    "reason": null
  }
}
```

### Top level

| Key | Type | Meaning |
|-----|------|---------|
| `schema` | integer | Always `1`. See section 1. |
| `edition` | string | `community`, `pro` or `enterprise`. |
| `resolution_error` | boolean | True when the engine could not resolve the droplets together (two conflict, or one requires a droplet that does not match this machine). The droplet states are then the plain match of selectors and edition, and `blocked` is always empty. Settings greys out Install. |
| `machine` | object | The model of the computer. |
| `devices` | array | The hardware Settings shows. |
| `droplets` | array | The droplets that matter on this machine. |
| `last_run` | object or `null` | The last install run, as the row that offers Undo. |
| `catalog` | object | Optional: written when the machine has a catalogue store or a record of a look at one. Absent means "no catalog". See below. |

A machine that never admitted a catalogue and never looked for one has no
`catalog` key, and the rest of the output is exactly what it is without the
feature. Settings reads the absence as "no catalog". The key is also absent
when a read flag (`--sysroot`, `--droplets-dir`) moves the read, since the
store belongs to the running machine, not to the tree the flag points at.

### `catalog`

Optional. It is only in `inventory --json`, never in `status --json`. When
present it has these keys, in this order; a key that has no value in the
current state is `null`. The signer and the series are those of the index the
store holds, even when that index no longer verifies; `issued`, `expires` and
`known` are the index's own and are there only while its signature checks
(`verified` or `stale`).

| Key | Type | Meaning |
|-----|------|---------|
| `state` | string | `verified`, `stale`, `invalid`, `absent` or `no_anchor` (section 2). `stale` is worked out at each read from `expires`. |
| `reason` | string or `null` | Only with `invalid`: why the index was refused, from the closed list of the verification, in snake_case. `local_not_chosen`: the series is signed by a local anchor that the configuration does not choose now (the developer's catalog is off, or names another anchor); the droplets laid down from it are then `catalog_unavailable`. |
| `signer` | string or `null` | Who signed the index held: `hyprnux` or `local:<name>`. |
| `source` | string | Where the catalogue is fetched from, as configured. |
| `auto` | boolean | Whether the automatic search is on. |
| `serial` | integer or `null` | The series of the index held. |
| `issued` | string or `null` | When that index was issued, RFC 3339, UTC, whole seconds. |
| `expires` | string or `null` | When it expires, in the same form. |
| `known` | integer or `null` | How many droplets that index lists. |
| `last_check` | object | `at` (RFC 3339, UTC, whole seconds, or `null` when no admission has run) and `result` (closed list of section 2). |

### `machine`

Each key is a string or `null`. The texts come from the firmware (DMI files
readable by every user): `vendor` is the system vendor, `model` the product
name, `version` the product version (on many laptops the name printed on the
box), `family` the product line. An empty text and the placeholders firmware
vendors leave behind (`Default string`, `To Be Filled By O.E.M.`, and the
like) are `null`. Each text is cleaned like the texts of the devices: control
characters and invisible format characters (soft hyphens, zero-width
characters, direction marks and isolates, invisible operators, tags) are
removed, the ends are trimmed and the text is cut to 128 bytes, so that it is
safe to print as it is. Settings shows `family`, then `version`, then `model`.

The machine block never holds the BIOS version, the CPU, a serial number or a
UUID. This is also why `inventory --json` gives the vendor and the model while
`status` gives neither: `status` is made to be pasted in a public report and
shows device counts only.

### `devices[]`

Sorted by `family` (in the order of the closed list, devices without a family
first), then by `id`.

| Key | Type | Meaning |
|-----|------|---------|
| `id` | string | Stable identity: `pci:<slot>`, `usb:<sysfs name>` or `acpi:<hid>`. The target of `droplets[].device_ids`. |
| `family` | string or `null` | The family of the device class; for a class the engine does not know, the family of the linked droplet. `null` only for a device that a droplet without a family is linked to. |
| `name` | string | Display name: the vendor and device names of `pci.ids`, the USB manufacturer and product strings, or the hardware id when nothing better is known. Text from a device has its control characters removed and is cut to 128 bytes. An ACPI device is named after its family, `Built-in infrared camera (HIMX1092)` or `Built-in camera (OVTI08F4)`. |
| `bus` | string | `pci`, `usb` or `acpi`. |
| `hw_id` | string | `vvvv:dddd` in lower-case hexadecimal for PCI and USB; the hardware id for ACPI. |
| `driver` | string or `null` | Name of the kernel driver bound to the device (the last part of its `driver` link; `vfio-pci` and `pci-stub` count as none). `libfprint` for a recognised fingerprint reader, which has no kernel driver. |
| `state` | string | See below. |
| `droplet` | string or `null` | Name of the strongest droplet linked to the device. |
| `droplet_state` | string or `null` | The `state` of that droplet. |

`state` is the first rule that applies:

1. `applied`: a linked droplet is applied whole.
2. `available`: a linked droplet is available or partial. This comes before the
   driver: a camera can have its kernel driver and still lack its software.
3. `kernel_driver`: a driver holds the device.
4. `unsupported`: nothing handles it.

A linked droplet that is only `blocked` or `other_edition` does not change the
state; `droplet` and `droplet_state` still name it.

The strongest droplet is the one whose state comes first in this order:
`applied`, `partial`, `available`, `blocked`, `other_edition`; the name breaks
a tie.

Which devices are listed:

- PCI devices by class: `0300`, `0302` and `0380` are `graphics`; `0280` is
  `wifi`; `0401` and `0403` are `audio`; `0400` is `camera`; `0480` is `camera`
  for Intel only. A PCI device of any other class is listed only when a droplet
  is linked to it.
- USB devices: a UVC camera is `camera`, or `infrared` when its product text
  contains `infrared` or the word `IR` (a best-effort guess); a reader listed
  in the fingerprint database of systemd-udev is `fingerprint`. A USB device
  is linked to a droplet only through a `type: family` selector (below); a USB
  camera is never linked.
- ACPI nodes: one row for each hardware id that an ACPI selector of a `camera`
  or `infrared` droplet matches on this machine, when that droplet is linked
  to no PCI device. A camera droplet shown on its imaging unit adds no ACPI
  row: its sensor and its bridge sit behind that same device.
- A device with neither a family nor a linked droplet is not listed. The
  engine never guesses a family.

A droplet is linked to a PCI device when one of its non-negated PCI selectors
matches that device alone, an `or` being searched, and its family agrees with
the device class: when both are known they must be equal. The infrared
sensor's droplet also selects the imaging unit by its PCI id, but that unit is
the colour camera's; the infrared droplet gets the sensor's ACPI row instead.

A USB fingerprint reader is linked to every droplet with a selector
`type: family, family: fingerprint` (an `or` being searched), whatever the
family key of that droplet says. The device state follows the same rules as
for a PCI device: `applied`, `available`, then `kernel_driver` (the reader
reports `libfprint`).

### `droplets[]`

Sorted by `state` in the order of the closed list (`partial`, `applied`,
`available`, `blocked`, `other_edition`), then by `name`.

A droplet has a row when the state records it (then it is `partial` or
`applied`, `blocked` is empty and `compat` may be set), or when all its
selectors match this machine and its source is one `install` applies. The
state is then `other_edition` when only the edition condition fails,
`available` when `install` would apply it, and `blocked` when a system check
refuses it, when system updates are waiting and installing it would run
`pacman -S`, or when the catalog's withdrawals or rules set it aside (see the
codes below). A droplet for other hardware, or set aside by a more specific
droplet, has no row.

| Key | Type | Meaning |
|-----|------|---------|
| `name` | string | The identity of the droplet. |
| `state` | string | See above. `partial` means an earlier run left something to finish or take back. |
| `family` | string or `null` | The `family` the droplet file declares. |
| `source` | string | `system` (shipped by the package), `local` (a local folder), `catalog` (a droplet of the signed catalogue, offered or applied from it). Tells Settings which description to use. |
| `shipped` | boolean | True while a source that `install` applies still ships the droplet. False when only the state knows it (the droplet was applied, then the package dropped it) or when only a source `install` never applies has it. A droplet only the state knows has a minimal row (empty `description`, `family` null, empty `targets`, all three editions); either way Settings offers Remove only. |
| `withdrawn` | object or `null` | `null` unless a withdrawal, from the package or from the catalog, holds back the version of this row: the one applied, or else the one in force. A droplet that is withdrawn and applied stays applied and is never removed by itself; one that is withdrawn and not applied is `blocked` with the code `withdrawn`. When set: `reason` (closed list), `note` (English text or `null`), `replaced_by` (a droplet name or `null`). |
| `catalog_unavailable` | boolean | True when the droplet was applied from the catalog and the catalog does not serve that copy now (the index is absent, invalid or without an anchor, or no longer offers that version, or offers only an older one, or a copy of the same version that is not the manifest the record pins). The plan gives it no step and leaves what is applied alone: an older copy never takes the droplet down unless a withdrawal in force names the version applied. `false` for every other droplet. |
| `differs` | boolean | Optional: absent when false. True when the catalog and the package ship the same version of the droplet with different files; the package copy is the one kept. |
| `description` | string | The English description of the droplet file. |
| `blocked` | array of strings | Why a `blocked` droplet cannot be applied: closed codes only, each once, in the order the checks found them. Never the engine's free text, a module name or a path. |
| `compat` | array of strings | Optional: absent when there is nothing to report, never an empty list. Why a `partial` or `applied` droplet may not work on this machine's kernels, from the closed list of section 2, each code once, in the order of that list. Computed at each read from the droplet file a source ships today and the bootable kernels, never from the running kernel; a droplet only the state knows has none. See below. |
| `editions` | array of strings | The editions the droplet is for, in the order `community`, `pro`, `enterprise`; all three when the droplet has no edition condition. |
| `targets` | array of objects | What the droplet looks for, from its selectors with `or` flattened (see below). |
| `device_ids` | array of strings | The `id` of every device row linked to the droplet. |
| `requires` | array of strings | Droplets that must be applied first. |
| `required_by` | array of strings | Applied or partial droplets that require this one, sorted. Removing the droplet while this list is not empty breaks them. |
| `changes` | object | What the droplet adds to the system: `packages`, `files` and `patches`, each a list of strings. |

`system_update_needed` means that pacman's read-only listing shows system
updates waiting and that installing the droplet would run `pacman -S`: a
package to add, or a DKMS package to install again for a module not built. The
engine never installs by halves, so it sets aside only such droplets and the
others go on: a droplet with every package installed, a removal and an undo
are not touched. The code is computed from the plan an install would make on
this machine, for a droplet the state does not record: a recorded droplet
keeps its row with an empty `blocked` (the repair of a recorded droplet whose
module is not built installs its `-dkms` packages again, which is `pacman -S`:
`op install` of it is refused the same way, and the engine asks again right
before it, so nothing is reinstalled while updates wait), and a droplet that
requires a set-aside one stays `available`. It is never set under
`--sysroot` or `--droplets-dir` (pacman is not asked then), and an answer
pacman cannot give adds no code.
`op install` of such a droplet ends `refused`, with nothing written.

The four catalog codes are set the same way, for a droplet the state does not
record, and each droplet is set aside alone: the others go on and
`resolution_error` stays false. `withdrawn` means a withdrawal holds back the
version in force (the row's `withdrawn` says why); `needs_newer_engine` comes
after it when the version the catalog offers in its place asks for a newer
engine than this one. `requires_withdrawn` means it requires a droplet that is
withdrawn, directly or through another. `catalog_unresolvable` means a droplet
of the catalog cannot join the droplets already kept (a requirement is not
met, it conflicts with one, it would exclude one, or it would make a
cycle); the copy of the package
of the same name, when there is one, stays in its place.

`compat` is placed right after `blocked`. A droplet that has it is one to
repair, not one that works. The codes, from the engine's checks of the kernels
it can boot:

| Code | Meaning | Repairable |
|------|---------|------------|
| `module_not_built` | A bootable kernel of the series the droplet's DKMS package builds for has no DKMS copy of a module of the droplet (a copy outside the kernel tree, or one the DKMS records show it installed inside): the build failed or has not run. | Yes |
| `kernel_series_not_covered` | No bootable kernel is of that series: the kernel moved on and only a new version of the DKMS package can follow. | No |
| `kernel_too_old` | No bootable kernel is at least the droplet's `conditions.kernel.min`. | No |
| `no_boot_kernel`, `kernels_unreadable`, `module_index_unreadable` | The kernels, or the module index of one, cannot be found or read. | No |
| `module_masked`, `module_missing`, `external_module` | A module the droplet needs resolves to a DKMS copy, is missing, or has a DKMS copy (outside the kernel tree, or recorded by DKMS inside it). | No |

Only `module_not_built` is repairable. Retry means `op install <name>` with
the name of the droplet, as for a `partial` droplet: no new command. For a
droplet applied whole, the engine then only installs again its packages
whose name ends in `-dkms` (each must be installed already), which builds
the modules again for every kernel, and checks again; nothing else of the
droplet is touched, and when the module is still not built the droplet stays
applied as it was and the result is `failed`. While system updates are
waiting the engine installs nothing again: the result is `refused`, with
nothing written (`failed` if the updates appear only between the plan and the
reinstall, the droplet staying applied as it was), and Retry works once the
system is updated. A reader that meets a code
it does not know treats it as not repairable and shows a generic text (the
texts of the known codes: see section 2). The suggested display: a droplet
whose codes are all repairable goes in the group to repair with Retry; with
any other code it is shown as not working, with no button. When several codes
are present, the most serious wins.

`targets[]` has one entry per selector leaf that names hardware: `kind` is
`pci` with `id` `vendor:device` (or the vendor alone when the selector has no
device), `pci_class` with `id` `vendor:class`, `acpi` with the hardware id, or
`dmi` with the text as written in the droplet file (one entry for each DMI text
the selector sets). A negated PCI selector, a CPU selector and a `family`
selector name no hardware and are left out: `kind` has no fallback value in
this contract, so a new value would raise `schema`. A `family` selector links
a device through `device_ids` instead.

`changes` is what the state recorded for a `partial` or `applied` droplet
(packages the install added, whole files, patch files), and for any other
droplet what an install would add: the packages not installed yet (all of them
when the package database cannot be read), then the file and patch targets.
They are system paths, never personal ones.

### `last_run`

`null` when the history is empty. Otherwise it describes the same run `undo`
would revert (the engine computes both with one function, so the row and the
effect cannot disagree).

| Key | Type | Meaning |
|-----|------|---------|
| `at` | string | RFC 3339, UTC, whole seconds: when the run happened. |
| `droplets` | array of strings | The droplets the run applied that are still applied, in undo order (the last one applied first). Empty when `undoable` is false. |
| `undoable` | boolean | Whether `undo` would revert this run. |
| `reason` | string or `null` | `null` when `undoable`. Otherwise `nothing` (the last run was an undo, or everything it applied is gone), `last_was_remove` (the last run removed a droplet), `last_was_resume` (the last run finished a cut run), `legacy_entry` (an install recorded by an older version, which `undo` cannot group), or `other`. |

## 4. Operation file and op commands

Settings changes the machine through `hyprnux-droplet op ...`, run as root by
its helper, and learns how the change goes by reading one file. The commands
are hidden from `--help`: they are part of this contract, not of the
command-line interface for people (`install`, `disable` and `undo` are).

### The file

`/run/org.hyprnux.droplet/operation.json`, schema 1. Only `op` writes it; the
engine keeps one file, for the operation in progress or the last one since the
boot. Only the operation that holds the run lock writes its progress there;
an operation that is refused (see below) writes its closed file only when the
file in place does not say `running` for a process that is alive. The file is
a single JSON object, the keys always in this order:

| Key | Type | Meaning |
|-----|------|---------|
| `schema` | integer | `1`. |
| `id` | string | 32 lower-case hex digits, new for each operation. |
| `verb` | string | `install`, `remove`, `undo` or `sync`. |
| `name` | string or `null` | The droplet asked for, as typed (cut to 64 characters); `null` for `undo` and `sync`. |
| `state` | string | `running`, `done` or `failed`. |
| `step` | string or `null` | `queued`, `planning`, `applying`, `removing`, `fetching` (the step of `sync`), `finishing`; `null` once the operation has ended. |
| `progress` | object or `null` | `{"done": n, "total": m}`: the droplets of the run handled so far, out of all of them. `null` until the run is planned. There is no percentage: a package build has no known length. |
| `droplets` | array of strings | The droplets the run handles, in order; empty until the run is planned. For `install` they include the required droplets, which come first. |
| `pid` | integer | The process id of `op`, the main process of its unit. |
| `started_at` | string | RFC 3339, UTC, whole seconds, `Z`. |
| `finished_at` | string or `null` | The same, `null` while the operation runs. |
| `result` | string or `null` | `null` while it runs, then `ok`, `partial`, `busy`, `not_applicable`, `refused`, `failed` or `interrupted`. |

`state` is `done` when `result` is `ok` or `not_applicable`, and `failed` for
every other result. The results mean:

| `result` | Meaning |
|----------|---------|
| `ok` | Everything asked was done. |
| `partial` | A droplet of the run is left `partial`: trying again may finish it. |
| `busy` | Another run (a command line, the first-boot script) holds the run lock. Nothing was changed. The file says so only when no live operation's file says `running`. |
| `not_applicable` | The droplet cannot work on this machine, whatever is tried again (no kernel of the series it covers). |
| `refused` | Refused before anything was written: a name that is not a droplet name, a droplet that is not applied or that another applied droplet requires, nothing to undo, an install the engine will not make (a droplet set aside because system updates are waiting, for one). A name that is not a droplet name is refused before the lock is taken, and then the file says so only when no live operation's file says `running`. |
| `failed` | Anything else. |
| `interrupted` | Stopped by a signal (the unit was stopped) noted while pacman ran. The engine let pacman end, then went back as it does for any failed run; `droplets` says what was in the run. |

A droplet left `partial` by a run that was interrupted is `interrupted`, not
`partial`: the signal is the cause worth showing.

The file is written like this, so that a reader never sees half of it:

- the folder `/run/org.hyprnux.droplet` is made at boot (`tmpfiles.d`), and `op`
  makes it if it is missing. `op` writes nothing unless the folder is a real
  folder (not a link) owned by root that nobody else can write in; otherwise
  it says so on its standard error and the operation goes on without a file;
- the file is written to a new name in that folder, synced, then renamed over
  `operation.json`, and the folder is synced. Mode 0644, at most 4 KiB.
- every write, and every check that decides one, is made under an exclusive
  lock of a lock file `.lock` of the folder, held for the milliseconds a
  write takes, so two processes never replace the file at the same time. The
  lock file is one only root can open (mode 0600, one link, never a link
  itself); the folder is never locked, since every account can open it. The
  wait for the lock is at most 2 seconds: past it the write is skipped and
  `op` says so on its standard error, so a holder that never lets go cannot
  stop an operation. Readers never open `.lock` and ignore it;
- `op` checks the name, then takes the run lock, and only then writes the file
  (`state: running`, `step: queued`). It is rewritten at each change: the run
  is planned, a droplet ends, the operation ends. The final write happens
  while `op` still holds the run lock;
- an `op` that stops before it holds the run lock (a name that is not a
  droplet name, then `refused`; a run lock another run holds, then `busy`)
  writes its closed file only when the file in place does not say `running`
  for a process that is alive. When one does, that file is left exactly as it
  is, so that Settings keeps seeing the operation in progress; the refused
  `op` still exits 1 and says why on its standard error. A `running` file
  whose process is gone, a closed file and a missing file are replaced.

A reader accepts a regular file only, owned by root, of at most 64 KiB, and
reads it without following links. Settings reads nothing else of the engine
than the operation file, the inventory and the compatibility file (section 5):
`last_run` and `droplets[].state` in the inventory give the long-term picture,
the file gives the operation in progress. Texts of the engine's own messages
never go in the file; they go to the journal of the unit.

### Commands

All of them need root and none of them takes an option.

| Command | What it does |
|---------|--------------|
| `/usr/bin/hyprnux-droplet op install <name>` | Installs `<name>` and the droplets it requires, and writes the file from the first moment to the last. Also the way to retry a `partial` droplet. |
| `/usr/bin/hyprnux-droplet op remove <name>` | Disables `<name>`. Refused (`refused`) when it is not applied or when an applied or partial droplet requires it. |
| `/usr/bin/hyprnux-droplet op undo` | Reverts the last install, as `undo` does (the `last_run` of the inventory says what that is). |
| `/usr/bin/hyprnux-droplet op sync` | Looks for the signed catalogue of droplets now: starts the fetch unit and then the admission unit, waits for each, and closes the file with a result taken from the admission's status (see "`op sync`" below). It takes no name and changes no droplet. This is what the Settings page's "Check now" runs, and the only thing it has to run. |
| `/usr/bin/hyprnux-droplet op finish` | For `ExecStopPost`, which runs once `op` has ended. Does nothing when the file is already closed, or when it says `running` for a process that is still alive (a run that goes on). When it says `running` for a process that is gone, closes it as `failed` with `result: interrupted` and `finished_at`. Never touches the journal and always exits 0. |
| `/usr/bin/hyprnux-droplet resume` | For `hyprnux-droplet-resume.service`: replays the journal a cut left, if there is one, otherwise says so and does nothing. |

Rules for `op`:

- The environment `PATH=/usr/bin` and `LC_ALL=C` is enough. The only other
  variable the engine looks at is `HYPRNUX_EDITION`, as `install` does, and
  only to check it against the machine's edition file when it is set.
  `--dry-run` is refused (`op` has no preview).
- The order is: the name, the run lock, then the file. The name is checked
  again (`^[a-z0-9][a-z0-9_-]{0,63}$`). A name that fails gives
  `result: refused`, written as said above, and exit 1.
- `op` takes the engine's run lock, alone, right after the name, and keeps it
  until it exits. When it is already held, `op` writes `result: busy`, as
  said above, and exits 1. With the lock held it writes the file, starts the
  inhibitor, then reads the state and replays a journal a cut run left, as
  every run does after the lock.
- `op` holds a blocking shutdown inhibitor for the whole run: a child
  `/usr/bin/systemd-inhibit --what=shutdown --mode=block --who=hyprnux-droplet
  --why=<reason> /usr/bin/cat`, connected by a pipe, which ends when `op`
  exits or dies. The reason is "Modification des droplets en cours" when the
  `LANG` of `/etc/locale.conf` starts with `fr`, and "Changing hardware
  droplets" otherwise. When the inhibitor cannot start, `op` says so on its
  standard error and goes on. The child's own standard error is `op`'s, so
  what `systemd-inhibit` says (the login manager refusing, for one) reaches
  the journal of the unit, and a child that has ended with a failure by the
  end of the run is said on standard error too.
- A SIGINT (the stop of the unit) is noted: the engine lets the pacman in
  progress end, then goes back as it does for any failed run, and the result
  is `interrupted`. The unit must send it to `op` alone (`KillMode=mixed`,
  `KillSignal=SIGINT`), never to pacman or its hooks.
- `op sync` takes no name, so there is no name check: the order is the run
  lock, then the file (`running`, step `fetching`), as for the others, and
  `busy` when the lock is held. It holds no shutdown inhibitor and reads no
  state: a fetch changes no droplet, the store is published by one rename,
  and a cut sync only has to be made again. It ends with `droplets` empty
  and `progress` `null`.
- Exit codes: `0` for `ok` and `not_applicable`, `1` for every other
  result, `2` for a command line the parser does not accept (no file is
  written). Settings reads the file, not the code; `--collect` of the unit
  keeps nothing else.
- `resume` exits `0` when there was nothing to do or the replay worked, `1`
  otherwise.

### `op sync`

The two units it starts are described under "Units" below. When both have
ended, `op sync` reads the admission's status (`catalog.json`, next section)
and closes the file with the result the status word gives:

| Word of the status | `result` |
|--------------------|----------|
| `admitted` (a newer series was taken), `unchanged` (nothing newer), `off` (the automatic search is off, so there was nothing to do) | `ok` |
| `unreachable`, `http-error`, `too-large`, `bad-signature`, `fetch-failed`, `invalid`, `no-anchor`, `stale`, `clock`, `local-not-chosen`, `below-floor`, `bad-files`, `store-full`, `store-error` | `failed` |

The closed result list has no word that says more than `failed`, and the
reason is in the word, which Settings reads in `catalog.json`. A unit that ended
with a failure, a status that is missing or cannot be read, and a program that
could not be started are `failed` too, whatever an older status said. `op
sync` also prints the word on its standard output. It is `busy` when the run
lock is held (a change in progress), and `interrupted` when the unit that runs
it is stopped, as for the others.

### The status of the catalogue

`/run/org.hyprnux.droplet/catalog.json` is the copy of the store's `status.json`
that the admission writes as root, under the same folder lock and by the same
rename as the other files of that folder, after every pass, so that a page
that watches the folder wakes up. It is one JSON object, at most 4 KiB, with
these keys:

| Key | Type | Meaning |
|-----|------|---------|
| `schema` | integer | `1`. |
| `last_check` | string | RFC 3339, UTC, whole seconds: when the admission looked. |
| `outcome` | string | `admitted`, `unchanged`, `unreachable`, `http-error`, `too-large`, `bad-signature`, `off`, `fetch-failed`, `invalid`, `no-anchor`, `stale`, `clock`, `local-not-chosen`, `below-floor`, `bad-files`, `store-full`, `store-error`. A reader that meets another word shows a generic text, as for the other closed lists. |
| `reason` | string | Only with `invalid`: why the index was refused, from the closed list of the verification. Absent otherwise. |
| `anchor` | string | The signer of the series now current. Absent when there is none. |
| `serial` | integer | The series now current. Absent when there is none. |

The file is not an inventory and not the source of truth: after it changes,
Settings reads `inventory.json` (section 6) again for the `catalog` block.
That block is as recent as the last write of section 6: the end of an
admission does not write the inventory. The status file does not exist before
the first pass of a boot (the folder is made again at every boot), and its
absence reads as "not checked yet".

### Units

- `hyprnux-droplet-catalog-fetch.service` and
  `hyprnux-droplet-catalog-admit.service` (not enabled, no timer): the fetch
  runs as the user `hyprnux-droplet-fetch`, with no capability, and writes
  only its own runtime folder; the admission runs as root with no network,
  checks everything again and writes the store and `catalog.json`. The fetch
  unit starts the admission when it ends, whatever its end. They are started
  by a pacman hook after a system update, by the first-boot script, and by
  `op sync` (or `hyprnux-droplet catalog refresh`, which does the same without
  a file).
- `hyprnux-droplet-resume.service` (enabled by the package): runs
  `hyprnux-droplet resume` at boot when `/etc/hyprnux/droplets/journal.yaml`
  exists, after the local filesystems and before the first-boot unit. The
  unit has no default dependencies, so the login screen does not wait for
  it: it runs beside it, and the run lock keeps every other run (a change
  asked from Settings, the first-boot script) out until the replay has ended.
  A failed replay shows in the failed units, and the journal stays for the
  next boot.
- `hyprnux-droplet-inventory.service` (enabled by the package, no timer): runs
  `hyprnux-droplet inventory --write` once at every boot, after the local
  filesystems and the resume unit, and writes `inventory.json` (section 6).
  It may write in `/run/org.hyprnux.droplet` only, and has no network.
- `tmpfiles.d/hyprnux-droplet.conf` makes `/run/org.hyprnux.droplet`
  (`0755 root root`) at every boot.

## 5. Compatibility file

`/run/org.hyprnux.droplet/compat.json`, schema 1: a wake-up and a summary, never
the source of truth. The inventory is: after the file changes, Settings reads
`inventory.json` (section 6) again and reads `droplets[].compat` there. The
command writes that file too, right after `compat.json`.

The pacman hook (`hooks/hyprnux-droplet.hook`) runs
`hyprnux-droplet check-compat --quiet` after every transaction. As root, the
command writes the file, even when no droplet has a problem, so that a page
that watches the folder hears that a problem went away. It never fails the
transaction and always exits 0, and it takes no run lock: it only reads the
state, the droplet sources and the kernels. It writes the file under the same
exclusive lock as the operation file (the lock file `.lock` of the folder,
waited for at most 2 seconds; past it the write is skipped and said on its
standard error, and the hook goes on), with the same checks of the folder and
the same way of replacing the file (a new name, synced, renamed over the old
one). Owner root, mode 0644, at most 4 KiB: a report that would be
larger keeps its first droplets.

The file is a single JSON object, the keys always in this order:

| Key | Type | Meaning |
|-----|------|---------|
| `schema` | integer | `1`. |
| `checked_at` | string | RFC 3339, UTC, whole seconds, `Z`. |
| `droplets` | array of objects | Only the droplets that have at least one code, in the order of the state: `{"name": "...", "compat": ["module_not_built"]}`. Empty when all is well. The codes are those of section 2, with the same fallback. |

A reader accepts a regular file only, owned by root, of at most 64 KiB, and
reads it without following links, like the operation file. A missing file
means no check has run since the boot. Reading the file never replaces
reading the inventory: it can be older than the machine's state.

## 6. Inventory file

`/run/org.hyprnux.droplet/inventory.json`: exactly the value of
`hyprnux-droplet inventory --json` for this machine, schema 1, with the keys
and meanings of section 3, on one line followed by a new line. It exists
because a Settings page cannot run the engine (see the top of this file); the
pages that show the detected hardware and the compatible droplets read it, and
read nothing else about the machine.

Root writes it with the hidden command `hyprnux-droplet inventory --write`. The
command reads `/` only and takes no `--json`, `--dry-run`, `--sysroot` or
`--droplets-dir`. It is written:

- at every boot, by `hyprnux-droplet-inventory.service` (section 4);
- after each command that changes the state (`install`, `disable`, `upgrade`,
  `undo`, `resume`, the first-boot installs, and `repo local add|remove`), once
  the state is written, whether the command succeeded or failed;
- after `op install`, `op remove` and `op undo`, once the work is done and just
  before the operation file is closed, so that a page that sees the operation
  end reads the new inventory;
- by `check-compat --quiet`, which the pacman hook runs after every
  transaction, right after `compat.json`. That write runs inside the
  transaction, so it does not ask pacman whether system updates are pending:
  `system_update_needed` is not set by it, and the next write sets it again.

It is not written at any other time. A USB reader plugged in during the
session appears only at the next of these writes.

The file goes through the same checked path as the files of section 4: the
folder must be a real folder owned by root that nobody else can write in, the
write is made under the same lock, to a new name that is synced then renamed
over the old file, and the folder is synced. Owner root, mode 0644. The size
is at most 1 MiB; an inventory that would be larger is not written (it is not
cut) and the file in place stays. A file that cannot be written is one line on
the standard error of the command that tried, and never changes its exit code.
Reading the machine for it takes no run lock and uses no network, so it is the
same while an install or a pacman transaction runs.

A reader accepts a regular file only, owned by root, of at most 1 MiB, and
reads it without following links. A missing file means no inventory has been
written since the boot: the page shows "not available yet" and waits, since
the folder is watched and the file appears when it is written. A file can be
older than the machine, by the rule above, but it is never half written.

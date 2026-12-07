# Contract between the engine and Hyprnux Settings

This file is the public contract between `hyprnux-droplet` and the Hyprnux
Settings app. Settings never reads the engine's files (the state, the
journal, the droplet folders): it runs the engine and reads what the engine
prints or writes in the formats below. Anything not described here is not part
of the contract and can change in any release.

The contract has one version number per document, `schema`. The inventory
(`hyprnux-droplet inventory --json`) is at schema 1. The engine carries the
contract in this file and in its golden file,
[`tests/golden/inventory-v1.json`](tests/golden/inventory-v1.json), which the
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
| `blocked[]` | `kernel_too_old`, `no_boot_kernel`, `kernels_unreadable`, `module_index_unreadable`, `module_masked`, `module_missing`, `external_module`, `package_present`, `packages_unreadable`; reserved for later: `withdrawn`, `requires_withdrawn`, `catalog_unresolvable`, `needs_newer_engine`, `system_update_needed` | Generic "blocked for another reason" |
| `withdrawn.reason` | `malicious`, `vulnerable`, `superseded`, `broken`, `other` | As `other` |
| `last_run.reason` | `null`, `nothing`, `last_was_remove`, `last_was_resume`, `legacy_entry`, `other` | As `other` |
| `compat[]` (optional key, reserved) | `module_not_built`, `kernel_series_not_covered`, and the module codes of `blocked[]` | Not repairable, generic text |
| `catalog.state` (optional block, reserved) | `verified`, `stale`, `invalid`, `absent`, `no_anchor` | As `absent` |
| Operation file `verb` | `install`, `remove`, `undo`, `sync` | Generic "operation in progress" label, no step text |
| Operation file `step` | `queued`, `planning`, `applying`, `removing`, `fetching`, `finishing`, `null` | No text |
| Operation file `result` | `ok`, `partial`, `busy`, `not_applicable`, `refused`, `failed`, `interrupted`, `null` | As `failed` |

The `compat[]` and `catalog.state` rows, the `sync` verb, the `fetching` step
and the reserved values of `blocked[]` name what later versions of the engine
may add without a new schema; the engine does not produce them yet. Of the
`compat[]` codes only `module_not_built` can be repaired by installing the
droplet again; every other code, and any code a reader does not know, is not
repairable.

## 3. `inventory --json`, schema 1

`hyprnux-droplet inventory` needs no root and writes nothing. `--sysroot DIR`
and `--droplets-dir DIR` move the reads, as for `plan`. With no flag, the
droplets read are the ones a real `install` reads (the system folder and the
local folders root allowed with `local_apply`), never a git cache. The edition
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

There is no `catalog` key in this version. When a later version adds one,
Settings reads its absence as "no catalog".

### `machine`

Each key is a string or `null`. The texts come from the firmware (DMI files
readable by every user): `vendor` is the system vendor, `model` the product
name, `version` the product version (on many laptops the name printed on the
box), `family` the product line. An empty text and the placeholders firmware
vendors leave behind (`Default string`, `To Be Filled By O.E.M.`, and the
like) are `null`. Settings shows `family`, then `version`, then `model`.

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
  in the fingerprint database of systemd-udev is `fingerprint`. A USB device is
  never linked to a droplet, since droplets have no USB selector.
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

### `droplets[]`

Sorted by `state` in the order of the closed list (`partial`, `applied`,
`available`, `blocked`, `other_edition`), then by `name`.

A droplet has a row when the state records it (then it is `partial` or
`applied`, and `blocked` is empty), or when all its selectors match this
machine and its source is one `install` applies. The state is then
`other_edition` when only the edition condition fails, `available` when
`install` would apply it, and `blocked` when a system check refuses it. A
droplet for other hardware, or set aside by a more specific droplet, has no
row.

| Key | Type | Meaning |
|-----|------|---------|
| `name` | string | The identity of the droplet. |
| `state` | string | See above. `partial` means an earlier run left something to finish or take back. |
| `family` | string or `null` | The `family` the droplet file declares. |
| `source` | string | `system` (shipped by the package), `local` (a local folder), `catalog` (not produced yet). Tells Settings which description to use. |
| `shipped` | boolean | True while a source that `install` applies still ships the droplet. False when only the state knows it (the droplet was applied, then the package dropped it) or when only a source `install` never applies has it. A droplet only the state knows has a minimal row (empty `description`, `family` null, empty `targets`, all three editions); either way Settings offers Remove only. |
| `withdrawn` | object or `null` | Always `null` until a catalog can withdraw droplets. When set: `reason` (closed list), `note` (English text or `null`), `replaced_by` (a droplet name or `null`). |
| `catalog_unavailable` | boolean | Always `false` until a catalog can stop serving a droplet that is applied. |
| `description` | string | The English description of the droplet file. |
| `blocked` | array of strings | Why a `blocked` droplet cannot be applied: closed codes only, each once, in the order the checks found them. Never the engine's free text, a module name or a path. |
| `editions` | array of strings | The editions the droplet is for, in the order `community`, `pro`, `enterprise`; all three when the droplet has no edition condition. |
| `targets` | array of objects | What the droplet looks for, from its selectors with `or` flattened (see below). |
| `device_ids` | array of strings | The `id` of every device row linked to the droplet. |
| `requires` | array of strings | Droplets that must be applied first. |
| `required_by` | array of strings | Applied or partial droplets that require this one, sorted. Removing the droplet while this list is not empty breaks them. |
| `changes` | object | What the droplet adds to the system: `packages`, `files` and `patches`, each a list of strings. |

`targets[]` has one entry per selector leaf that names hardware: `kind` is
`pci` with `id` `vendor:device` (or the vendor alone when the selector has no
device), `pci_class` with `id` `vendor:class`, `acpi` with the hardware id, or
`dmi` with the text as written in the droplet file (one entry for each DMI text
the selector sets). A negated PCI selector and a CPU selector name no hardware
and are left out.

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

This section is described with the op commands, in the document that
introduces them.

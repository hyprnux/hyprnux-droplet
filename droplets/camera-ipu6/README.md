---
title: IPU6 camera droplet
description: "The camera-ipu6 hardware droplet: the part every built-in camera on an Intel IPU6 shares, what it installs, and how the camera stack droplets build on it."
audience: contributor
---

# IPU6 camera droplet

The base droplet of the built-in camera on an Intel IPU6. It asks for one
package, `hyprnux-camera-tuning`: the rule that hides the raw IPU6 video
nodes, the camera through PipeWire in Firefox, Zen and Chromium, and the
camera I2C rule. Every IPU6 machine needs these, whatever draws the
picture. The same package carries libcamera tuning, software ISP settings,
an EGL drop-in and libcamera rules, which do nothing where libcamera is not
installed. No patch, no `files:` entry, no kernel check, no script. Users
read the Built-in camera guide.

The picture comes from the Hyprnux camera stack in Rust,
`hyprnux-camera-stack`, and there is no libcamera route on an IPU6:
`pipewire-libcamera` beside the stack would show two PipeWire nodes for one
sensor. Each machine gets one of these droplets, on top of this one:

| Machine | Droplet |
|---|---|
| Any IPU6 machine | [camera-ipu6-stack](../camera-ipu6-stack/README.md): the stack and its virtual camera |
| OV08X40 behind the CVS bridge on any of the six IDs | [camera-ov08x40-cvs](../camera-ov08x40-cvs/README.md): the same two packages and the fixed drivers; it takes the place of camera-ipu6-stack |
| OV02E10 behind the IVSC bridge on `8086:7d19` | [camera-ov02e10-ivsc](../camera-ov02e10-ivsc/README.md): the same two packages; it takes the place of camera-ipu6-stack |

## Machines it selects

One selector of `type: or`: any one of these PCI devices matches.

| PCI ID | Measured |
|---|---|
| `8086:7d19` | Yes, on both machines measured |
| `8086:a75d`, `8086:462e`, `8086:465d`, `8086:4e19`, `8086:9a19` | No: IDs the kernel driver `intel_ipu6` binds (`modinfo -F alias intel_ipu6`, kernel 7.3.4) |

No ACPI selector: every camera sensor on an IPU6 needs these settings.

## How it fits with the other camera droplets

| Droplet | Link |
|---|---|
| [camera-libcamera](../camera-libcamera/README.md) | The fallback for the other Intel imaging units. It also matches an IPU6 (vendor `8086`, class `0480`), so this droplet lists it in `excludes_when_present`: the resolver drops it because this droplet scores higher (80 against 60). The libcamera route is not offered on an IPU6 (two PipeWire nodes for one sensor) |
| [camera-ipu6-stack](../camera-ipu6-stack/README.md) | The picture route: the stack and its virtual camera. Same selector as this droplet, `requires: [camera-ipu6]` |
| [camera-ov08x40-cvs](../camera-ov08x40-cvs/README.md) | The stack and the fixed drivers on one sensor and bridge. It has `requires: [camera-ipu6]` and excludes camera-ipu6-stack |
| [camera-ov02e10-ivsc](../camera-ov02e10-ivsc/README.md) | The stack on one sensor and bridge. It has `requires: [camera-ipu6]` and excludes camera-ipu6-stack |
| [camera-hm1092-ir](../camera-hm1092-ir/README.md) | The infrared sensor driver, `requires: [camera-ipu6]` |

A droplet for one sensor or bridge adds only its own part and
`requires: [camera-ipu6]`. This droplet is never excluded: the four other
IPU6 droplets require it, and the resolver refuses a plan where a required
droplet is left out.

## Check it

```bash
cd hyprnux-droplet
HYPRNUX_EDITION=community cargo run -p hyprnux-droplet -- plan \
  --droplets-dir droplets --sysroot tests/fixtures/sysfs-ipu6
```

On this fixture (OV08X40 without the CVS bridge) it prints
`camera-ipu6 v2` and `camera-ipu6-stack v1` in the plan and
`camera-libcamera - ExcludedByMoreSpecific`. With
`tests/fixtures/sysfs-ipu6-cvs` it prints `camera-ipu6 v2` and
`camera-ov08x40-cvs v7`, and camera-ipu6-stack excluded too. The test
`test_shipped_camera_plans_by_machine` plans each case: the OV08X40 with
bridge (stack and drivers, no libcamera), the OV02E10 behind the IVSC
bridge, the OV08X40 without bridge, another IPU6 ID, an old kernel, no
camera, and an imaging unit outside this list.

## Limits

- Only `8086:7d19` was measured. The other IDs get the same packages
  untried.
- On an IPU6 whose sensor the stack refuses, this droplet is all the machine
  gets: no libcamera is offered there.
- A new `version` of this file reaches a machine where it is applied: the
  next `hyprnux-droplet install` or `upgrade` brings the droplet to the
  shipped version, and so does the first-boot service while its marker is
  not written. A machine whose `firstboot-done` marker is already written
  does not get it by itself: `sudo hyprnux-droplet upgrade` (or
  `install`). See
  [Upgrade, downgrade, repair](../../README.md#upgrade-downgrade-repair).

## When to drop it

When the IPU6 needs no package of ours: never while a camera route is
ours.

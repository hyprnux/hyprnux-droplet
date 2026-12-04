---
title: IPU6 camera droplet
description: "The camera-ipu6 hardware droplet: the part every built-in camera on an Intel IPU6 shares, what it installs, and how the two picture routes build on it."
audience: contributor
---

# IPU6 camera droplet

The base droplet of the built-in camera on an Intel IPU6. It asks for one
package, `hyprnux-camera-tuning`: the rule that hides the raw IPU6 video
nodes, the camera through PipeWire in Firefox, Zen and Chromium, and the
camera I2C rule. Every IPU6 machine needs these, whatever draws the
picture. The same package carries the libcamera route's tuning, software
ISP settings, EGL drop-in and libcamera rules, which do nothing where
libcamera is not installed. No patch, no `files:` entry, no kernel check,
no script. Users read the Built-in camera guide.

The picture comes from one of two routes, each in its own droplet:

| Machine | Route | Droplet |
|---|---|---|
| OV08X40 behind the CVS bridge on `8086:7d19` | The Hyprnux camera stack in Rust, `hyprnux-camera-stack` | [camera-ov08x40-cvs](../camera-ov08x40-cvs/README.md) |
| Any other IPU6 machine | Our libcamera, `hyprnux-camera`, and `pipewire-libcamera` | [camera-ipu6-libcamera](../camera-ipu6-libcamera/README.md) |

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
| [camera-libcamera](../camera-libcamera/README.md) | The fallback for the other Intel imaging units. It also matches an IPU6 (vendor `8086`, class `0480`), so this droplet lists it in `excludes_when_present`: the resolver drops it because this droplet scores higher (80 against 60). Arch's `libcamera` conflicts with `hyprnux-camera`, and on the Rust stack's machines it would take the IPU6 graph |
| [camera-ipu6-libcamera](../camera-ipu6-libcamera/README.md) | The libcamera route. Same selector as this droplet, `requires: [camera-ipu6]` |
| [camera-ov08x40-cvs](../camera-ov08x40-cvs/README.md) | The Rust stack route and the fixed drivers on one sensor and bridge. It has `requires: [camera-ipu6]` and excludes camera-ipu6-libcamera |
| [camera-hm1092-ir](../camera-hm1092-ir/README.md), [camera-ov02e10-ivsc](../camera-ov02e10-ivsc/README.md) | One sensor each, `requires: [camera-ipu6]` |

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
`camera-ipu6 v2` and `camera-ipu6-libcamera v1` in the plan and
`camera-libcamera - ExcludedByMoreSpecific`. With
`tests/fixtures/sysfs-ipu6-cvs` it prints `camera-ipu6 v2` and
`camera-ov08x40-cvs v7`, and camera-ipu6-libcamera excluded too. The test
`test_shipped_camera_plans_by_machine` plans each case: the OV08X40 with
bridge (stack, no libcamera), another sensor, the OV08X40 without bridge,
another IPU6 ID, no camera, and an imaging unit outside this list.

## Limits

- Only `8086:7d19` was measured. The other IDs get the same packages
  untried.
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

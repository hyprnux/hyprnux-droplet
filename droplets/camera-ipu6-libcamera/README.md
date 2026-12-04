---
title: IPU6 libcamera droplet
description: "The camera-ipu6-libcamera hardware droplet: the libcamera route of the built-in camera on the IPU6 machines that the Rust camera stack does not describe, and why the OV08X40 droplet excludes it."
audience: contributor
---

# IPU6 libcamera droplet

The libcamera route of the built-in camera on an Intel IPU6. It asks for
two packages: `hyprnux-camera`, our libcamera 0.7.2 with the Hyprnux
fixes, and `pipewire-libcamera`, which shows the camera in PipeWire
(`pipewire-libcamera` depends on `libcamera`, which `hyprnux-camera`
provides). No patch, no `files:` entry, no kernel check, no script. Users
read the Built-in camera guide.

It runs on every IPU6 machine that the Rust camera stack does not
describe: the OV02E10 behind the IVSC bridge, the OV08X40 without the CVS
bridge, and the IPU6 IDs other than `8086:7d19`.

## Machines it selects

The same selector as [camera-ipu6](../camera-ipu6/README.md): one
`type: or` of the six PCI IDs `intel_ipu6` binds. It has
`requires: [camera-ipu6]`, so camera-ipu6 is planned with it and applied
first; camera-ipu6 brings the shared settings (`hyprnux-camera-tuning`).

## Where it is left out

[camera-ov08x40-cvs](../camera-ov08x40-cvs/README.md) lists this droplet
in `excludes_when_present`. On the OV08X40 behind the CVS bridge, the Rust
camera stack drives the camera, so the resolver drops this droplet: the
OV08X40 droplet scores 105 (three selectors, one with a device ID, and an
exclusion list), this one 60. The plan lists it as
`ExcludedByMoreSpecific`, and no libcamera is installed. No droplet
requires this one, so the plan stays valid without it.

## Check it

```bash
cd hyprnux-droplet
HYPRNUX_EDITION=community cargo run -p hyprnux-droplet -- plan \
  --droplets-dir droplets --sysroot tests/fixtures/sysfs-ipu6
```

On this fixture (OV08X40 without the CVS bridge) the plan holds
`camera-ipu6-libcamera v1`; with `tests/fixtures/sysfs-ipu6-cvs` it is
excluded. `test_shipped_camera_plans_by_machine` checks the packages each
machine gets: `hyprnux-camera` and `pipewire-libcamera` on the libcamera
machines, neither on the OV08X40 with its bridge.

## Limits

- pacman runs with `--noconfirm`. `hyprnux-camera` conflicts with Arch's
  `libcamera`, `libcamera-ipa`, `libcamera-tools` and
  `gst-plugin-libcamera`; with `--noconfirm` pacman answers no to removing
  them, and the install stops. Remove them first.
- The engine never removes a package it did not add. A machine that had
  this route and gets the Rust stack keeps `hyprnux-camera` and
  `pipewire-libcamera` until they are removed by hand.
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

When the Rust camera stack describes every IPU6 sensor. Or when Arch's
libcamera has our fixes: camera-ipu6 then stops excluding camera-libcamera,
which takes these machines.

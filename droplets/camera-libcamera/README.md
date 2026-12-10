---
title: libcamera fallback droplet
description: "The camera-libcamera hardware droplet: the stock libcamera for built-in cameras on Intel imaging units that camera-ipu6 does not take."
audience: contributor
---

# libcamera fallback droplet

The fallback for the built-in cameras behind an Intel imaging unit that
[camera-ipu6](../camera-ipu6/README.md) does not select. It asks for the
stock Arch packages `libcamera` and `pipewire-libcamera`; pacman adds
`libcamera-ipa`, a dependency of `libcamera` (`pacman -Si`, extra,
libcamera 0.7.2-4). No patch, no `files:` entry, no kernel check, no
script.

## Machines it selects

| Selector | Why |
|---|---|
| PCI vendor `8086`, class `0480` | The class of the Intel imaging units (multimedia, other). Measured on the IPU6 `8086:7d19`: class `0x048000` |

The class is matched as a prefix: `0480` takes `048000`. Another Intel
device of class `0480` would match too (deduced: none seen on the two
machines measured).

## How it fits with the other camera droplets

- On an IPU6 of camera-ipu6's list this droplet matches too, and
  camera-ipu6 excludes it (`excludes_when_present`, score 80 against 60):
  the plan lists it as `ExcludedByMoreSpecific`. There, the Rust camera
  stack of [camera-ipu6-stack](../camera-ipu6-stack/README.md) drives the
  camera, and `pipewire-libcamera` beside it would show two PipeWire nodes
  for one sensor. So Arch's libcamera is planned on no IPU6, and an IPU6
  whose sensor the stack refuses has no libcamera route either.
- On any other Intel imaging unit it is the only camera droplet planned.
- A machine without such a unit plans no camera droplet.
- A USB webcam (UVC) is not seen (no USB selector) and needs nothing.

## Check it

The test `test_shipped_camera_plans_by_machine` plans it on an imaging
unit outside camera-ipu6's list, and excludes it on an IPU6.

## Limits

- Nothing checks that libcamera supports the unit; the plan only says
  the unit is there.
- A new `version` of this file reaches a machine where it is applied: the
  next `hyprnux-droplet install` or `upgrade` brings the droplet to the
  shipped version, and so does the first-boot service while its marker is
  not written. A machine whose `firstboot-done` marker is already written
  does not get it by itself: `sudo hyprnux-droplet upgrade` (or
  `install`). See
  [Upgrade, downgrade, repair](../../README.md#upgrade-downgrade-repair).

## When to drop it

When no built-in camera outside camera-ipu6 needs libcamera, or when a
Hyprnux stack covers them all.

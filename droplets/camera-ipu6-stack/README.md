---
title: IPU6 camera stack droplet
description: "The camera-ipu6-stack hardware droplet: the Hyprnux camera stack and its virtual camera on every Intel IPU6, what the stack refuses, why libcamera is not offered there, and where the sensor droplets take its place."
audience: contributor
---

# IPU6 camera stack droplet

The picture route of the built-in colour camera on an Intel IPU6: the
Hyprnux camera stack in Rust. It asks for two packages:

- `hyprnux-camera-stack`, a daemon that reads the sensor and processes the
  picture on the Intel graphics, and a relay per user that shows it in
  PipeWire as **Hyprnux Camera**;
- `hyprnux-camera-relay`, a virtual camera, also named **Hyprnux Camera**,
  for the apps that read `/dev/video*` themselves (Discord, guvcview). It
  enables its own units: the droplet runs nothing, and the one user gesture
  is a restart of the computer, which makes the device at boot.

It asks for none of `hyprnux-camera`, `libcamera`, `pipewire-libcamera`, a
DKMS package or `linux-headers`. No patch, no `files:` entry, no kernel
check, no script. Users read the Built-in camera guide.

## Machines it selects

One selector of `type: or`: any one of these PCI devices matches. They are
the six IDs of [camera-ipu6](../camera-ipu6/README.md), so this droplet
matches wherever camera-ipu6 does.

| PCI ID | Measured |
|---|---|
| `8086:7d19` | Yes |
| `8086:a75d`, `8086:462e`, `8086:465d`, `8086:4e19`, `8086:9a19` | No: IDs the kernel driver `intel_ipu6` binds (`modinfo -F alias intel_ipu6`, kernel 7.3.4) |

No ACPI selector: the stack finds the colour sensor itself in the media
graph, so no list of sensors is kept here.

## What the stack serves and what it refuses

The stack serves every colour Bayer sensor of 8, 10 or 12 bits on an IPU6.
A 12-bit sensor is served through 16-bit containers when packed lines are
refused. It refuses, by itself:

- an infrared or a mono sensor (the infrared camera of
  [camera-hm1092-ir](../camera-hm1092-ir/README.md) is never the colour
  camera);
- as it behaves today, a sensor it does not know behind the CVS bridge. A
  later release of the stack will change that.

When the stack cannot serve a sensor it writes that in its journal and the
Camera page says so; no false image is published.

The droplet cannot tell these cases apart: the engine reads no bit depth
and no sensor kind, and its selectors have no negation for an ACPI node. So
the refusal is the stack's own, and the droplet's packages are installed on
such a machine all the same.

One sensor is never left to the stack alone: the OV08X40 behind the CVS
bridge. On the kernel's own drivers it records with the privacy light off,
and the stack does not refuse that sensor. camera-ov08x40-cvs, which
installs the patched drivers and lists this droplet in
`excludes_when_present`, therefore takes every IPU6 ID, not only the
measured one: on any of the six IDs the stack is never planned alone on
that sensor and that bridge.

Measured: the OV08X40 behind the CVS bridge on `8086:7d19`. The OV02E10
behind the IVSC bridge was tried on one machine, with no figure measured
([camera-ov02e10-ivsc](../camera-ov02e10-ivsc/README.md)). Every other
sensor and every other IPU6 ID is untried here.

## Why libcamera is not offered on an IPU6

`pipewire-libcamera` beside the stack would show two PipeWire nodes for one
sensor. So the libcamera route is not offered on an IPU6: this droplet
installs neither `libcamera` nor `pipewire-libcamera`, and camera-ipu6
lists camera-libcamera in `excludes_when_present` (80 against 60), so
Arch's libcamera is planned on no IPU6.

## Where a sensor droplet takes its place

| Droplet | Why it takes the place |
|---|---|
| [camera-ov08x40-cvs](../camera-ov08x40-cvs/README.md) | The OV08X40 behind the CVS bridge needs the patched drivers of `hyprnux-camera-dkms`: on the kernel's own drivers it records with the light off. It installs this droplet's two packages and the drivers, and lists this droplet in `excludes_when_present` |
| [camera-ov02e10-ivsc](../camera-ov02e10-ivsc/README.md) | The OV02E10 behind the IVSC bridge, tried on one machine. It installs the same two packages, so it adds nothing to this droplet; it stays for the record of that trial until a later change retires it |

camera-ov08x40-cvs scores 100 (three selectors, one of them an `or` of the
six IPU6 IDs that earns no device-ID bonus, and an exclusion list);
camera-ov02e10-ivsc scores 105 (three selectors, one with a device ID, and
an exclusion list). This droplet scores 60 (50 and one selector), so the
resolver drops it with `ExcludedByMoreSpecific` on their machines.

The exclusion of camera-ov08x40-cvs holds when that droplet cannot apply
itself. Its DKMS check (`kernel.dkms_built`) runs once its packages are
installed, never in the plan, so a machine with no 7.3 kernel keeps it in
the resolution: it excludes this droplet, then stops before pacman (exit
20). The machine then has no picture route, not the stack on the kernel's
own drivers with the light off. Never give camera-ov08x40-cvs a plan-time
kernel check (`conditions.kernel`, `kernel.modules_in_tree`,
`packages.absent`): it would be set aside before the exclusion, and this
droplet would be planned alone. The test
`test_the_excluder_of_the_stack_is_never_held_back_in_the_plan` keeps that.

## How it fits with the other camera droplets

| Droplet | Link |
|---|---|
| [camera-ipu6](../camera-ipu6/README.md) | The shared settings. This droplet has `requires: [camera-ipu6]`, so camera-ipu6 is planned with it and applied first. camera-ipu6 is never excluded |
| [camera-libcamera](../camera-libcamera/README.md) | The fallback for the other Intel imaging units. Excluded on every IPU6 by camera-ipu6 |
| [camera-hm1092-ir](../camera-hm1092-ir/README.md) | The infrared sensor driver. It does not change this droplet |

## Check it

Three tests of the command-line crate read the shipped droplets.
`test_shipped_camera_droplet_needs_the_cvs_node` plans the fixtures
`sysfs-ipu6` (the OV08X40 without the CVS bridge) and `sysfs-ipu6-cvs`:
this droplet is planned on the first and excluded on the second.
`test_shipped_camera_plans_by_machine` plans each machine: the OV08X40
with its bridge, the OV02E10 behind the IVSC bridge, the OV08X40 without
bridge, another IPU6 ID, an old kernel, no camera, and an imaging unit
outside this list. It checks the packages each one gets.
`test_the_excluder_of_the_stack_is_never_held_back_in_the_plan` keeps
camera-ov08x40-cvs in the plan on a machine with no 7.3 kernel, so that it
still excludes this droplet.

Two tests of the core crate read them too. One pins the scores (60 here,
100 and 105 for the sensor droplets). The other,
`test_the_cvs_sensor_on_any_ipu6_id_never_gets_the_stack_alone`, plans the
OV08X40 behind the CVS bridge on each of the six IPU6 IDs, built in memory:
camera-ov08x40-cvs is planned and this droplet is excluded every time.

## Limits

- Only `8086:7d19` was measured. The other IDs get the same packages
  untried.
- On an IPU6 whose sensor the stack refuses, the machine has the shared
  settings of camera-ipu6 and no picture route: libcamera is not offered
  there (see above).
- `hyprnux-camera-relay` builds its virtual camera with DKMS and this
  droplet asks for no kernel headers. A machine without them has no virtual
  camera; the camera is still shown in PipeWire.
- A machine that has the earlier libcamera route applied
  (camera-ipu6-libcamera, which no longer ships) keeps its record, shown in
  Settings as a droplet nothing ships any more, and keeps the packages that
  route installed: the engine never removes a package it did not add. For a
  sensor the stack does not measure, such a machine may show two camera
  nodes until that record is removed in Settings.
- A new `version` of this file reaches a machine where it is applied at
  its next install or upgrade run, and at first boot while the first-boot
  marker is not written. A machine whose marker is already written does not
  get it by itself. See
  [Upgrade, downgrade, repair](../../README.md#upgrade-downgrade-repair).

## When to drop it

Date: none, the droplet goes on a condition. When the Hyprnux camera stack
is retired and Arch's libcamera serves the IPU6 sensors, camera-ipu6 stops
excluding camera-libcamera, which takes these machines, and this droplet
goes. A machine where it is applied keeps its record until it is removed.

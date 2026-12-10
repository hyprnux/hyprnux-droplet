---
title: OV02E10 camera droplet
description: "The camera-ov02e10-ivsc hardware droplet: the hardware it selects, what it installs, what the trial on one machine showed and what is not measured, and the two possible next steps."
audience: contributor
---

# OV02E10 camera droplet

State: **tried on one machine.** The stack and its relay were tried on a
tester's machine with this sensor behind the IVSC bridge on 2026-12-04:
the camera works and the apps receive the picture. The maintainer then
tuned the image settings of the sensor by eye on that machine. It is one
machine only, and no figure (noise, colour) has been measured. Written
from the record of the second machine (2026-11-17 13:26:33).

The hardware droplet of the built-in OV02E10 camera behind the Intel IVSC
bridge on an IPU6. It asks for two packages:

- `hyprnux-camera-stack`, the Hyprnux camera stack in Rust, whose data
  describes this sensor (`data/sensors/ov02e10.yaml`);
- `hyprnux-camera-relay`, the virtual camera that gives Discord and the
  apps that read `/dev/video*` a device; it enables its own units, and the
  droplet runs nothing.

The droplet takes the place of
[camera-ipu6-stack](../camera-ipu6-stack/README.md), which matches every
IPU6 and installs the same two packages: it lists that droplet in
`excludes_when_present`, so the resolver drops it on these machines (105
against 60). No droplet requires camera-ipu6-stack, so the plan stays valid
without it. The packages being the same, this droplet adds nothing to
camera-ipu6-stack; it stays for the record of the trial below until a later
change retires it. It is the same arrangement as
[camera-ov08x40-cvs](../camera-ov08x40-cvs/README.md).

No DKMS package is needed: the sensor driver `ov02e10` is in Linux 7.3.4.

The stack was tried on this sensor behind the IVSC bridge on one machine
only, with no figure measured (see « Proof »). Its sensor file is written
for the sensor straight on an IPU6 CSI2 receiver, and the stack has a
bridge file for the CVS bridge only.

It has `requires: [camera-ipu6]`, so camera-ipu6 is planned with it and
applied first; the shared settings come from there. What `install`,
`disable` and `undo` do is the same as for
[camera-ov08x40-cvs](../camera-ov08x40-cvs/README.md#what-the-engine-does).

## Hardware it selects

All three selectors must match:

| Selector | Part | Why |
|---|---|---|
| PCI `8086:7d19` | The image processing unit | The unit of the second machine |
| ACPI `OVTI02E1` | The colour sensor | `ov02e10` binds `acpi*:OVTI02E1:*` |
| ACPI `INTC10CF` | The IVSC bridge | Tells it from the CVS bridge (`INTC10E0`, [camera-ov08x40-cvs](../camera-ov08x40-cvs/README.md)) |

`INTC10CF` has no `status` file on that machine: a node without one
counts as present.

## Cause

On the second machine the kernel binds `ov02e10` behind the IVSC bridge,
but gives it no `v4l-subdev` node: the IPU6 creates the missing nodes only
when every sensor of its list is bound, and the HM1092 infrared sensor has
no driver there. So the colour camera waits for the infrared driver,
[camera-hm1092-ir](../camera-hm1092-ir/README.md), which matches on the
same machines. This droplet never `requires` it: an IVSC machine without
an HM1092 would lose this droplet.

## Sources

- Record of the second machine, 2026-11-17 13:26:33, and the kernel
  reading of that machine (`ov02e10` asks for its node; only the IPU6
  creates them).
- The sensor file of the stack, `data/sensors/ov02e10.yaml` in
  `hyprnux-camera-stack`, written from the mainline driver `ov02e10.c`.

## Proof

Tried on 2026-12-04, on one tester's machine with this sensor behind the
IVSC bridge: the stack and its relay ran, the camera works and the apps
receive the picture. The maintainer then tuned the image settings of the
sensor by eye on that machine. No figure (noise, colour) was measured, and
no other machine was tried. Deduced: the plan on a fake sysroot with the
second machine's PCI and ACPI IDs gives camera-ipu6, camera-hm1092-ir,
camera-ov02e10-ivsc and face-ipu6-hm1092, with `hyprnux-camera-stack` and
`hyprnux-camera-relay` and without `hyprnux-camera` or
`pipewire-libcamera` (`test_shipped_camera_plans_by_machine`).

## Next steps

The camera worked in the trial of 2026-12-04. On a machine where it does
not, once the infrared driver is installed and the machine rebooted, the
report of that machine decides:

1. **IVSC bridge patch.** If `ov02e10` still has no node with `hm1092`
   bound: a small patch of `ivsc-csi` (register the sub-device nodes in
   its `bound` callback), as a folder of `hyprnux-camera-dkms`; this
   droplet then installs that package.
2. **Negative HBLANK of `ov02e10`.** If the node is there but the stack
   refuses the sensor or the frames are wrong: the `ov02e10` driver
   reports a negative horizontal blanking; fix it the same way, as a DKMS
   driver of `hyprnux-camera-dkms`.

## When to drop it

Date: none, the droplet goes on a condition. camera-ipu6-stack already
installs the same two packages on this machine, so this droplet goes when a
later change retires it, unless this sensor comes to need more than the
stack (the two next steps above would add a DKMS driver here). A machine
where it is applied keeps its record until `disable`.

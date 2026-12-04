---
title: OV02E10 camera droplet
description: "The camera-ov02e10-ivsc hardware droplet: the hardware it selects, why it installs nothing yet, what is not measured, and the two possible next steps."
audience: contributor
---

# OV02E10 camera droplet

State: **not measured.** Written from the record of the second machine
(2026-11-17 13:26:33); it waits for that machine's report after the
infrared driver is installed there.

The hardware droplet of the built-in OV02E10 camera behind the Intel IVSC
bridge on an IPU6. It installs nothing today:

- the sensor driver `ov02e10` is in Linux 7.3.4;
- the picture comes from the libcamera route,
  [camera-ipu6-libcamera](../camera-ipu6-libcamera/README.md)
  (`hyprnux-camera` and `pipewire-libcamera`), which matches on the same
  machines: the Rust camera stack does not describe this sensor.

Its libcamera tuning file shipped in `hyprnux-camera-tuning` from
20261117.5 to 20261119.2. The libcamera-free tuning of 20261120.1 has
none, so libcamera runs this sensor with its default tuning (not
measured).

It has `requires: [camera-ipu6]`, so camera-ipu6 is planned with it and
applied first. Applied, it is recorded in the state with nothing added, so
`status` names the machine, and a later fix (below) lands in this droplet.
The engine accepts a droplet with no package, patch or file: `install`
records it and runs no pacman.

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

- Record of the second machine, 2026-11-17 13:26:33, and the
  kernel reading (`ov02e10` asks for its node; only the IPU6 creates them).

## Proof

None measured. Deduced: the plan on a fake sysroot with the second
machine's PCI and ACPI IDs gives camera-ipu6, camera-hm1092-ir,
camera-ipu6-libcamera and camera-ov02e10-ivsc, with `hyprnux-camera` and
`pipewire-libcamera` and without `hyprnux-camera-stack`
(`test_shipped_camera_plans_by_machine`).

## Next steps

After the infrared driver is installed and the machine rebooted, the
report decides:

1. **IVSC bridge patch.** If `ov02e10` still has no node with `hm1092`
   bound: a small patch of `ivsc-csi` (register the sub-device nodes in
   its `bound` callback), as a folder of `hyprnux-camera-dkms`; this
   droplet then installs that package.
2. **Negative HBLANK of `ov02e10`.** If the node is there but libcamera
   refuses the sensor or the frames are wrong: the `ov02e10` driver
   reports a negative horizontal blanking; fix it the same way, as a DKMS
   driver of `hyprnux-camera-dkms`.

## When to drop it

Date: none, the droplet goes on a condition. When neither fix is needed,
this droplet holds nothing: drop it then. If the Rust camera stack comes
to describe this sensor, the stack's droplet takes this machine instead. A machine where it is applied keeps its
record until `disable`.

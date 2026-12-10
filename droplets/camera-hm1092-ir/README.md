---
title: Infrared camera droplet
description: "The camera-hm1092-ir hardware droplet: the hardware it selects, its kernel condition, cause, sources, proof, and when to drop it."
audience: contributor
---

# Infrared camera droplet

The hardware droplet of the built-in HM1092 infrared camera on an Intel
IPU6. On the hardware below it asks for one package,
`hyprnux-camera-ir-dkms`, the sensor driver rebuilt by DKMS. Face
authentication reads this stream, and is no longer installed by hand:
the droplet [face-ipu6-hm1092](../face-ipu6-hm1092/README.md) selects
the same hardware, requires this one, and installs `hyprnux-gaze` and
`hyprnux-gaze-profile-ipu6-hm1092`, gazed left disabled. It is a droplet
of its own so that this driver never waits for `hyprnux-gaze` to be
installable, and so that face authentication can be turned off while
this driver stays. The shared camera settings come from
[camera-ipu6](../camera-ipu6/README.md): this droplet has
`requires: [camera-ipu6]`, so the resolver refuses a plan without
camera-ipu6 and applies camera-ipu6 first. The color camera's picture
route ([camera-ipu6-stack](../camera-ipu6-stack/README.md), or
[camera-ov02e10-ivsc](../camera-ov02e10-ivsc/README.md) or
[camera-ov08x40-cvs](../camera-ov08x40-cvs/README.md) in its place) does
not change this droplet: the stack never takes the infrared sensor for the
color camera. It has no patch, no `files:`
entry and no script. What `install`, `disable` and `undo` do is the same
as for [camera-ov08x40-cvs](../camera-ov08x40-cvs/README.md#what-the-engine-does).

## Hardware it selects

Both selectors must match:

| Selector | Part | Why |
|---|---|---|
| PCI, any one of `8086:7d19`, `8086:a75d`, `8086:462e`, `8086:465d`, `8086:4e19`, `8086:9a19` (`or`) | The image processing unit | The six IDs of [camera-ipu6](../camera-ipu6/README.md), so every IPU6 that has the sensor matches; only `8086:7d19` is the unit the driver was measured with |
| ACPI `HIMX1092` | The infrared sensor | `hm1092` binds `acpi*:HIMX1092:*` |

## Kernel condition

`conditions.kernel.min: "7.3"`: the droplet is excluded when no bootable
kernel is at least 7.3. The schema has no upper bound. The package keeps
it: its `dkms.conf` sets `BUILD_EXCLUSIVE_KERNEL="^7\.3\."`, so on another
series DKMS builds nothing and the infrared camera stays absent (see
« Kernel series » in
hyprnux-camera-ir-dkms).

`kernel.dkms_built`: once `hyprnux-camera-ir-dkms` is installed,
the engine checks that every bootable 7.3 kernel has `hm1092` outside the
kernel tree in its `modules.dep`, where DKMS installs it.

- No bootable kernel of series 7.3 (7.4 only, for instance, which passes
  `min`): the engine stops before pacman, installs and removes nothing, and
  `install --only camera-hm1092-ir` exits 20, « not applicable ». The
  first-boot service counts no attempt, does not try again, and skips
  face-ipu6-hm1092, which requires this droplet. There is nothing to
  degrade to: without this driver the infrared camera does not exist.
- A 7.3 kernel without its headers, or a module DKMS did not build: the
  droplet fails after its packages with a message that names the module
  and the kernel, its package is removed, and it is not applied (exit 1,
  tried again at the next boot, three attempts at most).

## Cause

Linux 7.3.4 has no HM1092 driver: without it the infrared sensor is not
in the media graph, so no infrared stream and no face authentication.

On the machines with the OV02E10 colour sensor behind the IVSC bridge
([camera-ov02e10-ivsc](../camera-ov02e10-ivsc/README.md)), the colour
sensor also waits for this driver: the IPU6 creates the missing
`v4l-subdev` nodes only when the HM1092 sensor binds, so the colour node
comes with it.

## Sources

- The driver, its Hyprnux changes and their sources: « Sources » in
  `hyprnux-camera-ir-dkms`.
- The second machine: record of 2026-11-17 13:26:33 and the kernel
  reading (node `i2c-HIMX1092:00` present, no driver bound).

## Proof

- Development machine, measured: `hm1092` built for 7.3.4-arch1-2, 1500
  frames with 0 gap, face unlock reads with it (« Proof » in
  `hyprnux-camera-ir-dkms`).
- Second machine, deduced: same ACPI node `HIMX1092`, same kernel series;
  not tried there yet.
- Plans on fake sysroots: `test_shipped_camera_plans_by_machine` plans
  camera-ipu6, camera-hm1092-ir, the colour droplet and
  face-ipu6-hm1092 on both machines, and leaves this droplet and
  face-ipu6-hm1092 out with a 6.x kernel only.

## When to drop it

Date: none, the droplet goes on a condition. When Linux has its own HM1092
driver that streams upright and reaches the IPU6 capture node, the
package goes (« When to remove it » in its README), and this droplet with
it. A machine where it is applied keeps its record until `disable`.

---
title: Face droplet
description: "The face-ipu6-hm1092 hardware droplet: what it installs, why gazed stays disabled, how a user turns face authentication on and off, proof, and when to drop it."
audience: contributor
---

# Face droplet

The hardware droplet of face authentication with the built-in HM1092
infrared camera on an Intel IPU6. On the hardware below it asks for two
packages:

- `hyprnux-gaze`, face authentication (Gaze): the daemon `gazed`, the
  command `gaze` and the PAM module `pam_gaze.so`
  (`hyprnux-gaze`);
- `hyprnux-gaze-profile-ipu6-hm1092`, the drop-in
  `/etc/gaze/config.d/50-ipu6-hm1092.toml` that points gazed at this
  infrared camera and its emitter.

The infrared driver comes from
[camera-hm1092-ir](../camera-hm1092-ir/README.md): this droplet has
`requires: [camera-hm1092-ir]`, so the resolver refuses a plan without it
and applies camera-hm1092-ir first. It has no patch, no `files:` entry and
no script: it never enables a unit. What `install`, `disable` and `undo`
do is the same as for
[camera-ov08x40-cvs](../camera-ov08x40-cvs/README.md#what-the-engine-does).

## Why a droplet of its own

The infrared driver must not depend on `hyprnux-gaze` being installable:
that package bounds `opencv` to the minor version it was built against,
so an Arch update can block it for a while. A user can turn face
authentication off without losing the driver. And the driver is kernel
code, while this is a biometric stack with a PAM module.

## Hardware it selects

The same selectors as camera-hm1092-ir. Both must match:

| Selector | Part | Why |
|---|---|---|
| PCI, any one of `8086:7d19`, `8086:a75d`, `8086:462e`, `8086:465d`, `8086:4e19`, `8086:9a19` (`or`) | The image processing unit | The six IDs of [camera-ipu6](../camera-ipu6/README.md); only `8086:7d19` is the unit the driver and the profile were measured with |
| ACPI `HIMX1092` | The infrared sensor | `hm1092` binds `acpi*:HIMX1092:*` |

## Kernel condition

`conditions.kernel.min: "7.3"`, the same as camera-hm1092-ir. On an older
kernel both droplets are left out together. Without it, this droplet would
match alone, and its `requires` would make the resolver refuse the whole
plan.

On a newer kernel with no 7.3 kernel installed, camera-hm1092-ir exits 20
(« not applicable ») and this droplet, which requires it, is
skipped.

## gazed stays disabled

Installing the droplet does not turn face authentication on. The package
ships `/usr/lib/systemd/system-preset/80-hyprnux-gaze.preset`, which reads
`disable gazed.service`, and this droplet runs nothing. Face
authentication stays the user's choice.

## Turning it on

1. An administrator starts gazed: `sudo systemctl enable --now
   gazed.service`. The profile already sets the infrared camera
   (`cameras.ir`), so `/etc/gaze/config.toml` needs no edit.
2. The user enrols a face on the « Face » page of Settings (System,
   Security section), with « Add a face », or runs
   `gaze add-face default` as themselves. polkit asks for that user's own
   password.
3. The user turns on « Unlock the screen » on the same page. It is off
   by default, and greyed until a face is enrolled
   (the Face settings page of `hyprnux-settings`).

## Turning it off

As root:

```bash
sudo hyprnux-droplet disable face-ipu6-hm1092
```

This removes the packages this droplet's install added, and only those:
packages that were already installed stay, and the infrared driver of
camera-hm1092-ir stays. To keep the packages but stop face
authentication, run `sudo systemctl disable --now gazed.service` instead.

## Proof

- Development machine, measured on 2026-12-02: `hyprnux-droplet validate
  --droplets-dir droplets` prints « All droplets are valid »;
  `hyprnux-droplet install --dry-run --droplets-dir droplets` plans this
  droplet alone after camera-ipu6, camera-hm1092-ir and
  camera-ov08x40-cvs, already applied there, with its two packages
  already installed and its checks passed on a 7.3 kernel. The real
  `install` of this droplet has not been run.
- Development machine, measured: face unlock reads the infrared stream
  (« Proof » in [camera-hm1092-ir](../camera-hm1092-ir/README.md)).
- Second machine, deduced: same ACPI node `HIMX1092`, same kernel series;
  not tried there yet.
- Plans on fake sysroots: `test_shipped_camera_plans_by_machine` plans
  this droplet after camera-hm1092-ir on both machines, and leaves both
  out with a 6.x kernel only.

## When to drop it

Date: none, the droplet goes on a condition. When Gaze reads this camera
with its own defaults, the profile goes, and this droplet then asks for
`hyprnux-gaze` alone. When Hyprnux stops shipping face authentication,
this droplet goes. A machine where it is applied keeps its record until
`disable`.

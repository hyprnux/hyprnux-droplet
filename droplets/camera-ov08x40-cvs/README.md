---
title: Camera droplet
description: "The camera-ov08x40-cvs hardware droplet: the hardware it selects, what install and disable do, how to test it without the camera, and when to drop it."
audience: contributor
---

# Camera droplet

The hardware droplet of the built-in camera that sits behind a vision
bridge chip. On the hardware below it asks for three packages:

- `hyprnux-camera-dkms`, the fixed sensor and bridge drivers;
- `hyprnux-camera-stack`, the Hyprnux camera stack in Rust: a daemon that
  reads the sensor and processes the picture on the Intel graphics, and a
  relay per user that shows it in PipeWire as **Hyprnux Camera**. Its data
  describes this sensor, this bridge and the IPU6 `8086:7d19` only;
- `hyprnux-camera-relay` (since version 6), a virtual camera, also named
  **Hyprnux Camera**, for the apps that read `/dev/video*` themselves
  (Discord, guvcview). It enables its own units: the droplet runs nothing,
  and the one user gesture is a restart of the computer, which makes the
  device at boot (the first-boot service asks for it, as it does for DKMS).

This droplet takes the place of
[camera-ipu6-stack](../camera-ipu6-stack/README.md), which matches every
IPU6 and installs the same stack and relay. It lists that droplet in
`excludes_when_present`: the resolver drops it because this droplet scores
higher (100 against 60), so the stack is never planned here without the
fixed drivers. No droplet requires camera-ipu6-stack, so the plan stays
valid without it.

That exclusion holds even when this droplet cannot apply. It has no
plan-time check: its `kernel.dkms_built` check runs once its packages are
installed, never in the plan. On a machine with no 7.3 kernel it therefore
stays in the resolution and keeps camera-ipu6-stack out, then stops before
pacman (exit 20, see « Limits »): the machine has no picture route, rather
than the stack on the kernel's own drivers with the light off. A droplet
that the plan holds back (`conditions.kernel`, `kernel.modules_in_tree`,
`packages.absent`) excludes nothing, so never add such a check here: the
test `test_the_excluder_of_the_stack_is_never_held_back_in_the_plan` fails
if one is added.

The shared settings (`hyprnux-camera-tuning`, which the stack also depends
on) come from [camera-ipu6](../camera-ipu6/README.md): this droplet has
`requires: [camera-ipu6]`, so the resolver refuses a plan without
camera-ipu6 and applies camera-ipu6 first. camera-ipu6 always matches
here, since this droplet takes the same six PCI IDs. It has no patch, no `files:` entry,
no plan-time kernel check and no script; once its packages are installed,
the engine checks that DKMS built `ov08x40` and `intel_cvs`
(`kernel.dkms_built`). Users read
the Built-in camera guide.

## Hardware it selects

All three selectors must match (the resolver takes `all`):

| Selector | Part | Why |
|---|---|---|
| PCI `or` of `8086:7d19`, `8086:a75d`, `8086:462e`, `8086:465d`, `8086:4e19`, `8086:9a19` | The image processing unit | The six IDs of [camera-ipu6](../camera-ipu6/README.md); the fixed drivers were measured with `8086:7d19` only |
| ACPI `OVTI08F4` | The camera sensor | The sensor driver `ov08x40` binds `acpi*:OVTI08F4:*` |
| ACPI `INTC10E0` | The vision bridge chip (USB `06cb:0701`) | The bridge driver `intel_cvs` binds `acpi*:INTC10E0:*` |

The PCI selector covers every IPU6, not only the measured one, for a
privacy reason. On the kernel's own drivers the OV08X40 behind the CVS
bridge records with the privacy light off, and the camera stack does not
refuse that sensor. If this droplet took `8086:7d19` only, an OV08X40
behind the CVS bridge on one of the five other IDs would get
camera-ipu6-stack alone: the stack must never be planned alone on that
sensor and that bridge. An `or` earns no device-ID bonus, so the score is
50 + 3 * 10 + 20 = 100, still above the 60 of camera-ipu6-stack.

The bridge's USB ID and the match strings of the two drivers are those
written in the comment of `droplet.yaml` and in « On which machines » of
hyprnux-camera-dkms.

The engine has no USB selector, so the bridge is matched by its ACPI node.
`OVTI08F4` alone would also take machines with the same sensor and no
bridge, where the sensor patch would drop a picture mode that works. An
ACPI node matches when its `status` has the present bit set, or when it
has no `status` file; a status of 0 never matches. The droplet has no
`conditions.edition`: it applies in every edition.

## What the engine does

`hyprnux-droplet install`, as root:

1. takes the run lock on the staging folder
   `/etc/hyprnux/droplets/staging` (created if missing; anything but a
   folder owned by root in mode exactly `0700` is refused, a link too; a
   second run that writes is refused at once), then finishes a run a power
   cut left, if its journal is there;
2. reads the edition from `/usr/lib/hyprnux/os-release` (`VARIANT_ID`), the
   hardware from `/sys`, the kernels and the pacman database;
3. reads droplets from `/usr/share/hyprnux/droplets` only, every folder
   owned by root and not writable by group or others, no link followed. A
   droplet from a git repository is listed, never installed;
4. builds the same plan as `install --dry-run` (camera-ipu6, then this
   droplet), then, if the pacman database cannot be read, refuses the
   whole install as soon as one planned droplet asks for packages (this
   one does): the install itself writes nothing, but the resume of step 1
   has already run and may have written;
5. after camera-ipu6, runs `/usr/bin/pacman -S --needed --noconfirm --
   hyprnux-camera-dkms hyprnux-camera-stack hyprnux-camera-relay`, with an
   environment cleared but for `PATH=/usr/bin` and `LC_ALL=C` (without
   `hyprnux-camera-dkms` when no 7.3 kernel is installed);
6. compares the pacman database before and after: a name absent before and
   present after is recorded as added; a name already installed is
   recorded as listed. If the database cannot be read after a success,
   every name is recorded as listed, none as added. If pacman fails, or a
   signal comes while it runs, the names it added are removed and the
   droplet is rolled back; if that removal fails, they stay, recorded as
   added, and the droplet is `partial`.

A droplet already in the state at the shipped `version` is skipped. At
another `version` it is upgraded or downgraded to the shipped one, and a
`partial` one is repaired: see
[Upgrade, downgrade, repair](../../README.md#upgrade-downgrade-repair).

`hyprnux-droplet disable camera-ov08x40-cvs`, as root, removes with
`pacman -R --noconfirm --` the packages this droplet's install added, except
one that another applied droplet added or lists. A listed package is never
removed. `hyprnux-droplet undo` disables every droplet of the last
`install` that is still applied, last applied first; an install that
ended with a droplet rolled back counts too. It refuses when the last run
was a disable or the resume of a cut run, and finds nothing to undo after
an undo.

DKMS then puts the kernel's own drivers back, and the Rust stack goes if
this droplet's install added it. The shared settings stay: they belong to
camera-ipu6. The machine then has no picture route: the next `install`
plans this droplet again, never camera-ipu6-stack.

## Files

| File | What it is |
|---|---|
| `/usr/share/hyprnux/droplets/camera-ov08x40-cvs/droplet.yaml` | This droplet, installed by the `hyprnux-droplet` package |
| `/etc/hyprnux/droplets/state.yaml` | Applied droplets, packages added and listed, the last 10 runs; `0644`, root, written by rename |
| `/etc/hyprnux/droplets/journal.yaml` | The steps of the run in progress (`0600`); deleted when the run ends |

## Check it

These read only and need no root:

```bash
hyprnux-droplet list --matching
hyprnux-droplet plan
hyprnux-droplet install --dry-run
hyprnux-droplet status
```

On an installed system, `install --dry-run` prints `camera-ipu6 v2
[system]` then `camera-ov08x40-cvs v7 [system]`, each followed by
`packages to add:` or `already installed:`, and lists
`camera-ipu6-stack` among the excluded droplets. `status` prints the
droplet under « Applied Droplets », then `Patches: 0, Packages: 3 (N added
by install)`.

Apply, remove, revert:

```bash
sudo hyprnux-droplet install
sudo hyprnux-droplet disable camera-ov08x40-cvs
sudo hyprnux-droplet --dry-run undo
sudo hyprnux-droplet undo
```

The camera itself: « Check it » in
the Built-in camera guide, and « Check what
runs » in `hyprnux-camera-dkms`.

## Test it without the hardware

The fixture `tests/fixtures/sysfs-ipu6-cvs` holds the three nodes with
generic IDs; `tests/fixtures/sysfs-ipu6` is the same camera without the
bridge node. Five tests read the shipped droplets: every shipped droplet
loads with no issue; this droplet is planned on the first fixture, and on
the second camera-ipu6-stack takes its place;
`test_shipped_camera_plans_by_machine` plans camera-ipu6 with this droplet
on the OV08X40 with its bridge (the stack and the fixed drivers, no
libcamera of any kind), camera-ipu6 with camera-ipu6-stack on another
sensor or another IPU6, and nothing without a camera; and
`test_the_excluder_of_the_stack_is_never_held_back_in_the_plan` plans this
droplet on a machine with a 7.4 kernel only, where it stays planned and
keeps camera-ipu6-stack out; and
`test_the_cvs_sensor_on_any_ipu6_id_never_gets_the_stack_alone` plans, on
a machine built in memory, the OV08X40 behind the CVS bridge on each of the
six IPU6 IDs: it gets this droplet, and camera-ipu6-stack is excluded.

```bash
cd hyprnux-droplet
cargo test -p hyprnux-droplet shipped
HYPRNUX_EDITION=community cargo run -p hyprnux-droplet -- plan \
  --droplets-dir droplets --sysroot tests/fixtures/sysfs-ipu6-cvs
```

`--droplets-dir` read alone is a preview: its droplets are planned, and the
real `install` never reads that folder.

## Cause, sources, proof

This droplet holds no cause, source or proof of its own: the READMEs of
the packages hold them:

- the sensor driver and the bridge driver, their patches, sources and
  `srcversion` proof: `hyprnux-camera-dkms`;
- the picture processing, the units and the camera settings: the README
  of `hyprnux-camera-stack`;
- the shared settings: `hyprnux-camera-tuning`.

## Limits

- On a Hyprnux installation the first-boot service applies the droplet
  (`install --only camera-ov08x40-cvs`, once the first-boot assistant is
  done). A machine without that marker applies it with the root command
  `install`. The pacman hook runs `check-compat`, which reports the droplet
  when its DKMS module is not built for a kernel the machine can boot.
- The engine never removes a package it did not add. A machine that had
  the libcamera route keeps `hyprnux-camera` and `pipewire-libcamera`
  until they are removed by hand (« Remove libcamera » in
  the Built-in camera guide). On a new machine they
  never arrive.
- Kernel series: `hyprnux-camera-dkms` builds for 7.3 kernels
  only, and only for a kernel whose headers are installed.
  - No bootable kernel of series 7.3 (another series only): the droplet
    stops before pacman, installs and removes nothing, and
    `install --only camera-ov08x40-cvs` exits 20, « not applicable » (no
    attempt counted, no retry, dependants skipped), like the infrared and
    face droplets. It does not go without `hyprnux-camera-dkms`: on the
    kernel's own drivers the colour camera would work, but with its light
    off, and a camera that records with no light is not acceptable
    (version 7; version 6 did apply the droplet without that
    package, through `kernel.dkms_built.skip_when_uncovered`, a key the
    engine still reads). Once a 7.3 kernel is installed, `install` applies
    the droplet whole.
    A plain `install` goes on after a failed droplet: the ones
    after it are still tried, a droplet that requires a failed one is
    skipped and named, and the exit code is 20 only when every failure is
    a droplet without a 7.3 kernel, 1 otherwise. A droplet is applied
    alone with `install --only <name>`.
  - A 7.3 kernel without its headers, or a module DKMS did not build: the
    install fails on this droplet after its packages, removes the packages
    it added and leaves it not applied; exit 1, tried again at the next
    boot, three attempts at most.
- A new `version` of this file reaches a machine where it is applied (see
  [Upgrade, downgrade, repair](../../README.md#upgrade-downgrade-repair)):
  the next `install` or `upgrade` takes the old version out and lays the
  shipped one down, and so does the first-boot service while its marker is
  not written. A machine whose `firstboot-done` marker is already written
  does not get it by itself: `sudo hyprnux-droplet upgrade` (or
  `install`), then restart the computer. A machine with version 2 to 6
  applied is in that case: version 2 to 5 came before the relay and the
  DKMS check of version 6, and version 6 applied without
  `hyprnux-camera-dkms`, with the light off, when no 7.3 kernel was
  installed. With version 2 or 3 it got `hyprnux-camera-stack` only
  through a package that depends on it, or by hand. With no 7.3 kernel
  installed the move stops before pacman (exit 20) and the old version
  stays as it is. By hand, the same move is
  `sudo hyprnux-droplet disable camera-ov08x40-cvs` (removes the packages
  that install added: the kernel's own drivers come back), then
  `sudo hyprnux-droplet install --only camera-ov08x40-cvs` (installs the
  three packages and checks DKMS), then restart the computer. A machine
  with version 2 applied keeps `hyprnux-camera-tuning` recorded under
  this droplet; camera-ipu6 then lists it as already installed.

## When to drop it

There is no date: the droplet goes on a condition. When
`hyprnux-camera-dkms` has no driver left (see « When to remove each
part » in its README): the stack alone, in camera-ipu6-stack, then serves
this machine, and this droplet goes. A machine where it is applied keeps
its record until `disable`.

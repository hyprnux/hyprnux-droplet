---
title: Fingerprint reader droplet
description: "The fingerprint-reader hardware droplet: installs fprintd on a machine with a fingerprint reader."
audience: contributor
---

# Fingerprint reader droplet

Installs `fprintd`, the service that enrolls and checks fingers, on a machine
that has a fingerprint reader. It lists one package and nothing else: no
patch, no `files:` entry, no kernel check, no script.

The droplet touches **no PAM file**. It only installs the service. Signing in
with a finger is a setting of the `hyprnux-login` package, which already
carries the fingerprint at the login screen and at the lock screen: it is set
per account, it is off by default, and the password is always accepted.
`sudo` and permission requests are not covered.

## Machines it selects

| Selector | Why |
|---|---|
| `type: family`, `family: fingerprint` | True when a USB device of the machine is listed in the fingerprint reader file of the systemd hardware database (`/usr/lib/udev/hwdb.d/60-autosuspend-fingerprint-reader.hwdb`) |

A machine without a listed reader plans nothing. When `fprintd` is already
installed, the plan says `fprintd: already installed` and adds nothing.

## Check it

```bash
hyprnux-droplet plan --verbose
hyprnux-droplet install --dry-run
```

On a machine with a reader, the first lists `fingerprint-reader` and each
package as `already installed` or `to install`; the second shows the
packages an install would add.

## Limits

- A reader that is not in the database of systemd is not seen, and the
  droplet is not planned.
- Being in the database does not guarantee that libfprint can drive the
  reader: the plan only says the reader is there.
- The reader must be a USB device; a reader on another bus is not seen.
- A new `version` of this file reaches a machine where it is applied: the
  next `hyprnux-droplet install` or `upgrade` brings the droplet to the
  shipped version. See
  [Upgrade, downgrade, repair](../../README.md#upgrade-downgrade-repair).

## When to drop it

When fprintd is pulled in by another package of the distribution for every
machine.

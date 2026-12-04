# sysfs-ipu6 fixture

Hand-made system root for `Hardware::detect_from`, the `acpi` selector and
`SystemFacts::read` (kernel and package checks). Generic IDs only; nothing
is copied from a real machine (no ACPI path, no UID, no DMI or CPU file).

| Node | `hid` | `status` |
|------|-------|----------|
| `sys/bus/acpi/devices/OVTI08F4:00` | `OVTI08F4` | `15` (present) |
| `sys/bus/acpi/devices/INTC10B2:00` | `INTC10B2` | no file (no `_STA`) |
| `sys/bus/acpi/devices/INTC10B3:00` | `INTC10B3` | no file (no `_STA`) |
| `sys/bus/acpi/devices/INT3472:00` | `INT3472` | `0` (never matches) |
| `sys/bus/pci/devices/0000:00:0f.0` | PCI `8086:7d19`, class `048000` | |

| Path | Role |
|------|------|
| `usr/lib/modules/7.3.0-1-test/` | the only bootable kernel (`vmlinuz` is an empty file); camera modules under `kernel/` |
| `usr/lib/modules/6.12.0-1-old/` | no `vmlinuz`: not bootable, its DKMS copies must not count |
| `var/lib/pacman/local/` | pacman database with one package, `libcamera` |

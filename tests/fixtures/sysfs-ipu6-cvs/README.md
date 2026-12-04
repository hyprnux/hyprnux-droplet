# sysfs-ipu6-cvs fixture

Hand-made system root for `Hardware::detect_from`: an IPU6 with the
OV08X40 sensor behind the Intel CVS bridge. It is what the shipped
`droplets/camera-ov08x40-cvs` selects. Generic IDs only; nothing is copied
from a real machine (no ACPI path, no UID, no DMI or CPU file).

| Node | `hid` | `status` |
|------|-------|----------|
| `sys/bus/acpi/devices/OVTI08F4:00` | `OVTI08F4` | `15` (present) |
| `sys/bus/acpi/devices/INTC10E0:00` | `INTC10E0` | `15` (present) |
| `sys/bus/pci/devices/0000:00:05.0` | PCI `8086:7d19`, class `048000` | |

No kernel and no pacman database: the camera droplet asks for no system
check. `sysfs-ipu6` is the same camera without the CVS node.

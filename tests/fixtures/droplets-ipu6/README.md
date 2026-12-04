# droplets-ipu6 fixture

A droplet folder as a package would ship it under
`/usr/share/hyprnux/droplets/`, read with `--droplets-dir`.

| Path | Role |
|------|------|
| `intel-ipu6-camera/droplet.yaml` | the only droplet: `pci 8086:7d19` and `acpi OVTI08F4`, matched by the `sysfs-ipu6` fixture |
| `intel-ipu6-camera/files/ov08x40.yaml` | a tuning file shaped like a droplet: must stay ignored |
| `notes.yaml` | any other `.yaml`: must stay ignored |

Generic IDs only; nothing is copied from a real machine.

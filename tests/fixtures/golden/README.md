# golden fixtures

Expected outputs, compared as JSON values (key order does not matter).

| File | Produced by |
|------|-------------|
| `install-dry-run-ipu6.json` | `install --dry-run --json --droplets-dir droplets-ipu6 --sysroot sysfs-ipu6` (`cli/src/cli/dry_run.rs`, T17) |

The state fixtures `state-applied/` and `state-invalid/` hold one
`etc/hyprnux/droplets/state.yaml` each, read under `--sysroot`. Generic
values only.

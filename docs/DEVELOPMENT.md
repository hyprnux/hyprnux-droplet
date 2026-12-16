# Development

How to build, run, test and debug `hyprnux-droplet` from source. The rules a change must keep, the commit conventions and the review criteria are in [CONTRIBUTING.md](../CONTRIBUTING.md); the layout of the workspace is in [WORKSPACE.md](WORKSPACE.md).

## Quick start

```bash
# Clone and build
git clone https://github.com/hyprnux/hyprnux-droplet.git
cd hyprnux-droplet
cargo build --workspace

# Run the CLI in development
cargo run -p hyprnux-droplet -- status

# Run the GUI in development
cargo run -p hyprnux-droplet-gui
```

## Build from source

Prerequisites, on Arch Linux or Hyprnux:

```bash
sudo pacman -S rust cargo git
```

```bash
# Build all binaries (CLI + GUI)
cargo build --release --workspace

# Build only the CLI (smaller, no GUI dependencies)
cargo build --release -p hyprnux-droplet

# Build only the GUI
cargo build --release -p hyprnux-droplet-gui

# Build only the core library
cargo build --release -p hyprnux-droplet-core
```

The binaries are in `target/release/`:

- `hyprnux-droplet` (4.6 MB): the CLI
- `hyprnux-droplet-gui` (16 MB): the GUI

Run them from source or from the build folder:

```bash
# Debug build
cargo run -p hyprnux-droplet -- status

# Release build
cargo run --release -p hyprnux-droplet -- status

# The GUI, from the build folder
./target/release/hyprnux-droplet-gui
```

### Package build

The recipe (`PKGBUILD`) is in the `hyprnux-packages` repository, in the folder `hyprnux-droplet`. It builds from an export of this repository laid in the same folder (`git archive` of a commit, never a clone), which Hyprnux's packaging tooling does.

The recipe creates two packages:

- `hyprnux-droplet`: the CLI, the pacman hook, the default configuration and the directories
- `hyprnux-droplet-gui`: the GUI and its desktop file (optional, depends on `hyprnux-droplet`)

## Tests

```bash
# Run all tests
cargo test --workspace

# Run the tests of one package
cargo test -p hyprnux-droplet-core
cargo test -p hyprnux-droplet

# Run with output
cargo test --workspace -- --nocapture

# Shell tests (first-boot script and unit checks)
tests/firstboot/test-firstboot.sh
tests/units/test-units.sh
```

The golden file of `inventory --json` is rewritten only after a reviewed change of the contract; then read the diff of `tests/golden/inventory-v1.json`:

```bash
HYPRNUX_BLESS_INVENTORY=1 cargo test -p hyprnux-droplet test_inventory_matches_golden_file
```

## Settings pages and their provider

The package ships two pages of the Hyprnux Settings app, under System > Hardware > Droplets: "Detected hardware" and "Compatible". They are data and one small program, and Settings receives no code for them.

| Path | What it is |
|------|------------|
| `settings/settings.d/droplets-detected.json`, `droplets-compatible.json` | The two page manifests |
| `settings/settings.d/locales/en.json`, `fr.json` | Their texts, and one sentence for each shipped droplet (`droplet.about.<name>`) |
| `settings/provider/` | The live provider (`live@1`), a crate of its own with its own `[workspace]`, never a member of the root workspace |
| `settings/settings-helper`, `polkit/org.hyprnux.droplet.apply.policy` | The privileged helper the install, remove and undo buttons run through `pkexec` |

The provider is installed as `/usr/lib/hyprnux-droplet/settings-provider`. Settings starts it as the person, in its sandbox, which grants it read access to one folder, `/run/org.hyprnux.droplet`, and nothing else. It reads `inventory.json` (1 MiB at most) and `operation.json` (64 KiB at most) there, never follows a link, and turns them into the rows of the pages. A file that is missing, too large, a link, of another `schema` or of another shape reads as "the hardware could not be read"; a word the program does not know in a closed list of `docs/SETTINGS-CONTRACT.md` takes the fallback that document gives. It runs nothing and writes nothing: its only action, `copy-report`, hands Settings one line of data to copy. The buttons are declared actions of the page, run by Settings through the helper once the person confirmed.

The pages carry a zero `sha256` for the provider; the recipe fills it from the installed binary. Cargo.lock of `settings/provider/` is generated with the rest of the build, not edited by hand.

```bash
cd settings/provider
cargo test
```

The tests read the pages and the catalogs next to the crate: every cited key is in both languages, every key the pages bind is one the snapshot gives, and every shipped droplet has its sentence.

## Development workflow

```bash
# Check code
cargo check --workspace

# Format code
cargo fmt --all

# Lint
cargo clippy --workspace -- -D warnings

# Watch for changes and rebuild (needs cargo-watch)
cargo watch -x "build --workspace"

# Clean build artifacts
cargo clean
```

### Adding features

- **Core functionality** (hardware detection, droplet logic): `core/src/`, in `core/`, `engine/` and `repo/`
- **CLI commands**: `cli/src/cli/`, in `actions.rs`, `info.rs` or `repo.rs`
- **GUI views**: `gui/src/`, in `app.rs` or a new module under `views/`

A new droplet field, check or exit code is added to the schema, the docs and the tests in the same change.

## Dependencies

Shared dependencies are defined in the workspace root `Cargo.toml` and referenced with `.workspace = true` in the package manifests:

- Core: `serde`, `walkdir`, `regex`, `sha2`, `chrono`
- CLI: `clap`, `colored`, `libc`
- GUI: `iced` (with tokio and advanced features)

## Debugging

```bash
# Run with debug logging
RUST_LOG=debug cargo run -p hyprnux-droplet -- status

# Run with backtrace
RUST_BACKTRACE=1 cargo run -p hyprnux-droplet -- install

# Use rust-gdb
rust-gdb target/debug/hyprnux-droplet
```

## Performance profiling

```bash
# Build with optimizations
cargo build --release --workspace

# Profile with perf (Linux)
perf record target/release/hyprnux-droplet status
perf report
```

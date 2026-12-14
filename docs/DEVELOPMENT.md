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

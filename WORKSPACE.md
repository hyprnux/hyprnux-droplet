# Hyprnux Droplet Workspace Structure

This project has been restructured as a Cargo workspace with separate CLI and GUI binaries sharing a common core library.

## Structure

```
hyprnux-droplet/
├── Cargo.toml          # Workspace root
├── core/               # Shared core library
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── core/       # Hardware detection, droplet types, resolver
│       ├── engine/     # Patcher, files, packages, journal, state (no script runner)
│       ├── error.rs
│       └── repo/       # Repository management
├── cli/                # Command-line interface
│   ├── Cargo.toml
│   └── src/
│       ├── main.rs
│       └── cli/        # CLI commands (actions, info, repo)
└── gui/                # Graphical interface (iced)
    ├── Cargo.toml
    └── src/
        ├── main.rs
        └── app.rs      # GUI application logic
```

## Packages

### `hyprnux-droplet-core`
Core library containing:
- Hardware detection and matching
- Droplet parsing and validation
- Dependency resolution
- Patch engine
- Package management
- State tracking
- Repository management

### `hyprnux-droplet` (CLI)
Command-line interface providing:
- `status` - Show hardware and active droplets
- `list` - List available droplets
- `install` - Apply resolved droplets
- `repo` - Repository management
- All other CLI commands

**Binary**: `hyprnux-droplet` (4.6 MB)

### `hyprnux-droplet-gui`
Graphical interface using iced framework:
- Status view with hardware info
- Active droplets display
- Repository management (planned)
- Droplet browser (planned)

**Binary**: `hyprnux-droplet-gui` (16 MB)

## Building

```bash
# Build everything
cargo build --release --workspace

# Build only CLI
cargo build --release -p hyprnux-droplet

# Build only GUI
cargo build --release -p hyprnux-droplet-gui

# Build only core library
cargo build --release -p hyprnux-droplet-core
```

## Packaging

The PKGBUILD (in the hyprnux-packages repository, folder `hyprnux-droplet`) creates two packages:

1. **hyprnux-droplet** - CLI binary + core functionality
2. **hyprnux-droplet-gui** - GUI binary (depends on hyprnux-droplet)

Users can install only the CLI for minimal systems, or add the GUI for desktop environments.

## Development

### Adding Features

- **Core functionality**: Add to `core/src/`
- **CLI commands**: Add to `cli/src/cli/`
- **GUI views**: Add to `gui/src/`

### Dependencies

Shared dependencies are defined in the workspace root `Cargo.toml` and referenced with `.workspace = true` in package manifests.

## Migration Notes

The original monolithic structure has been preserved in:
- `Cargo.toml.old` - Original Cargo manifest
- `src.old/` - Original source code

These can be removed once the migration is verified.

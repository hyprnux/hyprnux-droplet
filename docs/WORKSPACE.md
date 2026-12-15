# Hyprnux Droplet Workspace Structure

This project is a Cargo workspace with separate CLI and GUI binaries sharing a common core library:

- **`core/`**: shared library (`hyprnux-droplet-core`)
- **`cli/`**: command-line interface (`hyprnux-droplet`)
- **`gui/`**: graphical interface (`hyprnux-droplet-gui`)

## Structure

```
hyprnux-droplet/
├── Cargo.toml              # Workspace root
├── core/                   # Core library
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── core/           # Droplet, hardware, resolver
│       ├── engine/         # Patcher, files, packages, journal, state (no script runner)
│       ├── error.rs
│       └── repo/           # The repository config (repos.yaml)
├── cli/                    # CLI binary
│   ├── Cargo.toml
│   └── src/
│       ├── main.rs
│       └── cli/            # Command handlers
│           ├── actions.rs  # install, enable, disable, etc.
│           ├── dry_run.rs  # install --dry-run
│           ├── info.rs     # status, list, plan, validate
│           ├── inventory.rs # inventory (hardware and droplets for Settings)
│           ├── mod.rs      # Command routing
│           ├── repo.rs     # repo list and repo local
│           └── sources.rs  # --droplets-dir and --sysroot options
├── gui/                    # GUI binary
│   ├── Cargo.toml
│   └── src/
│       ├── main.rs
│       ├── app.rs          # Iced application
│       ├── types.rs        # GUI data types
│       └── views/          # One module per view
├── config/                 # Default config files (repos.yaml.example)
├── hooks/                  # Pacman hooks (check-compat after package changes, catalogue search after a system update)
├── droplets/               # Hardware droplets shipped by the package
├── firstboot/              # The first-boot script
├── systemd/                # Units and drop-ins (first boot, resume, upgrade, catalogue)
├── sysusers.d/, tmpfiles.d/ # The fetch user and the runtime folder
├── tests/                  # Fixtures, golden files, shell tests
├── docs/                   # Developer documentation
└── LICENSE-MIT             # The license
```

The file-by-file description of each crate and the folders the engine reads and writes are in [CONTRIBUTING.md](../CONTRIBUTING.md).

## Packages

### `hyprnux-droplet-core`

Core library containing:

- Hardware detection and matching
- Droplet parsing and validation
- Dependency resolution
- Patch engine
- Package management
- State tracking
- The repository config

### `hyprnux-droplet` (CLI)

Command-line interface providing:

- `status`: show hardware and active droplets
- `list`: list available droplets
- `install`: apply resolved droplets
- `repo`: the local droplet folders
- all other CLI commands

Binary: `hyprnux-droplet`.

### `hyprnux-droplet-gui`

Graphical interface using the iced framework:

- Status view with hardware info
- Active droplets display
- Local folders view
- Droplet browser (planned)

Binary: `hyprnux-droplet-gui`. The views and their limits are in [GUI-README.md](GUI-README.md).

## Building, packaging and development

- Build commands, binary sizes and the package recipe: [DEVELOPMENT.md](DEVELOPMENT.md)
- The PKGBUILD is in the `hyprnux-packages` repository, folder `hyprnux-droplet`; it creates two packages, `hyprnux-droplet` (CLI and core) and `hyprnux-droplet-gui` (depends on `hyprnux-droplet`). Users can install only the CLI for minimal systems, or add the GUI for desktop environments
- Shared dependencies are defined in the workspace root `Cargo.toml` and referenced with `.workspace = true` in the package manifests
- Where to add a feature (core, CLI command, GUI view): [DEVELOPMENT.md](DEVELOPMENT.md)

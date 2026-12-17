# Hyprnux Droplet Workspace Structure

This project is a Cargo workspace with a command-line binary and a core library it uses:

- **`core/`**: shared library (`hyprnux-droplet-core`)
- **`cli/`**: command-line interface (`hyprnux-droplet`)

## Structure

```
hyprnux-droplet/
├── Cargo.toml              # Workspace root
├── core/                   # Core library
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── catalog/        # The signed droplet catalogue: fetch, admit, verify, store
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
│           ├── catalog.rs  # catalog (hidden): build, check, fetch, admit, status
│           ├── compat.rs   # check-compat (hidden)
│           ├── dry_run.rs  # install --dry-run
│           ├── info.rs     # status, list, plan, validate
│           ├── inventory.rs # inventory (hardware and droplets for Settings)
│           ├── mod.rs      # Command routing
│           ├── op.rs       # op (hidden): one change for Settings
│           ├── repo.rs     # repo list and repo local add/remove
│           └── sources.rs  # --droplets-dir and --sysroot options
├── config/                 # Default config files (repos.yaml.example)
├── hooks/                  # Pacman hooks (check-compat after package changes, catalogue search after a system update)
├── droplets/               # Hardware droplets shipped by the package
├── polkit/                 # The polkit policy of the Settings actions
├── settings/               # Settings pages, helper and live provider (the provider is a workspace of its own)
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
- The signed droplet catalogue

### `hyprnux-droplet` (CLI)

Command-line interface providing:

- `status`: show hardware and active droplets
- `list`: list available droplets
- `install`: apply resolved droplets
- `repo`: list and edit the local droplet folders
- all other CLI commands

Binary: `hyprnux-droplet`.

## Building, packaging and development

- Build commands, binary sizes and the package recipe: [DEVELOPMENT.md](DEVELOPMENT.md)
- The PKGBUILD is in the `hyprnux-packages` repository, folder `hyprnux-droplet`; it creates one package, `hyprnux-droplet` (CLI and core)
- Shared dependencies are defined in the workspace root `Cargo.toml` and referenced with `.workspace = true` in the package manifests
- Where to add a feature (core, CLI command): [DEVELOPMENT.md](DEVELOPMENT.md)

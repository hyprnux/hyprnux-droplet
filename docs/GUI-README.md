# Hyprnux Droplet GUI

A graphical user interface for managing hardware optimization droplets in Hyprnux.

## Features

### 1. Dashboard View
- **Hardware Summary**: Quick overview of CPU, GPU count, and system information
- **Statistics Cards**: Shows active, matching, and total available droplets
- **Quick Actions**: Buttons for refreshing data and starting installation
- **Recent Activity**: One line with the number of applied droplets (no list)

### 2. Hardware Detection View
- **CPU Information**: Detailed CPU model, vendor, family, and model ID
- **System Information (DMI)**: System vendor, product name, and BIOS version
- **PCI Devices**: Categorized list of all PCI devices (GPU, Network, Storage, Audio, etc.)
- **Matching Droplets**: Count of droplets that match your hardware configuration

### 3. Available Droplets View
- **Droplet List**: Droplets found as `*.yaml` files in the `droplets/` folder of each enabled repository cache
- **Status Badges**: Visual indicators for Active, Matching, or Available droplets
- **Droplet Details**: Name, description, version, and repository information
- **Actions**: Enable/Disable buttons (they say where to make the change: Settings)

### 4. Installation Plan View
- **Installation Summary**: Count of droplets to be applied
- **Detailed Plan**: List of each droplet with:
  - Packages to install
  - Patches to apply
  - Scripts to run
- **Warning Message**: Says that droplets are installed from Settings, with an "Open Settings" button (or, when Settings is not installed, a text that says to install it)
- **Preview Button**: "Start Installation (Preview Only)" is not implemented yet: it shows an error that says droplets are installed from Settings. The plan above it is always shown

### 5. Repository Management View
- **Repository List**: All configured repositories with status
- **Sync Button**: "Sync All Repositories" is not implemented yet: it shows an error that says changes are made from Settings
- **Repository Details**: Name, URL, branch, and enabled status
- **Remove Buttons**: Remove repositories (they say changes are made from Settings)
- **Info Section**: A note that sources are managed in Settings, with an "Open Settings" button (no note when Settings is not installed)

### 6. Settings View
- **Appearance**: Button to toggle the dark and light theme
- **Cache Directory**: Location of cached repository data
- **State Information**: Count of applied droplets and history entries
- **Edition**: Current Hyprnux edition (Community/Pro/Enterprise)
- **About**: Version information and configuration file locations

## Building

```bash
# Build the GUI
cargo build --release -p hyprnux-droplet-gui

# The binary will be at:
# target/release/hyprnux-droplet-gui
```

## Running

```bash
# Run the GUI
./target/release/hyprnux-droplet-gui

# Or install it system-wide
sudo cp target/release/hyprnux-droplet-gui /usr/local/bin/
hyprnux-droplet-gui
```

## Architecture

### Technology Stack
- **Framework**: iced 0.14 (Rust GUI framework)
- **Async Runtime**: tokio for async operations
- **Core Library**: hyprnux-droplet-core for domain logic

### Code Structure
```
gui/src/
├── main.rs           # Entry point and module declarations
├── app.rs            # Main application logic and state management
├── types.rs          # GUI-specific data structures
└── views/            # View modules for each screen
    ├── dashboard.rs
    ├── hardware.rs
    ├── droplets.rs
    ├── install.rs
    ├── repositories.rs
    └── settings.rs
```

### Design Decisions

**1. Sidebar Navigation**
- **Chosen**: Fixed sidebar with icon-based navigation
- **Rationale**: Provides clear navigation structure, always visible, familiar UX pattern
- **Trade-off**: Uses horizontal space, but improves discoverability

**2. Read-Only Operations**
- **Chosen**: GUI shows data and plans, but directs to Settings for modifications
- **Rationale**: Installation and system modifications require root privileges; safer to make them from Settings or as an administrator
- **Trade-off**: Less convenient, but more secure and maintainable

**3. Async Data Loading**
- **Chosen**: Load all data on startup with manual refresh
- **Rationale**: Hardware and droplet data doesn't change frequently
- **Trade-off**: Initial load time, but simpler state management

**4. Manual Installation Control**
- **Chosen**: Show installation plan preview, apply it from Settings
- **Rationale**: Users should review changes before applying them
- **Trade-off**: Extra step, but prevents accidental system modifications

## Current Limitations

1. **No Root Operations**: The window makes no change itself: installation, enable/disable, and repository modifications are made from Settings, or as an administrator with the command line. Its texts are in French when `LC_ALL`, `LC_MESSAGES` or `LANG` (the first one set and non-empty) starts with `fr`, in English otherwise. The "Open Settings" button starts `/usr/bin/hyprnux-settings` when that file exists; without it the texts say to install Settings and no button is shown
2. **Manual Refresh**: Data doesn't auto-refresh; user must click Refresh button
3. **No Search/Filter**: Droplet list shows all droplets without filtering (future enhancement)
4. **Droplet Source**: The droplet list reads only `*.yaml` files in the `droplets/` folder of each repository cache. It does not read the one-folder-per-droplet `droplet.yaml` layout or `/usr/share/hyprnux/droplets`, which the CLI reads

## Future Enhancements

- [ ] Search and filter functionality for droplets
- [ ] Auto-refresh with configurable interval
- [ ] Droplet details modal with full information
- [ ] Installation progress tracking
- [ ] Notification system for errors and success messages
- [ ] Export installation plan to file
- [ ] Hardware detection test mode

## Integration with CLI

The GUI complements the CLI tool:

- **GUI**: Browse, explore, and preview droplets and hardware
- **Settings, or the CLI as an administrator**: Execute installations, manage repositories, and system modifications

Example workflow:
1. Open GUI to browse available droplets
2. Review hardware detection results
3. Check installation plan
4. Apply the plan from Settings (Droplets), or as an administrator with the command line
5. Return to GUI to verify applied droplets

## Dependencies

See `gui/Cargo.toml` for full dependency list. Key dependencies:
- `iced = "0.14"` - GUI framework (its `tokio` feature provides the async runtime)
- `hyprnux-ui` - Shared UI toolkit (theme, components, icons)
- `hyprnux-droplet-core` - Core domain logic

## Troubleshooting

**GUI won't start:**
- Check that configuration files exist: `/etc/hyprnux/droplets/repos.yaml`
- Ensure cache directory is accessible: `/var/lib/hyprnux/droplets`

**No droplets shown:**
- Sync the repositories from Settings, or as an administrator with the command line, to fetch droplet definitions
- Check repository configuration in Repositories view

**Hardware not detected:**
- Ensure `/sys/class/dmi` and `/proc/cpuinfo` are accessible
- Run as regular user (no root required for reading hardware info)

## License

Same as hyprnux-droplet project.

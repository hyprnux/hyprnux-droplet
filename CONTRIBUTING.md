# Contributing to hyprnux-droplet

Hardware optimization droplets for Hyprnux (an Arch-based distribution with Hyprland). The tool detects hardware (PCI and ACPI devices, USB fingerprint readers) and applies the matching "droplets": YAML-defined bundles of one Lua fragment, whole files under a closed allow-list, and packages. A droplet never runs a script: `scripts:` is refused. This guide gives the rules a change must keep and where to start reading, then the rules for the README, commits, code review and pull requests; the details of each function live in its rustdoc.

## Rules

These are contracts the rest of Hyprnux relies on. Breaking one is a bug, whatever the tests say.

- **A droplet never runs a program.** `scripts:` is refused on load in every source, and no engine code starts a program a droplet ships.
- **Fixed paths and environment for every tool the engine starts.** Each is started by its absolute path from one place (`/usr/bin/pacman` for packages, `/usr/bin/curl` for the catalogue fetch), with a closed environment, `/` as folder and `/dev/null` as input. Package state is read from the pacman local database, never by asking pacman. The one other pacman start that is not an install or a removal is the read-only listing of pending updates (`pacman -Qu`), with the same fixed path, environment, folder and input; its standard output is read with a bound and its standard error is dropped.
- **Every write goes through the staging folder, then a rename.** Folders are opened without following a link, and a file is removed only while it is exactly what was written. Anything else is kept and the droplet stays `partial` with the reason.
- **A droplet touches only what its own folder declares:** one Lua fragment (`40-droplet-<name>.lua`) and whole files under the closed allow-list, created and never overwritten. Packages the install added are the only ones a disable removes.
- **Domain identifiers are validated newtypes**, never raw strings.
- **Read commands need no root, and never write.** `status`, `inventory`, `list`, `plan`, `validate` and `install --dry-run` read only; the real `install` refuses `--droplets-dir` and `--sysroot`. The one exception is the hidden `inventory --write`, which root runs to write `inventory.json` for the Settings pages.
- **A new droplet field, check or exit code is added to the schema, the docs and the tests in the same change.**
- **No timers, no polling,** in the GUI or anywhere else: changes arrive by events.
- **The GUI shows no mutation of its own.** Installation, enable, disable and repository changes show the command line to run.

## README rule

The README is the shop window of the component. It says what the component does, how to install it, how to use and configure it, what it is compatible with and its license.

- Usage only: commands and examples over prose
- Implementation details go to developer documentation under `docs/`, linked from the README: internals, thresholds, test bench, build internals
- Every path and link a document cites exists in the repository, and every license it cites has its text at the root

## Commits

Conventional Commits: `type(scope): summary`.

- The subject is at most 72 columns, with no final period. Details go in the body
- One commit per subject. Squash fix-ups into the commit they fix before asking for a review
- `(#NN)` in the subject only names an existing issue
- No ticket or card numbers from private trackers
- No `Co-Authored-By` trailer and no tool-attribution line

## Code review criteria

Review your own change against these criteria before opening a pull request, and again after every change made during the review.

- Correctness: the change does what its description says, edge cases and error paths included
- No performance regression: memory, CPU and GPU use at rest do not grow. When the change touches a service, a loop, a watcher or what a window draws, measure before and after
- Nothing runs when the feature is off: no timer, no thread, no watcher
- Defaults are unchanged: someone who changes no setting sees no difference, unless the pull request says so
- Tests cover the change, and the existing ones pass
- README and docs match the code
- The whole diff is read, not only the last commit

## Pull requests

- Target the default branch, and keep your branch up to date with it
- Title: short, in the form of a commit subject
- Description: what changed, why, how it was checked, and the points that need the reviewer's attention
- The change passed the code review criteria; figures measured before and after are in the description
- README and docs follow the README rule
- Update `CHANGELOG.md` when the repository keeps one by hand
- The CI is green; without a CI, run the tests locally and say so in the description
- The settings application stays an optional dependency
- Nothing from your own machine or from private tooling: no local paths, no personal names, no secrets
- Read the whole diff before opening the pull request, and again before asking for the merge

## Overview

The workspace has three crates and the data they ship: the core library holds all domain logic, the command line and the window only call it.

## Workspace Structure

Cargo workspace with 3 crates:

```
hyprnux-droplet/
├── core/          → hyprnux-droplet-core (library)
├── cli/           → hyprnux-droplet (binary)
├── gui/           → hyprnux-droplet-gui (binary)
├── config/        → Default config files (repos.yaml.example)
├── settings/      → The Settings pages (`settings.d/droplets-detected.json`, `droplets-compatible.json`, `locales/`), their live provider (`provider/`, a crate of its own, not a member of this workspace: installed as `/usr/lib/hyprnux-droplet/settings-provider`) and the privileged helper (`settings-helper`)
├── hooks/         → Pacman alpm hook (runs `check-compat` after package changes: it reports applied droplets whose kernel modules no longer match the kernels)
├── droplets/      → Hardware droplets shipped by the package (`<name>/droplet.yaml` → `/usr/share/hyprnux/droplets/<name>/droplet.yaml`): camera-ipu6 (base: hyprnux-camera-tuning, excludes camera-libcamera), camera-ipu6-stack (Rust stack route on every IPU6: hyprnux-camera-stack, hyprnux-camera-relay), camera-ov08x40-cvs (Rust stack route with the fixed drivers: hyprnux-camera-dkms, hyprnux-camera-stack, hyprnux-camera-relay; excludes camera-ipu6-stack), camera-hm1092-ir (kernel 7.3+) (each requires camera-ipu6), camera-libcamera (fallback on other Intel imaging units), face-ipu6-hm1092 (hyprnux-gaze and its hm1092 profile, gazed left disabled; kernel 7.3+, requires camera-hm1092-ir), fingerprint-reader (fprintd on a machine with a USB fingerprint reader listed in the systemd hwdb; no PAM change). `droplets/withdrawn.yaml` lists the droplets that no longer ship and what replaces them
├── tests/fixtures → Test droplets (nvidia, amd-gpu, intel-wifi)
├── Cargo.toml     → Workspace root
└── LICENSE-MIT    → The license (the PKGBUILD is in the hyprnux-packages repository, folder hyprnux-droplet)
```

## Crate Details

### core (`hyprnux-droplet-core`)

Shared library — all domain logic lives here. No CLI or GUI dependencies.

- **`core/`** — Domain types and logic
  - `types.rs` — Newtypes with validation: `DropletName`, `DropletVersion`, `PciVendorId`, `PciDeviceId`, `PciClass`, `AcpiHid`, `KernelVersion` (`X.Y[.Z][-rcN]`, rc before final; `in_series`), `ModuleName` (`[a-z0-9_-]`, `-` == `_`), `PackageName`
  - `droplet.rs` — `Droplet` struct (parsed from YAML), `PatchConfig`, `PackageSpec` (with `absent`), `ScriptSpec`, `Conditions` (edition, `kernel.min`), `KernelSpec` (`modules_in_tree`, `modules_not_external`, `dkms_built`: `DkmsBuilt { series, modules, skip_when_uncovered }`, checked after the install, read by the plan only to repair a whole record whose module is not built (its installed `-dkms` packages are installed again, nothing else); no bootable kernel of the series fails before pacman with `KernelSeriesNotCovered`, which `install` turns into exit 20, `EXIT_KERNEL_SERIES_NOT_COVERED`, unless the rollback left the droplet `partial` (`RolledBack.partial`: its packages could not be removed), which exits 1, a new run having something to finish; a plain `install` goes on after a failed droplet: the droplets that do not require it are still tried, the ones that do are skipped and named, and the exit code is 20 only when every failure is that one; `install --only <name>` reaches one alone)
  - `system.rs` — Read-only `SystemFacts::read(root)`: bootable kernels (`/usr/lib/modules/<release>/` with a `vmlinuz`), their `modules.dep` and `modules.builtin` (16 MiB and 4 MiB caps, links not followed), installed package names from the pacman local database folder names; `check(droplet, facts)` → `Ok`, `KernelTooOld`, or `Blocked` (`ModuleMasked`, `ModuleMissing`, `ExternalModule`, `PackagePresent`, unreadable index or database, no boot kernel), each with a remedy the engine never applies. `check_dkms_built(spec, facts)`: every bootable kernel of the series holds each module as a DKMS copy, and at least one is of the series. A DKMS copy is a `modules.dep` path outside `kernel/` (`ModuleIndex::external_copy`), or a path under `kernel/` of a module the DKMS tree under `var/lib/dkms` records as installed for that kernel (the `<unit>/kernel-<release>-<arch>` link, read as text, reading `<version>/<release>/<arch>`, and a `.ko` of the module in that build's `module/` folder: how DKMS 3.4.5 installs in place where it does not know the distribution); a missing, unreadable, linked or over-cap (256 entries, then 64 per unit and per `module/` folder) DKMS tree is ignored, and `modules.dep` alone speaks; run by the install once the packages are in. Never runs a process (fixture `tests/fixtures/sysfs-ipu6/`)
  - `hardware.rs` — `Hardware` struct, PCI device detection from `/sys/bus/pci/devices/`, ACPI `hid`/`status` from `/sys/bus/acpi/devices/`; `fingerprint_reader` (a USB device listed in the systemd fingerprint reader hwdb file, through `devices::has_fingerprint_reader`); `detect_from(root)` for tests (fixture `tests/fixtures/sysfs-ipu6/`)
  - `selector.rs` — `Selector` enum (PCI vendor/device/class matching, `acpi` exact HID + `AcpiStatusRule`, `family` = `fingerprint` only: true with a fingerprint reader)
  - `resolver.rs` — Dependency resolution, conflict detection, topological ordering; `resolve_with(.., Some(&facts), ..)` runs the system checks (`blocked` list, `KernelTooOld` exclusion); `resolve` (no facts) excludes every droplet that asks for checks (`SystemNotChecked`), so `install` and the GUI never apply one unchecked
  - `discovery.rs` — The one droplet walk of `list`, `plan`, `validate`, `install --dry-run` and the real `install`: only `droplet.yaml` files, `files/` and hidden folders skipped, links never followed, `droplet.yaml` capped at 256 KiB; system source (`/usr/share/hyprnux/droplets`) must be root-owned and not group/other-writable; system wins over a local folder (the local copy is ignored with a warning), same name twice in one source refuses every copy; issues are returned, never swallowed (fixture `tests/fixtures/droplets-ipu6/`). Order: system, then `local_dirs` folders; the first source wins a name
- **`engine/`** — Execution engine
  - `packages.rs` — pacman by its fixed path `/usr/bin/pacman` only: environment `PATH=/usr/bin` and `LC_ALL=C`, folder `/`, input `/dev/null`, `-S --needed --noconfirm --` and `-R --noconfirm --` before the names; the installed list is read from the local database, never by asking pacman; the one read-only query is the listing of pending updates (`-Qu`), its output read with a bound. Only the packages an install added are recorded, and only those are ever removed
  - `patcher.rs` — Creates one file only: the droplet's own `/etc/hyprnux/hyprland.d/40-droplet-<name>.lua` (`append`, `0644`, the marked block alone, 64 KiB at most). Never edits another file, never creates a folder, keeps no backup. Removal deletes it only while it is still exactly what was written
  - `files.rs` — `files:`: whole files created only (never over an existing one) under the allow-list, mode `0644`, `0640` or `0600`, 64 KiB at most; folders created only from the closed list (`0755`), and only those this droplet created are recorded. Removal deletes a file only while it is exactly what was written, a folder only while empty; anything else is kept and the droplet stays `partial`
  - `atomic_write.rs` — `Writer`: every write goes through `/etc/hyprnux/droplets/staging` (`0700`) then a rename, every folder opened without following a link; `/etc/hyprnux/droplets/` stays refused to both lists
  - `lock.rs`, `journal.rs` — one writing run at a time (`flock` on the staging folder `/etc/hyprnux/droplets/staging`, root's `0700`: no other account can open it to hold the lock; a link or another mode is refused), each droplet journaled in `/etc/hyprnux/droplets/journal.yaml`: a failed droplet is rolled back, an interrupted run is resumed by the next writing command
  - `install.rs` — the real install of the plan steps (see **install** below)
  - `replace.rs` — `take_out_old`: the old version of a droplet the state records, taken out before its replacement (upgrade, downgrade, repair; see **install** below)
  - `disable.rs` — `disable_droplet` (patch and files removed by proof, then the packages it added and no other droplet lists) and `undo` (see **undo** below)
  - No script runner: the engine never runs a program a droplet ships (`scripts:` is refused on load; test `engine::tests`)
  - `state.rs` — `State` struct — tracks applied droplets, serialized as YAML (schema 2) to `/etc/hyprnux/droplets/state.yaml`, read and written as `EngineFile::State` only (`read_engine_file`, `Writer::replace`): no link, root-owned, not group/other-writable, at most 1 MiB, `0644`, no backup copy. Only `packages_added` is ever removed; the names of a version-1 state stay in `packages` (listed, never removed). `history` keeps the last 10 runs; the entries of one install share its command id
- **`repo/`** — The repository config (`repos.yaml`)
  - `config.rs` — `RepoConfig` (parsed from `/etc/hyprnux/droplets/repos.yaml`): a `repos` list written by an older version is read as it is, never used and kept when the file is saved (`has_legacy_repos`; `status` says so once), and it never fails the load; `local_dirs` (empty by default): absolute local droplet folders without `.` or `..`, a folder holding a `.git` entry refused (`check_local_dir_source`), read by the read-only commands only; `local_apply` and `local_owners` (off and empty by default) kept only by `load_trusted` from a file root owns, no group/other write bit, every folder above it too; `add_local_dir`/`remove_local_dir` back `repo local add|remove`
- **`error.rs`** — `DropletError` enum (thiserror), re-exported as `crate::Result<T>`

### cli (`hyprnux-droplet`)

CLI binary using clap derive.

- `main.rs` — Entry point, root check, clap parsing
- `cli/mod.rs` — `Commands` and `RepoCommands` enums, dispatch
- `cli/actions.rs` — install, enable, disable, cleanup, upgrade, undo
- `cli/compat.rs` — `check-compat`, the pacman hook: no run lock, always exits 0, writes `/run/org.hyprnux.droplet/compat.json` and `inventory.json` as root
- `cli/info.rs` — status, list, plan, validate (read-only, no root); `status` shows device counts, never DMI or CPU
- `cli/inventory.rs` — `inventory` (read-only, no root): the typed inventory of `core/inventory.rs` as JSON (schema 1, golden `tests/golden/inventory-v1.json`, contract in `docs/SETTINGS-CONTRACT.md`) or as short text; `inventory --json` gives the vendor and the model; `status` gives neither, and neither shows the BIOS or the CPU. The hidden `inventory --write` (root, no read flag) writes the same value as `/run/org.hyprnux.droplet/inventory.json`; `refresh` writes it again after every command that changes the state (`execute`), after `op install|remove|undo` and after `check-compat`, as a warning on standard error at most, with no run lock
- `cli/dry_run.rs` — `install --dry-run` (read-only, no root): the plan, then per droplet the packages to add, patches, files and checks run (golden JSON `tests/fixtures/golden/`)
- `cli/sources.rs` — `ReadOptions` (`--droplets-dir`, `--sysroot`) shared by list, plan, validate, `install --dry-run`; adds the `local_dirs` folders of `repos.yaml` after the system source (owner root or the reading user; root alone when root reads; path not moved under `--sysroot`; with `local_apply`, local folders first and applied, `local_owners` trusted); discovery issues printed on stderr
- `cli/repo.rs` — `repo list` and `repo local`; `repo add`, `remove` and `sync` are refused with an error

**Key commands:** `status`, `inventory`, `list`, `plan`, `install`, `enable <name>`, `disable <name>`, `cleanup`, `upgrade`, `undo`, `validate`, `check-compat`, `repo {list,local}`

**Root required for:** repo, install (not `install --dry-run`), enable, disable, cleanup, upgrade, undo, `inventory --write`

**Global flags:** `--dry-run`, `--json`

**Read flags (inventory, list, plan, validate, install --dry-run):** `--droplets-dir <DIR>` reads only that folder; `--sysroot <DIR>` reads hardware, `usr/share/hyprnux/droplets`, `etc/hyprnux/droplets/repos.yaml`, `etc/hyprnux/droplets/state.yaml` (dry run), `usr/lib/modules`, `var/lib/dkms` and `var/lib/pacman/local` under DIR (a tree owned by the calling user is trusted there). A real `install` refuses both flags: it reads everything at `/`, after the run lock.

**Edition:** `community`, `pro` or `enterprise`, from `VARIANT_ID` in `/usr/lib/hyprnux/os-release` (root-owned, bounded read). Read commands take `HYPRNUX_EDITION` first; the real install reads the file and refuses when the variable disagrees. Never a default.

**install --dry-run:** prints `engine::plan::plan_with_updates`, the plan the real `install` applies (same discovery, hardware, checks, order); lists for each droplet to apply the packages to add (those already installed apart), the patches, the files and the kernels the module checks ran on; droplets whose record is whole at the shipped version apart; blocked droplets with their remedy; « Boot image (initramfs): not checked ». Each step names what it does, from the state record and the shipped version: `install` (nothing recorded), `upgrade` or `downgrade` (a whole record of another version, whichever way the numbers go), `repair` (a `partial` record, or a whole one whose DKMS module is not built: only its DKMS packages are installed again); text `v6 (upgrade from v2)`, `v2 (downgrade from v6)`, `v2 (repair, recorded at v2)`. JSON: the `plan` keys plus `dry_run`, `apply` (each step with `action` and `from_version`, null for an install; the first-boot script reads `action` only), `already_applied`, `installed_packages` (`read` or `unreadable`), and `updates_pending` (`true` only when a droplet is blocked with `system_update_needed`, absent otherwise; the first-boot script reads it at its first plan, before the update, and then does not take an empty `apply` for nothing to do). Writes nothing; its one process is the read-only pacman listing of pending updates, never started under `--sysroot` or `--droplets-dir`. With updates pending, a droplet whose install would run `pacman -S` is blocked alone with `system_update_needed`, like the real install sets it aside.

**install:** `engine::install::install` takes the plan steps only: system droplets with their folder open, checks passed in this run, payloads read by the open folder, yaml unchanged since the plan; each droplet journaled, its patch, files and packages applied, then its `kernel.dkms_built` check, rolled back on failure; a failed check first removes the packages this droplet added, so it is not recorded and the next `install` tries it again. A droplet of `--droplets-dir` is never installed: only the system source keeps its folders open to read payloads. Every droplet applied in one run shares one command id in `history`. A droplet that fails is rolled back and the loop goes on: `InstallOutcome.failed` lists every failure in order, `skipped` each droplet not tried (it requires a droplet that failed or was skipped in this run, or that the state does not hold applied whole, so a chain of dependants is skipped whole). Only a journal a failure leaves on disk stops the loop, the droplets after it being skipped, since the next run resumes it first. `cmd_install` prints one line for each failure and each skipped droplet; the exit code is 20 (`KernelSeriesNotCovered`) when every failure is "no kernel of the series", 1 as soon as one failed for another reason or nothing failed and a droplet was skipped, 0 otherwise.

**Upgrade, downgrade, repair.** A droplet the state records is replaced by one route in `install.rs::apply_one`, whatever the plan called it, except one case (below): (1) the series check first, so that a droplet with `kernel.dkms_built` and no bootable kernel of its series fails with the recorded version untouched (`KernelSeriesNotCovered`, exit 20; for a record that is `partial` the error goes through `into_partial()` and the exit is 1, because a repair is still to finish and the first boot must not give the droplet up), whatever `skip_when_uncovered` names: that key is for a first laying down only, and the check runs on the droplet as shipped; (2) `replace::take_out_old` removes the old version by proof, as a disable does but with no history entry of its own: its patch file and files only while they are what the install wrote, its folders while empty, then the packages the old version added that the new one does not list (and no other droplet lists); (3) the new version is laid down by the ordinary journaled install. The writers only create, so the new version can only follow the take-out. Packages both versions list stay installed and are carried into the new record's `packages_added` (`Carried`), so a later `disable` still removes them; folders that hold other things are carried in `dirs`. Something not removable (a file or patch edited by hand, a patch recorded `created: false`) lays nothing down: the droplet stays `partial` with only what is left, and `DropletError::ReplaceBlocked` (exit 1) names each thing, what to do with it (remove it, copying it first to keep its changes) and the command to run again (`install --only <name>`, which then repairs). A laying down that fails is rolled back and `keep_partial` records the droplet `partial` with the carried packages, so the next plan proposes a repair. A cut between the state write and the new journal, or during the laying down, leaves the ordinary journal to resume; the next plan then says install or repair, and the carried packages only count as listed. A `partial` requirement stays refused by `install --only` until it is repaired. Re-arming the first-boot unit after its marker, to bring an upgrade to a machine past its first boots, is not done: `hyprnux-droplet upgrade` or `install` is the route. The exception is a whole record at the shipped version, which the plan repairs only for a DKMS module not built: `apply_one` sends it to `journal::reinstall_repair`, which installs again the `*-dkms` packages of `packages.install` (`compat::rebuild_packages`; `skip_when_uncovered` is not a selector) with `PackageStep::reinstall`, reads the kernels again and writes nothing: no take-out, no laying down, no journal, no history entry. The plan decides it before anything is touched (`compat::repair_packages`: module not built, at least one `-dkms` package, all installed in the local database); without that there is no step and the compat code stays in the inventory. A failed reinstall or a module still not built is an ordinary failure of that droplet (exit 1), the record stays applied whole. The apply-time reinstall of an ordinary install (`journal::rebuild_modules`) uses the same `rebuild_packages`. Pending system updates (`PackageStep::updates`, `pacman -Qu`, asked once by the install command and passed to `plan_with_updates`) set aside, alone and with `BlockReason::SystemUpdateNeeded`, every droplet whose install would run `pacman -S` (`compat::runs_pacman_install`: a package to add, or the reinstall of a DKMS module not built), the repair by reinstall included: it has no step, and `install --only` refuses it with the reason. Both reinstalls, `reinstall_repair` and `rebuild_modules`, ask `PackageStep::updates` again right before pacman and install nothing when the answer is `Pending`, so a caller that built its plan without the answer cannot make a partial upgrade either; a pacman that cannot answer (`Unknown`) changes nothing.

**Local droplets applied.** For a development machine only: `local_apply: true` in `/etc/hyprnux/droplets/repos.yaml` makes `install` and `upgrade` read the `local_dirs` folders first (`install_sources_for`), so a local droplet wins its name over the system copy, for every command. Each one applied prints a warning with its folder and is recorded as `repo: local:<folder>`. A folder not owned by root needs its owner in `local_owners`. Both keys are believed only from a root-owned file without group/other write bits. Written by `hyprnux-droplet repo local add <dir> --apply --allow-user-owned` (root, idempotent). Risk: whoever writes in that folder, or a folder above it, gets root at the next `install`. Off by default, and the behaviour without it is unchanged.

**disable <name>:** removes the droplet's patch and files by proof, then the packages its install added that no other applied droplet lists. A file changed since the install, or a folder not empty, is kept: the droplet stays `partial` with the reason, and `disable` again finishes once it is resolved. A failed removal of packages records the packages kept. A package already absent from the pacman local database (removed by hand, or by a disable cut before it wrote the state) counts as removed and never reaches `pacman -R`, so `disable` and `undo` can be run again; an unreadable database keeps the packages, pacman not started.

**undo:** reverts the last install only: every droplet it applied, last applied first, each by `disable`. After a replacement it disables the version now applied: the take-out wrote no history entry, so `undo` does not bring the old version back. Nothing to undo, or a last run that was a `disable` or an `undo`, is refused with a clear message. If a droplet stays partial, `undo` says what is left and records nothing, so `undo` again finishes the rest. `undo --dry-run` lists the droplets and changes nothing.

**plan:** runs the kernel, module and package checks; prints blocked droplets with one line per reason and its remedy; when a droplet checks modules, says « Boot image (initramfs): not checked » (JSON `boot_image: not-checked`), never « free ».

### gui (`hyprnux-droplet-gui`)

GUI binary using iced 0.14 and the shared `hyprnux-ui` toolkit, with glass morphism styling.

- `main.rs` — Entry point: sets `WAYLAND_APP_ID`, calls `hyprnux_ui::hyprland::has_compositor_blur()` (which reads `HYPRLAND_INSTANCE_SIGNATURE`), starts `iced::daemon` (title, theme, fonts). Never `iced::application`: it opens a default window of its own beside the one `DropletApp::new` opens, two windows per launch (test `tests::one_launch_opens_one_window`)
- `app.rs` — `DropletApp` (`new`, `update`, `view`, `theme`, `subscription`, passed to `iced::daemon`). `new` opens the one window (borderless, transparent, size, application id); the process exits when that window closes (`Message::WindowClosed`). State, messages, sidebar, theme
- `types.rs` — `AppData`, `DropletInfo` (GUI-specific wrappers around core types)
- `views/` — Modular view functions: dashboard, hardware, droplets, install, repositories, settings

**GUI design:**
- Sidebar navigation with 6 views
- Glass morphism: borderless transparent window, compositor blur via Hyprland rules
- Theme: `hyprnux_ui::theme::HyprnuxTheme::new(has_compositor_blur)` with the shared appearance cascade (`appearance::cascade::load()`); the Settings view has a dark/light toggle
- Window title must start with `Hyprnux ` for Hyprland rule matching (iced doesn't set Wayland app_id)
- `main.rs` passes `has_compositor_blur` to `DropletApp::new` through the boot closure

**GUI notes:**
- `ScriptSpec` is a struct with `Option` fields, not a `Vec`; it stays for the GUI only, since a droplet with `scripts:` never loads
- Iced doesn't set Wayland window class — match by `title:` in Hyprland rules instead of `class:`

## Filesystem Paths

| Path | Purpose |
|------|---------|
| `/etc/hyprnux/droplets/repos.yaml` | Local droplet folders (`local_dirs`, `local_apply`, `local_owners`) |
| `/var/lib/hyprnux/droplets/` | First-boot markers and counts |
| `/etc/hyprnux/droplets/state.yaml` | Applied droplet state (schema 2, `0644`, written by rename, no backup copy) |
| `/etc/hyprnux/droplets/journal.yaml` | Journal of the run in progress (rollback and resume) |
| `/etc/hyprnux/droplets/staging/` | Staging folder (`0700`) of every write before its rename |
| `/usr/lib/hyprnux/os-release` | The edition (`VARIANT_ID`), read by the real install |
| `/usr/share/hyprnux/droplets/` | System droplet definitions (packaged from `droplets/`; read first) |
| `/usr/share/libalpm/hooks/hyprnux-droplet.hook` | Pacman hook |
| `/run/org.hyprnux.droplet/` | Files root writes for the Settings pages: `operation.json`, `compat.json`, `catalog.json`, `inventory.json` (`0755`, made by `tmpfiles.d`; contract in `docs/SETTINGS-CONTRACT.md`) |

## Droplet YAML Schema

```yaml
name: nvidia                      # DropletName (alphanumeric + dashes/underscores)
version: 2                        # u32
description: "NVIDIA GPU support"
selectors:                        # At least one required
  - type: pci
    vendor: "10de"                # 4 hex chars, optional 0x prefix
    device: "2684"                # Optional
    class: "0300"                 # Optional, 4 hex chars (a shorter value is refused)
  - type: acpi                    # Exact ACPI _HID under /sys/bus/acpi/devices
    hid: OVTI08F4                 # AcpiHid: 4 upper alnum + 4 hex, or PNP0C02 shape
    status: present               # present (bit 0x01, default) | functional (0x0B); 0 never matches
  - type: family                  # A USB fingerprint reader listed in the systemd hwdb is on the machine (format 2)
    family: fingerprint           # Required, the only word accepted
# Selectors combine with AND; `type: or` (or: [selectors]) matches when one does
requires: [base-gpu]              # Each must be selected too, else the plan fails; applied first (never pulled in)
conflicts: [amd-gpu]              # Both selected = the plan fails
provides: [discrete-gpu]          # Parsed, unused by the resolver
excludes_when_present: [nvidia]   # Droplet names: each one also selected is left out when this droplet scores higher
conditions:
  edition: [pro, enterprise]      # community | pro | enterprise (see Edition above)
  kernel:
    min: "6.19.8"                 # KernelVersion; excluded if NO bootable kernel is >= min
kernel:                           # Read-only module checks on each bootable kernel >= min
  modules_in_tree: [ov08x40]      # modules.builtin or kernel/ in modules.dep; elsewhere = blocked
  modules_not_external: [intel_ipu6_psys]  # no DKMS copy in modules.dep: outside kernel/, or inside it with the DKMS record installed for that kernel
  dkms_built:                     # After the install; a plan only reads it to repair a recorded droplet whose module is not built, by installing its `-dkms` packages again (none installed: no repair)
    series: "7.3"                 # X.Y: the series of the package's BUILD_EXCLUSIVE_KERNEL
    modules: [hm1092]             # 1 to 16; each a DKMS copy (outside kernel/, or inside it with the DKMS record installed for that kernel) on every bootable X.Y kernel, else rolled back
    skip_when_uncovered: []       # Optional, names in packages.install: left out when NO bootable kernel is of X.Y (the install says so), on a FIRST laying down only: a droplet the state records keeps its old version whole, as with an empty list; empty = exit 20 before pacman
patches:                          # At most one: the droplet's own Lua fragment
  /etc/hyprnux/hyprland.d/40-droplet-nvidia.lua:  # PatchTarget: only 40-droplet-<own name>.lua
    mode: append                  # append only
    file: patches/hyprland.lua    # RelPath: relative, no `..`, `.` or empty part
files:                            # Whole files, created only
  - source: files/camera.yaml     # RelPath in the droplet folder, 64 KiB at most
    target: /etc/libcamera/ipa/simple/camera.yaml  # /etc/libcamera/ipa/[<folder>/]<name>.yaml
    mode: "0644"                  # 0644 (default), 0640 or 0600
  # or /etc/wireplumber/wireplumber.conf.d/<name>.conf; anything else is refused
packages:
  install: [nvidia-dkms]
  suggest_remove: [nouveau-fw]
  optional: [nvtop]
  absent: [example-camera-dkms]   # PackageName; installed = blocked (never removed by the engine)
# scripts: is refused on load in every source: a droplet never runs scripts
```

## Build and test

Before sending a change, build, run the tests, then clippy and fmt, and keep them green:

```bash
# Build all crates
cargo build --release --workspace

# Build specific crate
cargo build --release -p hyprnux-droplet-gui

# Run tests
cargo test --workspace

# Lint and format
cargo clippy --workspace -- -D warnings
cargo fmt --all

# Shell tests (first-boot script and unit checks)
tests/firstboot/test-firstboot.sh
tests/units/test-units.sh

# Run CLI
./target/release/hyprnux-droplet status

# Rewrite the golden file of `inventory --json` after a reviewed change of the
# contract (then read the diff of tests/golden/inventory-v1.json)
HYPRNUX_BLESS_INVENTORY=1 cargo test -p hyprnux-droplet test_inventory_matches_golden_file

# Run GUI
./target/release/hyprnux-droplet-gui
```

The tests of the Settings provider (`settings/provider/`, a crate of its own: run `cargo test` in that folder) include `tests/sandbox.rs`, which runs the built binary in the bubblewrap sandbox of Settings; it skips with a line that starts with `SKIP: bubblewrap can't make a sandbox here:` where bubblewrap cannot create a user namespace (a Docker container), and must then be run on a machine that can.

## Packaging

The split PKGBUILD (in the hyprnux-packages repository, folder `hyprnux-droplet`, which builds it from an export of this repository) produces two Arch packages:
- `hyprnux-droplet` — CLI binary + pacman hook + default config + directories
- `hyprnux-droplet-gui` — GUI binary + desktop file (depends on `hyprnux-droplet`)

## Code conventions

- **Edition 2021**, resolver 2
- **Error handling:** `thiserror` for `DropletError`, `anyhow` at CLI/GUI boundary
- **Serialization:** `serde` + `serde_yaml` for droplets, config and state, `serde_json` for JSON output
- **Newtypes with validation:** All domain identifiers use validated newtypes (not raw strings)
- **Marker-based patching:** Config file patches are tracked with comment markers for idempotent apply/remove
- **Root separation:** Info commands (status, inventory, list, plan, validate) and `install --dry-run` don't require root; mutation commands do
- **GUI actions:** Installation, enable/disable, and repo changes are not implemented in GUI — show CLI fallback messages

## Environment Variables

- `HYPRNUX_EDITION` — Edition for the read commands (`plan`, `install --dry-run`, the GUI): community, pro or enterprise. The real install reads `/usr/lib/hyprnux/os-release` and refuses when this variable disagrees
- `HYPRLAND_INSTANCE_SIGNATURE` — Detected at GUI startup to enable glass effect

## Hyprland Integration

Window rules match by title `^(Hyprnux .*)$` (not class, since iced leaves it empty):

```conf
windowrulev2 = noborder,title:^(Hyprnux .*)$
windowrulev2 = opacity 0.95 0.85,title:^(Hyprnux .*)$
windowrulev2 = blur,title:^(Hyprnux .*)$
```

Global blur must be enabled in Hyprland `decoration.blur` for the `blur` rule to work.
Per-window blur parameters (size, passes) are not supported — they're global settings.
Floating windows blur against wallpaper, not windows behind them (Hyprland limitation).

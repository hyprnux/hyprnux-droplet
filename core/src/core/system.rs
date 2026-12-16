//! Read-only facts about the installed system, and the checks a droplet
//! asks for on them:
//! - `conditions.kernel.min`: excluded when no bootable kernel is recent
//!   enough. A bootable kernel is a folder `/usr/lib/modules/<release>/`
//!   holding a `vmlinuz` file; the running kernel is never asked;
//! - `kernel.modules_in_tree`: on each bootable kernel that meets `min`,
//!   each module must come from the kernel tree (`modules.builtin`, or a
//!   path under `kernel/` in `modules.dep`, both with no `..`, `.` or empty
//!   part). A copy elsewhere (`updates/`, `extra/`, `kernel/../`) is
//!   `ModuleMasked`; found nowhere is `ModuleMissing`;
//! - `kernel.modules_not_external`: no DKMS copy in `modules.dep`
//!   (`ExternalModule`): outside `kernel/`, or inside it with the DKMS
//!   record of that kernel installed (see [`ModuleIndex::external_copy`]);
//! - `kernel.dkms_built`: after the install, never in a plan;
//!   see [`check_dkms_built`];
//! - `packages.absent`: none of them installed (`PackagePresent`), read
//!   from the pacman local database folder names.
//!
//! Caps hold per run, not per file: at most 8 bootable kernels,
//! 256 entries under `/usr/lib/modules` and 64 MiB of module indexes in
//! all, else the kernel facts are one error and every kernel check is
//! blocked; at most 16384 pacman database entries, else the installed
//! packages are an error; at most 64 notes, then one line for the rest.
//! Nothing is read in part. The DKMS tree (`var/lib/dkms`) has its own
//! caps ([`MAX_DKMS_UNITS`], [`MAX_DKMS_UNIT_ENTRIES`],
//! [`MAX_DKMS_MODULE_FILES`]); when it is missing, unreadable, a link or
//! over a cap, it is ignored and only `modules.dep` speaks.
//!
//! The boot image (initramfs) is not read here: it needs root, so
//! a plan says « not checked », never « free ».
//!
//! [`SystemUpdates`] is what pacman says about pending system updates, as a
//! plain value: asking pacman is the caller's, never done here.
//!
//! Nothing here writes, runs a process or follows a link.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use super::droplet::{DkmsBuilt, Droplet};
use super::types::{KernelVersion, ModuleName, PackageName, KERNEL_RELEASE_MAX_LEN};

/// Installed kernels, relative to the system root.
pub const MODULES_DIR: &str = "usr/lib/modules";
/// pacman local database, relative to the system root.
pub const PACMAN_LOCAL_DIR: &str = "var/lib/pacman/local";
/// DKMS tree, relative to the system root.
pub const DKMS_DIR: &str = "var/lib/dkms";
/// More entries than this under the DKMS tree: it is ignored.
pub const MAX_DKMS_UNITS: usize = 256;
/// More entries than this in one DKMS unit folder (versions, one link per
/// kernel, `original_module`): the DKMS tree is ignored.
pub const MAX_DKMS_UNIT_ENTRIES: usize = 64;
/// More entries than this in a `module/` folder: the DKMS tree is ignored.
pub const MAX_DKMS_MODULE_FILES: usize = 64;
/// Longest DKMS unit, version or architecture name read.
pub const DKMS_NAME_MAX_LEN: usize = 128;
/// File whose presence makes a kernel folder bootable.
pub const KERNEL_IMAGE: &str = "vmlinuz";
/// A `modules.dep` larger than this is refused unread.
pub const MAX_MODULES_DEP_BYTES: u64 = 16 * 1024 * 1024;
/// A `modules.builtin` larger than this is refused unread.
pub const MAX_MODULES_BUILTIN_BYTES: u64 = 4 * 1024 * 1024;
/// More bootable kernels than this make the kernel facts one error, with
/// no index read.
pub const MAX_BOOT_KERNELS: usize = 8;
/// More entries than this under `usr/lib/modules`: the same error.
pub const MAX_MODULES_DIR_ENTRIES: usize = 256;
/// `modules.dep` and `modules.builtin` of every bootable kernel, in all,
/// by their sizes before any is read: over it, the same error.
pub const MAX_MODULE_INDEX_BYTES_PER_RUN: u64 = 64 * 1024 * 1024;
/// More entries than this in the pacman local database make the installed
/// packages an error.
pub const MAX_PACMAN_LOCAL_ENTRIES: usize = 16384;
/// Notes kept; the rest are counted in one last line.
pub const MAX_NOTES: usize = 64;

/// Where a module of one kernel comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModuleLocation {
    /// Listed in `modules.builtin` under `kernel/`.
    BuiltIn,
    /// `modules.dep` path under `kernel/`.
    InTree(String),
    /// `modules.dep` path outside `kernel/` (`updates/dkms/...`, `extra/`,
    /// `kernel/../...`), or a path under `kernel/` of a module the DKMS
    /// tree records as installed for this kernel (DKMS put it in place).
    OutOfTree(String),
    /// Neither in `modules.builtin` nor in `modules.dep`.
    Missing,
}

/// Module names of one kernel, `-` folded to `_`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModuleIndex {
    builtin: HashSet<String>,
    dep: HashMap<String, Vec<String>>,
    /// Modules the DKMS tree records as installed for this kernel.
    dkms: HashSet<String>,
}

impl ModuleIndex {
    /// Parses `modules.dep` and `modules.builtin` of kernel `release`.
    /// Paths are kept relative to the kernel folder; an absolute path of
    /// that kernel (`/usr/lib/modules/<release>/...`) is made relative, any
    /// other absolute path stays absolute and so counts as outside the tree.
    pub fn parse(release: &str, modules_dep: &str, modules_builtin: &str) -> Self {
        let mut index = Self::default();
        for line in modules_builtin.lines() {
            // A line outside the tree is never `BuiltIn`.
            let path = line.trim();
            if !is_in_tree(path) {
                continue;
            }
            if let Some(name) = module_stem(path) {
                index.builtin.insert(name);
            }
        }
        for line in modules_dep.lines() {
            let Some((path, _deps)) = line.split_once(':') else {
                continue;
            };
            let path = relative_to_kernel(release, path.trim());
            if let Some(name) = module_stem(&path) {
                index.dep.entry(name).or_default().push(path);
            }
        }
        index
    }

    /// Where `module` resolves: `modules.builtin` first, then
    /// `modules.dep`. Any copy outside `kernel/` wins over an in-tree one.
    pub fn locate(&self, module: &ModuleName) -> ModuleLocation {
        if self.builtin.contains(module.as_str()) {
            return ModuleLocation::BuiltIn;
        }
        if let Some(path) = self.external_copy(module) {
            return ModuleLocation::OutOfTree(path.to_string());
        }
        match self.dep.get(module.as_str()).and_then(|p| p.first()) {
            Some(path) => ModuleLocation::InTree(path.clone()),
            None => ModuleLocation::Missing,
        }
    }

    /// The DKMS copy of `module` in `modules.dep`, if any: the first path
    /// outside `kernel/`; else, when the DKMS tree records the module as
    /// installed for this kernel, its first path under `kernel/` (DKMS
    /// installs in place when it does not know the distribution). A copy
    /// under `kernel/` with no such record is the kernel's own.
    pub fn external_copy(&self, module: &ModuleName) -> Option<&str> {
        let paths = self.dep.get(module.as_str())?;
        paths
            .iter()
            .find(|p| !is_in_tree(p))
            .or_else(|| {
                if self.dkms.contains(module.as_str()) {
                    paths.first()
                } else {
                    None
                }
            })
            .map(String::as_str)
    }

    /// This index with the modules the DKMS tree records for its kernel.
    fn with_dkms(mut self, installed: HashSet<String>) -> Self {
        self.dkms = installed;
        self
    }
}

/// A path is in the kernel tree only when it is relative, its first part is
/// exactly `kernel`, at least one part follows, and no part is `..`, `.` or
/// empty, with no control character. Nothing is normalised: a path that
/// would need resolving is outside the tree.
fn is_in_tree(path: &str) -> bool {
    if path.chars().any(char::is_control) {
        return false;
    }
    let mut parts = path.split('/');
    if parts.next() != Some("kernel") {
        return false;
    }
    let mut rest = parts.peekable();
    rest.peek().is_some() && rest.all(|part| !matches!(part, "" | "." | ".."))
}

fn relative_to_kernel(release: &str, path: &str) -> String {
    for prefix in ["/usr/lib/modules/", "/lib/modules/"] {
        if let Some(rest) = path
            .strip_prefix(prefix)
            .and_then(|p| p.strip_prefix(release))
            .and_then(|p| p.strip_prefix('/'))
        {
            return rest.to_string();
        }
    }
    path.to_string()
}

/// Module name of a `.ko` path (`.ko`, `.ko.zst`, `.ko.xz`, `.ko.gz`),
/// `-` folded to `_`. `None` for anything else.
fn module_stem(path: &str) -> Option<String> {
    let file = path.rsplit('/').next()?;
    let stem = [".ko", ".ko.zst", ".ko.xz", ".ko.gz"]
        .iter()
        .find_map(|ext| file.strip_suffix(ext))?;
    if stem.is_empty() {
        return None;
    }
    Some(stem.replace('-', "_"))
}

/// One installed kernel that can boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootKernel {
    /// Folder name under `/usr/lib/modules`.
    pub release: String,
    /// `None` when the release name does not start with a version.
    pub version: Option<KernelVersion>,
    /// The module index, or why it could not be read.
    pub modules: Result<ModuleIndex, String>,
}

/// What a droplet check needs to know about the installed system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemFacts {
    /// Bootable kernels, newest first, or why they could not be read (a
    /// cap of [`MAX_BOOT_KERNELS`], [`MAX_MODULES_DIR_ENTRIES`] or
    /// [`MAX_MODULE_INDEX_BYTES_PER_RUN`] passed: nothing is kept then).
    pub kernels: Result<Vec<BootKernel>, String>,
    /// Installed package names, or why they could not be read.
    pub packages: Result<BTreeSet<String>, String>,
    /// Entries skipped while reading (shown, never fatal): at most
    /// [`MAX_NOTES`], then one line that counts the rest.
    pub notes: Vec<String>,
}

impl SystemFacts {
    /// Reads kernels and installed packages under `root` (`/` on a running
    /// system, a test tree otherwise). Never fails: what cannot be read is
    /// kept as an error that blocks the droplets needing it.
    pub fn read(root: &Path) -> Self {
        let mut notes = Notes::default();
        let kernels = read_boot_kernels(&root.join(MODULES_DIR), &root.join(DKMS_DIR), &mut notes);
        let packages = read_installed_packages(&root.join(PACMAN_LOCAL_DIR), &mut notes);
        Self {
            kernels,
            packages,
            notes: notes.into_lines(),
        }
    }

    /// Newest bootable kernel by version, for messages.
    fn newest_release(&self) -> Option<&str> {
        self.kernels
            .as_ref()
            .ok()?
            .iter()
            .filter(|k| k.version.is_some())
            .max_by(|a, b| a.version.cmp(&b.version))
            .map(|k| k.release.as_str())
    }
}

fn valid_release(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= KERNEL_RELEASE_MAX_LEN
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

/// Notes kept while reading: at most [`MAX_NOTES`], the rest counted.
#[derive(Debug, Default)]
struct Notes {
    lines: Vec<String>,
    more: usize,
}

impl Notes {
    fn push(&mut self, note: String) {
        if self.lines.len() < MAX_NOTES {
            self.lines.push(note);
        } else {
            self.more = self.more.saturating_add(1);
        }
    }

    /// The kept notes, then one line counting the rest, if any.
    fn into_lines(mut self) -> Vec<String> {
        if self.more > 0 {
            self.lines
                .push(format!("skipped entries not listed: {}", self.more));
        }
        self.lines
    }
}

/// Bootable kernels under `dir`, or one error when a per-run cap is
/// passed: more than [`MAX_MODULES_DIR_ENTRIES`] entries, more
/// than [`MAX_BOOT_KERNELS`] bootable kernels, or index sizes over
/// [`MAX_MODULE_INDEX_BYTES_PER_RUN`] in all. Every index is opened and
/// sized before any is read; nothing is kept from a run that fails. The
/// DKMS tree `dkms_dir` adds to each index what DKMS installed for its
/// kernel; it never fails the read (see [`read_dkms_installed`]).
fn read_boot_kernels(
    dir: &Path,
    dkms_dir: &Path,
    notes: &mut Notes,
) -> Result<Vec<BootKernel>, String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: not readable: {e}", dir.display())),
    };

    let mut kernel_dirs = Vec::new();
    for (seen, entry) in entries.enumerate() {
        if seen >= MAX_MODULES_DIR_ENTRIES {
            return Err(format!(
                "{}: more than {MAX_MODULES_DIR_ENTRIES} entries, no kernel read",
                dir.display()
            ));
        }
        let Ok(entry) = entry else { continue };
        let Some(release) = entry.file_name().to_str().map(str::to_string) else {
            notes.push(format!(
                "{}: kernel folder name not UTF-8, skipped",
                dir.display()
            ));
            continue;
        };
        if !valid_release(&release) {
            notes.push(format!(
                "{}: kernel folder name {:?} not valid, skipped",
                dir.display(),
                release
            ));
            continue;
        }
        let path = entry.path();
        // Links are never followed: a linked kernel folder is not bootable.
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let bootable = fs::symlink_metadata(path.join(KERNEL_IMAGE))
            .map(|m| m.is_file())
            .unwrap_or(false);
        if !bootable {
            continue;
        }
        kernel_dirs.push((release, path));
        if kernel_dirs.len() > MAX_BOOT_KERNELS {
            return Err(format!(
                "{}: more than {MAX_BOOT_KERNELS} bootable kernels, no index read",
                dir.display()
            ));
        }
    }

    let over_budget = || {
        format!(
            "{}: module indexes larger than {MAX_MODULE_INDEX_BYTES_PER_RUN} bytes in all, \
             no index kept",
            dir.display()
        )
    };
    let mut opened = Vec::with_capacity(kernel_dirs.len());
    let mut total: u64 = 0;
    for (release, path) in kernel_dirs {
        let index = OpenIndex::open(&path);
        if let Ok(index) = &index {
            total = total.saturating_add(index.len());
        }
        opened.push((release, index));
    }
    if total > MAX_MODULE_INDEX_BYTES_PER_RUN {
        return Err(over_budget());
    }

    let mut budget = MAX_MODULE_INDEX_BYTES_PER_RUN;
    let mut kernels = Vec::with_capacity(opened.len());
    for (release, index) in opened {
        let modules = match index.map(|index| index.read(&release, &mut budget)) {
            Ok(Ok(modules)) => Ok(modules.with_dkms(read_dkms_installed(dkms_dir, &release))),
            Ok(Err(IndexError::OverBudget)) => return Err(over_budget()),
            Ok(Err(IndexError::File(error))) | Err(error) => Err(error),
        };
        kernels.push(BootKernel {
            version: KernelVersion::from_release(&release),
            release,
            modules,
        });
    }
    kernels.sort_by(|a, b| {
        b.version
            .cmp(&a.version)
            .then_with(|| a.release.cmp(&b.release))
    });
    Ok(kernels)
}

/// Names of the modules the DKMS tree `dir` records as installed for kernel
/// `release`, `-` folded to `_`; empty when the tree cannot be read as
/// described in [`dkms_installed`]. Never an error: DKMS is only a second
/// witness, and `modules.dep` alone speaks without it.
fn read_dkms_installed(dir: &Path, release: &str) -> HashSet<String> {
    dkms_installed(dir, release).unwrap_or_default()
}

/// The reading behind [`read_dkms_installed`], following `dkms` 3.4.5
/// (`do_install`, `_is_module_installed`): `<dir>/<unit>/kernel-<release>-<arch>`
/// is a link, read as text and never followed, to exactly
/// `<version>/<release>/<arch>`, the folder `<dir>/<unit>/<version>/<release>/<arch>/`
/// holds a `module/` folder, and the names of the `.ko`, `.ko.zst`, `.ko.xz`
/// and `.ko.gz` files in it are the modules. Every folder on the way must be
/// a real folder, not a link. `None` when `dir` is not a real folder, cannot
/// be listed, or a cap is passed ([`MAX_DKMS_UNITS`], [`MAX_DKMS_UNIT_ENTRIES`],
/// [`MAX_DKMS_MODULE_FILES`]); a unit or record that does not fit the layout
/// is skipped.
fn dkms_installed(dir: &Path, release: &str) -> Option<HashSet<String>> {
    if !is_real_dir(dir) {
        return None;
    }
    let link_prefix = format!("kernel-{release}-");
    let mut installed = HashSet::new();
    for (seen, unit) in fs::read_dir(dir).ok()?.enumerate() {
        if seen >= MAX_DKMS_UNITS {
            return None;
        }
        let Ok(unit) = unit else { continue };
        if !unit.file_name().to_str().is_some_and(dkms_name_ok) {
            continue;
        }
        let unit_dir = unit.path();
        if !is_real_dir(&unit_dir) {
            continue;
        }
        for (seen, entry) in fs::read_dir(&unit_dir).ok()?.enumerate() {
            if seen >= MAX_DKMS_UNIT_ENTRIES {
                return None;
            }
            let Ok(entry) = entry else { continue };
            let file_name = entry.file_name();
            let Some(arch) = file_name
                .to_str()
                .and_then(|name| name.strip_prefix(link_prefix.as_str()))
                .filter(|arch| dkms_arch_ok(arch))
            else {
                continue;
            };
            let Some(version) = dkms_link_version(&entry.path(), release, arch) else {
                continue;
            };
            let Some(module_dir) =
                real_subdir(&unit_dir, &[version.as_str(), release, arch, "module"])
            else {
                continue;
            };
            for (seen, file) in fs::read_dir(&module_dir).ok()?.enumerate() {
                if seen >= MAX_DKMS_MODULE_FILES {
                    return None;
                }
                let Ok(file) = file else { continue };
                let is_file = fs::symlink_metadata(file.path())
                    .map(|m| m.is_file())
                    .unwrap_or(false);
                if let Some(name) = file.file_name().to_str().filter(|_| is_file) {
                    if let Some(stem) = module_stem(name) {
                        installed.insert(stem);
                    }
                }
            }
        }
    }
    Some(installed)
}

/// The version a `kernel-<release>-<arch>` link names: its text must be
/// `<version>/<release>/<arch>` exactly, as `dkms` writes it, with a plain
/// version name (an absolute path, `..` or any other shape gives `None`).
fn dkms_link_version(link: &Path, release: &str, arch: &str) -> Option<String> {
    if !fs::symlink_metadata(link).ok()?.file_type().is_symlink() {
        return None;
    }
    let target = fs::read_link(link).ok()?;
    let mut parts = target.to_str()?.split('/');
    let (version, kernel, target_arch) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || kernel != release || target_arch != arch {
        return None;
    }
    dkms_name_ok(version).then(|| version.to_string())
}

/// `base` followed by `parts`, when every folder on the way is a real
/// folder and not a link.
fn real_subdir(base: &Path, parts: &[&str]) -> Option<PathBuf> {
    let mut folder = base.to_path_buf();
    for part in parts {
        folder.push(part);
        if !is_real_dir(&folder) {
            return None;
        }
    }
    Some(folder)
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_dir())
        .unwrap_or(false)
}

/// A DKMS unit or version folder name: at most [`DKMS_NAME_MAX_LEN`] bytes
/// of ASCII letters, digits and `._+~:-`, not starting with a dot.
fn dkms_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= DKMS_NAME_MAX_LEN
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+~:-".contains(&b))
}

/// An architecture name: ASCII lowercase letters, digits and `_`, so it
/// never holds the `-` that ends a `kernel-<release>-<arch>` link name.
fn dkms_arch_ok(arch: &str) -> bool {
    !arch.is_empty()
        && arch.len() <= DKMS_NAME_MAX_LEN
        && arch
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Why an opened index could not be read.
#[derive(Debug)]
enum IndexError {
    /// Reading it would pass the run's budget (the file grew after it was
    /// sized): the kernel facts are one error.
    OverBudget,
    /// This file only: its kernel's index is unreadable.
    File(String),
}

/// `modules.dep` and `modules.builtin` of one kernel, opened and sized,
/// not read yet.
#[derive(Debug)]
struct OpenIndex {
    dep: (File, u64),
    builtin: (File, u64),
}

impl OpenIndex {
    fn open(kernel_dir: &Path) -> Result<Self, String> {
        let dep = open_bounded(&kernel_dir.join("modules.dep"), MAX_MODULES_DEP_BYTES)
            .map_err(|e| format!("modules.dep: {e}"))?;
        let builtin = open_bounded(
            &kernel_dir.join("modules.builtin"),
            MAX_MODULES_BUILTIN_BYTES,
        )
        .map_err(|e| format!("modules.builtin: {e}"))?;
        Ok(Self { dep, builtin })
    }

    /// Both sizes, as `fstat` gave them.
    fn len(&self) -> u64 {
        self.dep.1.saturating_add(self.builtin.1)
    }

    /// Reads both files, never more than `budget` bytes in all, which it
    /// lowers by what it read.
    fn read(self, release: &str, budget: &mut u64) -> Result<ModuleIndex, IndexError> {
        let dep = read_open(self.dep.0, "modules.dep", MAX_MODULES_DEP_BYTES, budget)?;
        let builtin = read_open(
            self.builtin.0,
            "modules.builtin",
            MAX_MODULES_BUILTIN_BYTES,
            budget,
        )?;
        Ok(ModuleIndex::parse(release, &dep, &builtin))
    }
}

/// Opens a regular file without following a link and checks its size
/// against `max` on the opened file; nothing is read.
pub(crate) fn open_bounded(path: &Path, max: u64) -> io::Result<(File, u64)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if meta.len() > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("larger than {max} bytes"),
        ));
    }
    Ok((file, meta.len()))
}

/// Reads at most `max` bytes of `file` and never more than `budget`, which
/// it lowers by what it read; then UTF-8.
fn read_open(file: File, name: &str, max: u64, budget: &mut u64) -> Result<String, IndexError> {
    let limit = max.min(*budget);
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| IndexError::File(format!("{name}: {e}")))?;
    let read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if read > limit {
        return Err(if limit < max {
            IndexError::OverBudget
        } else {
            IndexError::File(format!("{name}: larger than {max} bytes"))
        });
    }
    *budget = budget.saturating_sub(read);
    String::from_utf8(bytes).map_err(|_| IndexError::File(format!("{name}: not UTF-8")))
}

/// Installed package names under `root` (`/` on a running system), read
/// from the pacman local database with the same rule and cap as
/// [`SystemFacts::read`], without starting any program.
pub fn installed_packages(root: &Path) -> Result<BTreeSet<String>, String> {
    read_installed_packages(&root.join(PACMAN_LOCAL_DIR), &mut Notes::default())
}

/// Installed package names from the pacman local database: one folder
/// `<name>-<pkgver>-<pkgrel>` per package (neither `pkgver` nor `pkgrel`
/// holds a `-`). Folder names only are read. More than
/// [`MAX_PACMAN_LOCAL_ENTRIES`] entries make the whole read an error.
fn read_installed_packages(dir: &Path, notes: &mut Notes) -> Result<BTreeSet<String>, String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut names = BTreeSet::new();
    for (seen, entry) in entries.enumerate() {
        if seen >= MAX_PACMAN_LOCAL_ENTRIES {
            return Err(format!(
                "{}: more than {MAX_PACMAN_LOCAL_ENTRIES} entries, none kept",
                dir.display()
            ));
        }
        let Ok(entry) = entry else { continue };
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let file_name = entry.file_name();
        let parsed = file_name
            .to_str()
            .and_then(|folder| {
                let mut parts = folder.rsplitn(3, '-');
                let (_rel, _ver, name) = (parts.next()?, parts.next()?, parts.next()?);
                Some(name.to_string())
            })
            .and_then(|name| PackageName::new(name).ok());
        match parsed {
            Some(name) => {
                names.insert(name.as_str().to_string());
            }
            None => notes.push(format!(
                "{}: package folder {:?} not understood, skipped",
                dir.display(),
                file_name
            )),
        }
    }
    Ok(names)
}

/// Why a droplet that matches the hardware cannot be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockReason {
    /// Modules are checked but no kernel can boot.
    NoBootKernel,
    /// The bootable kernels could not be read (a per-run cap was passed):
    /// no kernel check, `min` or modules, can pass.
    KernelsUnreadable { error: String },
    /// `modules.dep` or `modules.builtin` of this kernel could not be read.
    ModuleIndexUnreadable { kernel: String, error: String },
    /// The module resolves to a copy outside the kernel tree.
    ModuleMasked {
        kernel: String,
        module: ModuleName,
        path: String,
    },
    /// The module is neither built in nor in `modules.dep`.
    ModuleMissing { kernel: String, module: ModuleName },
    /// A copy of this module lives outside the kernel tree.
    ExternalModule {
        kernel: String,
        module: ModuleName,
        path: String,
    },
    /// A package listed in `packages.absent` is installed.
    PackagePresent { name: PackageName },
    /// The installed packages could not be read.
    PackagesUnreadable { error: String },
    /// System updates are pending and installing the droplet would run
    /// `pacman -S`: a partial upgrade is never made.
    SystemUpdateNeeded,
}

impl BlockReason {
    /// What to do about it. The engine never does it itself.
    pub fn remedy(&self) -> Option<&'static str> {
        match self {
            Self::ModuleMasked { .. } | Self::ExternalModule { .. } => Some(
                "a module copy outside the kernel tree (DKMS or a package) wins over the \
                 kernel's own; remove it in a root step outside the engine: stop DKMS from \
                 building it (/etc/dkms/<unit>.conf with BUILD_EXCLUSIVE_KERNEL), remove the \
                 built copy, run depmod, or uninstall the package that ships it",
            ),
            Self::ModuleMissing { .. } => {
                Some("this kernel does not ship the module: boot a kernel that has it")
            }
            Self::PackagePresent { .. } => {
                Some("uninstall this package first; the engine never removes it")
            }
            Self::SystemUpdateNeeded => Some("update the system first; the engine never does it"),
            Self::NoBootKernel
            | Self::KernelsUnreadable { .. }
            | Self::ModuleIndexUnreadable { .. }
            | Self::PackagesUnreadable { .. } => None,
        }
    }
}

impl fmt::Display for BlockReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoBootKernel => write!(f, "no bootable kernel found to check modules on"),
            Self::KernelsUnreadable { error } => {
                write!(f, "bootable kernels not readable: {error}")
            }
            Self::ModuleIndexUnreadable { kernel, error } => {
                write!(f, "kernel {kernel}: module index not readable: {error}")
            }
            Self::ModuleMasked {
                kernel,
                module,
                path,
            } => write!(
                f,
                "kernel {kernel}: module {module} resolves outside the kernel tree ({path})"
            ),
            Self::ModuleMissing { kernel, module } => {
                write!(f, "kernel {kernel}: module {module} not found")
            }
            Self::ExternalModule {
                kernel,
                module,
                path,
            } => write!(
                f,
                "kernel {kernel}: module {module} has a copy outside the kernel tree ({path})"
            ),
            Self::PackagePresent { name } => {
                write!(f, "package {name} is installed and must be absent")
            }
            Self::PackagesUnreadable { error } => {
                write!(f, "installed packages not readable: {error}")
            }
            Self::SystemUpdateNeeded => write!(
                f,
                "system updates are pending: the system must be updated before packages are \
                 installed"
            ),
        }
    }
}

/// What pacman says about system updates waiting in the sync databases
/// already on disk. It is a value the caller asks for once and passes down,
/// so that nothing in the planning code starts a process and tests can say
/// any answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemUpdates {
    /// At least one package has a newer version waiting, not held back.
    Pending,
    /// Nothing is waiting, or every package waiting is held back.
    UpToDate,
    /// pacman could not say: it did not start, was killed, or answered in
    /// a way that means nothing.
    Unknown,
}

impl SystemUpdates {
    /// The answer of the listing of updates, from pacman's exit `code`
    /// (`None` when a signal ended it) and its standard output `listing`.
    /// That listing reads the sync databases already on disk, so it never
    /// reaches the network, and pacman exits 1 when it has nothing to list.
    /// A line that ends with `[ignored]` is a package the person chose to
    /// hold, so it does not count. A code and a listing that disagree (no
    /// line with exit 0, a line with exit 1) are not understood, so they
    /// are `Unknown`.
    pub fn from_query(code: Option<i32>, listing: &str) -> Self {
        let mut counted = 0usize;
        let mut ignored = 0usize;
        for line in listing.lines().map(str::trim_end) {
            if line.is_empty() {
                continue;
            }
            if line.ends_with("[ignored]") {
                ignored += 1;
            } else {
                counted += 1;
            }
        }
        match (code, counted, ignored) {
            (Some(0), 1.., _) => Self::Pending,
            (Some(0 | 1), 0, 1..) | (Some(1), 0, 0) => Self::UpToDate,
            _ => Self::Unknown,
        }
    }
}

/// Outcome of the system checks of one droplet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemVerdict {
    /// Every check passes (or the droplet asks for none).
    Ok,
    /// No bootable kernel is at least `min`. `newest` is the newest
    /// bootable kernel, if any.
    KernelTooOld {
        newest: Option<String>,
        min: KernelVersion,
    },
    /// Matches, but cannot be applied: one line per reason.
    Blocked(Vec<BlockReason>),
}

/// The bootable kernels the module checks of `droplet` run on: those that
/// meet `conditions.kernel.min` (every one without `min`). Empty when the
/// kernel facts are an error.
pub fn eligible_kernels<'a>(droplet: &Droplet, facts: &'a SystemFacts) -> Vec<&'a BootKernel> {
    let min = droplet.kernel_min();
    let Ok(kernels) = &facts.kernels else {
        return Vec::new();
    };
    kernels
        .iter()
        .filter(|k| match min {
            None => true,
            Some(min) => k.version.as_ref().is_some_and(|v| v >= min),
        })
        .collect()
}

/// Runs the checks `droplet` asks for on `facts`. Reads nothing itself.
pub fn check(droplet: &Droplet, facts: &SystemFacts) -> SystemVerdict {
    let min = droplet.kernel_min();
    let modules = droplet.kernel.as_ref().filter(|k| !k.is_empty());
    let eligible = eligible_kernels(droplet, facts);
    let mut reasons = Vec::new();

    if let Err(error) = &facts.kernels {
        // Fail closed: with no kernel facts, neither `min` nor a module
        // check can pass.
        if min.is_some() || modules.is_some() {
            reasons.push(BlockReason::KernelsUnreadable {
                error: error.clone(),
            });
        }
    } else if let Some(min) = min {
        if eligible.is_empty() {
            return SystemVerdict::KernelTooOld {
                newest: facts.newest_release().map(str::to_string),
                min: min.clone(),
            };
        }
    }

    if let Some(spec) = modules.filter(|_| facts.kernels.is_ok()) {
        if eligible.is_empty() {
            reasons.push(BlockReason::NoBootKernel);
        }
        for kernel in &eligible {
            let index = match &kernel.modules {
                Ok(index) => index,
                Err(error) => {
                    reasons.push(BlockReason::ModuleIndexUnreadable {
                        kernel: kernel.release.clone(),
                        error: error.clone(),
                    });
                    continue;
                }
            };
            for module in &spec.modules_in_tree {
                match index.locate(module) {
                    ModuleLocation::BuiltIn | ModuleLocation::InTree(_) => {}
                    ModuleLocation::OutOfTree(path) => reasons.push(BlockReason::ModuleMasked {
                        kernel: kernel.release.clone(),
                        module: module.clone(),
                        path,
                    }),
                    ModuleLocation::Missing => reasons.push(BlockReason::ModuleMissing {
                        kernel: kernel.release.clone(),
                        module: module.clone(),
                    }),
                }
            }
            for module in &spec.modules_not_external {
                if let Some(path) = index.external_copy(module) {
                    reasons.push(BlockReason::ExternalModule {
                        kernel: kernel.release.clone(),
                        module: module.clone(),
                        path: path.to_string(),
                    });
                }
            }
        }
    }

    if !droplet.packages.absent.is_empty() {
        match &facts.packages {
            Err(error) => reasons.push(BlockReason::PackagesUnreadable {
                error: error.clone(),
            }),
            Ok(installed) => {
                for name in &droplet.packages.absent {
                    if installed.contains(name.as_str()) {
                        reasons.push(BlockReason::PackagePresent { name: name.clone() });
                    }
                }
            }
        }
    }

    if reasons.is_empty() {
        SystemVerdict::Ok
    } else {
        SystemVerdict::Blocked(reasons)
    }
}

/// `kernel.dkms_built` series check: `Some(detail)` when the
/// installed kernels are readable and none of the bootable ones is of
/// `spec.series`, so the DKMS package has nothing to build for. Another
/// failure (unreadable kernels) is `None`: it is not this case. Run before
/// pacman, and again after it by [`check_dkms_built`].
pub fn series_not_covered(spec: &DkmsBuilt, facts: &SystemFacts) -> Option<String> {
    let kernels = facts.kernels.as_ref().ok()?;
    let covered = kernels.iter().any(|k| {
        k.version
            .as_ref()
            .is_some_and(|v| v.in_series(&spec.series))
    });
    if covered {
        return None;
    }
    let bootable: Vec<&str> = kernels.iter().map(|k| k.release.as_str()).collect();
    Some(format!(
        "no bootable kernel is of series {} (bootable: {})",
        spec.series.as_str(),
        if bootable.is_empty() {
            "none".to_string()
        } else {
            bootable.join(", ")
        }
    ))
}

/// `kernel.dkms_built`, run by the install once the droplet's packages are
/// in: every bootable kernel of `spec.series` must hold a DKMS copy of
/// each module in its `modules.dep`: outside `kernel/` (DKMS installs under
/// `updates/dkms/` where it knows the distribution), or under `kernel/`
/// with the DKMS tree recording the module as installed for that kernel
/// (DKMS installs in place where it does not); see
/// [`ModuleIndex::external_copy`]. At least one bootable kernel must be of
/// that series. A bootable kernel of another series is not checked: the DKMS
/// package does not build for it. The running kernel is never asked, so a
/// kernel updated in the same session is checked and the old one is not.
/// `Ok` lists the kernels checked; `Err` says what is missing, on one
/// line. Reads nothing itself.
pub fn check_dkms_built(spec: &DkmsBuilt, facts: &SystemFacts) -> Result<Vec<String>, String> {
    let kernels = facts
        .kernels
        .as_ref()
        .map_err(|error| format!("the installed kernels could not be read ({error})"))?;
    let in_series: Vec<&BootKernel> = kernels
        .iter()
        .filter(|k| {
            k.version
                .as_ref()
                .is_some_and(|v| v.in_series(&spec.series))
        })
        .collect();
    if let Some(detail) = series_not_covered(spec, facts) {
        return Err(detail);
    }
    let mut missing = Vec::new();
    for kernel in &in_series {
        match &kernel.modules {
            Err(error) => missing.push(format!(
                "kernel {}: its module index could not be read ({error})",
                kernel.release
            )),
            Ok(index) => {
                let absent: Vec<String> = spec
                    .modules
                    .iter()
                    .filter(|m| index.external_copy(m).is_none())
                    .map(|m| m.to_string())
                    .collect();
                if !absent.is_empty() {
                    missing.push(format!(
                        "kernel {}: {} not built",
                        kernel.release,
                        absent.join(", ")
                    ));
                }
            }
        }
    }
    if missing.is_empty() {
        Ok(in_series.iter().map(|k| k.release.clone()).collect())
    } else {
        Err(missing.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use tempfile::TempDir;

    /// Test folders live under the build's target folder, never in /tmp
    /// nor in the source tree.
    fn scratch() -> TempDir {
        crate::test_dirs::scratch("system-")
    }

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/fixtures")
            .join(name)
    }

    /// A kernel folder under `root`; `vmlinuz` only when `bootable`.
    fn kernel(root: &Path, release: &str, bootable: bool, dep: &str, builtin: &str) -> PathBuf {
        let dir = root.join(MODULES_DIR).join(release);
        fs::create_dir_all(&dir).unwrap();
        if bootable {
            fs::write(dir.join(KERNEL_IMAGE), "").unwrap();
        }
        fs::write(dir.join("modules.dep"), dep).unwrap();
        fs::write(dir.join("modules.builtin"), builtin).unwrap();
        dir
    }

    /// A pacman local database holding `folders`.
    fn packages(root: &Path, folders: &[&str]) {
        let dir = root.join(PACMAN_LOCAL_DIR);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("ALPM_DB_VERSION"), "9\n").unwrap();
        for folder in folders {
            fs::create_dir_all(dir.join(folder)).unwrap();
            fs::write(dir.join(folder).join("desc"), "").unwrap();
        }
    }

    fn droplet(tail: &str) -> Droplet {
        let yaml = format!(
            "name: cam\nversion: 1\ndescription: \"test\"\n\
             selectors:\n  - type: acpi\n    hid: OVTI08F4\n{tail}"
        );
        Droplet::from_yaml_str(&yaml, Path::new("droplet.yaml")).unwrap()
    }

    fn module(name: &str) -> ModuleName {
        ModuleName::new(name.to_string()).unwrap()
    }

    /// The bootable kernels read, which must not be an error.
    fn boot(facts: &SystemFacts) -> &[BootKernel] {
        facts.kernels.as_ref().unwrap()
    }

    const IN_TREE_DEP: &str = "\
kernel/drivers/media/i2c/ov08x40.ko.zst: kernel/drivers/media/v4l2-core/v4l2-fwnode.ko.zst
kernel/drivers/usb/misc/usbio.ko.zst:
kernel/drivers/gpio/gpio-usbio.ko.zst: kernel/drivers/usb/misc/usbio.ko.zst
kernel/drivers/i2c/busses/i2c-usbio.ko.zst: kernel/drivers/usb/misc/usbio.ko.zst
";

    const DKMS_DEP: &str = "\
updates/dkms/ov08x40.ko.zst: kernel/drivers/media/v4l2-core/v4l2-fwnode.ko.zst
updates/dkms/usbio.ko.zst:
updates/dkms/gpio-usbio.ko.zst: updates/dkms/usbio.ko.zst
updates/dkms/i2c-usbio.ko.zst: updates/dkms/usbio.ko.zst
updates/dkms/intel-ipu6-psys.ko.zst: kernel/drivers/media/pci/intel/ipu6/intel-ipu6.ko.zst
";

    const CAMERA: &str = "kernel:\n  modules_in_tree: [ov08x40, usbio, gpio_usbio, i2c_usbio]\n\
                          \x20 modules_not_external: [intel_ipu6_psys]\n";

    const DKMS_BUILT: &str = "kernel:\n  dkms_built:\n    series: \"7.3\"\n    modules: [hm1092]\n";
    const HM1092_DKMS: &str =
        "updates/dkms/hm1092.ko.zst: kernel/drivers/media/v4l2-core/v4l2-fwnode.ko.zst\n";
    const HM1092_IN_TREE: &str = "kernel/drivers/media/i2c/hm1092.ko.zst:\n";

    fn built_spec() -> DkmsBuilt {
        droplet(DKMS_BUILT).kernel.unwrap().dkms_built.unwrap()
    }

    // Cases 1 and 2: built on the one bootable 7.3 kernel. A 6.x
    // kernel without it, and a 7.3 folder with no vmlinuz (the running
    // kernel after an update), are not asked.
    #[test]
    fn test_dkms_built_on_every_series_kernel() {
        let tmp = scratch();
        kernel(tmp.path(), "7.3.6-arch1-2", true, HM1092_DKMS, "");
        kernel(tmp.path(), "6.18.9-1-lts", true, IN_TREE_DEP, "");
        kernel(tmp.path(), "7.3.4-arch1-2", false, "", "");
        let facts = SystemFacts::read(tmp.path());
        assert_eq!(
            check_dkms_built(&built_spec(), &facts),
            Ok(vec!["7.3.6-arch1-2".to_string()])
        );
    }

    // Case 3: not built on one 7.3 kernel (no headers for it), an
    // in-tree copy only, no 7.3 kernel, no kernel, kernels unreadable:
    // each fails, and the message names the kernel.
    #[test]
    fn test_dkms_not_built_fails_with_the_kernel() {
        let spec = built_spec();
        let tmp = scratch();
        kernel(tmp.path(), "7.3.6-arch1-2", true, HM1092_DKMS, "");
        kernel(tmp.path(), "7.3.7-zen1-1-zen", true, IN_TREE_DEP, "");
        assert_eq!(
            check_dkms_built(&spec, &SystemFacts::read(tmp.path())),
            Err("kernel 7.3.7-zen1-1-zen: hm1092 not built".to_string())
        );
        assert_eq!(
            check_dkms_built(&spec, &facts_of("7.3.6-arch1-2", HM1092_IN_TREE, "")),
            Err("kernel 7.3.6-arch1-2: hm1092 not built".to_string())
        );
        assert_eq!(
            check_dkms_built(&spec, &facts_of("7.4.1-arch1-1", HM1092_DKMS, "")),
            Err("no bootable kernel is of series 7.3 (bootable: 7.4.1-arch1-1)".to_string())
        );
        let empty = scratch();
        assert_eq!(
            check_dkms_built(&spec, &SystemFacts::read(empty.path())),
            Err("no bootable kernel is of series 7.3 (bootable: none)".to_string())
        );
        let unreadable = SystemFacts {
            kernels: Err("too many kernels".to_string()),
            packages: Ok(BTreeSet::new()),
            notes: Vec::new(),
        };
        assert_eq!(
            check_dkms_built(&spec, &unreadable),
            Err("the installed kernels could not be read (too many kernels)".to_string())
        );
    }

    // The series check before pacman: only a kernel of another
    // series (or none) is "not covered"; a covered kernel next to another
    // series, or unreadable kernels, is not.
    #[test]
    fn test_series_not_covered_only_without_a_kernel_of_the_series() {
        let spec = built_spec();
        let uncovered = |release: &str| series_not_covered(&spec, &facts_of(release, "", ""));
        assert_eq!(
            uncovered("7.4.1-arch1-1"),
            Some("no bootable kernel is of series 7.3 (bootable: 7.4.1-arch1-1)".to_string())
        );
        assert_eq!(uncovered("7.3.6-arch1-2"), None);
        let tmp = scratch();
        kernel(tmp.path(), "7.3.6-arch1-2", true, "", "");
        kernel(tmp.path(), "7.4.1-arch1-1", true, "", "");
        assert_eq!(
            series_not_covered(&spec, &SystemFacts::read(tmp.path())),
            None
        );
        let empty = scratch();
        assert_eq!(
            series_not_covered(&spec, &SystemFacts::read(empty.path())),
            Some("no bootable kernel is of series 7.3 (bootable: none)".to_string())
        );
        let unreadable = SystemFacts {
            kernels: Err("too many kernels".to_string()),
            packages: Ok(BTreeSet::new()),
            notes: Vec::new(),
        };
        assert_eq!(series_not_covered(&spec, &unreadable), None);
    }

    // Only the kernel folder with a vmlinuz counts
    #[test]
    fn test_only_kernels_with_vmlinuz_count() {
        let tmp = scratch();
        kernel(tmp.path(), "7.3.0-1-test", true, IN_TREE_DEP, "");
        // Not bootable, and every module masked: must not matter.
        kernel(tmp.path(), "7.4.0-1-test", false, DKMS_DEP, "");

        let facts = SystemFacts::read(tmp.path());
        let releases: Vec<_> = boot(&facts).iter().map(|k| k.release.as_str()).collect();
        assert_eq!(releases, ["7.3.0-1-test"]);
        assert_eq!(check(&droplet(CAMERA), &facts), SystemVerdict::Ok);

        // `min` is not met by the folder without vmlinuz either.
        let newer = droplet("conditions:\n  kernel:\n    min: \"7.4\"\n");
        assert_eq!(
            check(&newer, &facts),
            SystemVerdict::KernelTooOld {
                newest: Some("7.3.0-1-test".to_string()),
                min: KernelVersion::new("7.4".to_string()).unwrap(),
            }
        );
    }

    // On the static fixture: its old kernel has no vmlinuz
    #[test]
    fn test_sysroot_fixture_has_one_boot_kernel() {
        let facts = SystemFacts::read(&fixture("sysfs-ipu6"));
        let releases: Vec<_> = boot(&facts).iter().map(|k| k.release.as_str()).collect();
        assert_eq!(releases, ["7.3.0-1-test"]);
        assert!(boot(&facts)[0].modules.is_ok());
        assert!(facts.notes.is_empty(), "{:?}", facts.notes);
        let installed = facts.packages.as_ref().unwrap();
        assert!(installed.contains("libcamera"));
        assert!(!installed.contains("example-camera-dkms"));
    }

    // A DKMS copy under updates/ masks the in-tree module
    #[test]
    fn test_dkms_copy_masks_in_tree_module() {
        let tmp = scratch();
        kernel(tmp.path(), "7.2.15-1-test", true, DKMS_DEP, "");
        let facts = SystemFacts::read(tmp.path());

        let SystemVerdict::Blocked(reasons) =
            check(&droplet("kernel:\n  modules_in_tree: [ov08x40]\n"), &facts)
        else {
            panic!("expected Blocked");
        };
        assert_eq!(
            reasons,
            vec![BlockReason::ModuleMasked {
                kernel: "7.2.15-1-test".to_string(),
                module: module("ov08x40"),
                path: "updates/dkms/ov08x40.ko.zst".to_string(),
            }]
        );
        let remedy = reasons[0].remedy().unwrap();
        assert!(
            remedy.contains("DKMS") && remedy.contains("depmod"),
            "{remedy}"
        );
        assert!(reasons[0]
            .to_string()
            .contains("updates/dkms/ov08x40.ko.zst"));
    }

    // Under kernel/ the module is free
    #[test]
    fn test_in_tree_module_is_free() {
        let tmp = scratch();
        kernel(tmp.path(), "7.3.0-1-test", true, IN_TREE_DEP, "");
        let facts = SystemFacts::read(tmp.path());
        assert_eq!(check(&droplet(CAMERA), &facts), SystemVerdict::Ok);
        let index = boot(&facts)[0].modules.as_ref().unwrap();
        assert_eq!(
            index.locate(&module("ov08x40")),
            ModuleLocation::InTree("kernel/drivers/media/i2c/ov08x40.ko.zst".to_string())
        );
    }

    // `-` and `_` name the same module, both ways
    #[test]
    fn test_dash_and_underscore_are_the_same_module() {
        let index = ModuleIndex::parse("7.3.0", IN_TREE_DEP, "");
        for name in [
            "gpio_usbio",
            "gpio-usbio",
            "i2c_usbio",
            "i2c-usbio",
            "usbio",
        ] {
            assert!(
                matches!(index.locate(&module(name)), ModuleLocation::InTree(_)),
                "{name}"
            );
        }
        let underscore_file = ModuleIndex::parse("7.3.0", "updates/dkms/gpio_usbio.ko.zst:\n", "");
        assert_eq!(
            underscore_file.locate(&module("gpio-usbio")),
            ModuleLocation::OutOfTree("updates/dkms/gpio_usbio.ko.zst".to_string())
        );
    }

    // Built in only is free; found nowhere is its own reason; a psys
    // copy under updates/ is ExternalModule
    #[test]
    fn test_builtin_missing_and_external() {
        let tmp = scratch();
        kernel(
            tmp.path(),
            "7.3.0-1-test",
            true,
            "updates/dkms/intel-ipu6-psys.ko.zst: kernel/drivers/media/pci/intel/ipu6/intel-ipu6.ko.zst\n",
            "kernel/drivers/usb/misc/usbio.ko\n",
        );
        let facts = SystemFacts::read(tmp.path());
        let index = boot(&facts)[0].modules.as_ref().unwrap();
        assert_eq!(index.locate(&module("usbio")), ModuleLocation::BuiltIn);
        assert_eq!(index.locate(&module("ov08x40")), ModuleLocation::Missing);

        let SystemVerdict::Blocked(reasons) = check(
            &droplet(
                "kernel:\n  modules_in_tree: [usbio, ov08x40]\n\
                 \x20 modules_not_external: [intel_ipu6_psys, usbio]\n",
            ),
            &facts,
        ) else {
            panic!("expected Blocked");
        };
        assert_eq!(
            reasons,
            vec![
                BlockReason::ModuleMissing {
                    kernel: "7.3.0-1-test".to_string(),
                    module: module("ov08x40"),
                },
                BlockReason::ExternalModule {
                    kernel: "7.3.0-1-test".to_string(),
                    module: module("intel_ipu6_psys"),
                    path: "updates/dkms/intel-ipu6-psys.ko.zst".to_string(),
                },
            ]
        );
        assert_ne!(
            std::mem::discriminant(&reasons[0]),
            std::mem::discriminant(&BlockReason::ModuleMasked {
                kernel: String::new(),
                module: module("x"),
                path: String::new(),
            })
        );
    }

    // Absent from modules.dep is fine for modules_not_external.
    #[test]
    fn test_not_external_passes_when_absent_or_in_tree() {
        let tmp = scratch();
        kernel(
            tmp.path(),
            "7.3.0-1-test",
            true,
            "kernel/drivers/media/pci/intel/ipu6/psys/intel-ipu6-psys.ko.zst:\n",
            "",
        );
        let facts = SystemFacts::read(tmp.path());
        let d = droplet("kernel:\n  modules_not_external: [intel_ipu6_psys, other_mod]\n");
        assert_eq!(check(&d, &facts), SystemVerdict::Ok);
    }

    // `extra/` and any other folder than kernel/ are outside the tree; an
    // in-tree copy does not hide an outside one.
    #[test]
    fn test_any_folder_but_kernel_is_outside_the_tree() {
        let dep = "kernel/drivers/media/i2c/ov08x40.ko.zst:\n\
                   extramodules/ov08x40.ko.xz:\n\
                   extra/usbio.ko.gz:\n\
                   misc/gpio-usbio.ko:\n\
                   /opt/elsewhere/i2c-usbio.ko.zst:\n\
                   /usr/lib/modules/7.3.0-1-test/kernel/drivers/x/in-abs.ko.zst:\n";
        let index = ModuleIndex::parse("7.3.0-1-test", dep, "");
        assert_eq!(
            index.locate(&module("ov08x40")),
            ModuleLocation::OutOfTree("extramodules/ov08x40.ko.xz".to_string())
        );
        assert_eq!(
            index.locate(&module("usbio")),
            ModuleLocation::OutOfTree("extra/usbio.ko.gz".to_string())
        );
        assert_eq!(
            index.locate(&module("gpio_usbio")),
            ModuleLocation::OutOfTree("misc/gpio-usbio.ko".to_string())
        );
        assert_eq!(
            index.locate(&module("i2c_usbio")),
            ModuleLocation::OutOfTree("/opt/elsewhere/i2c-usbio.ko.zst".to_string())
        );
        assert_eq!(
            index.locate(&module("in_abs")),
            ModuleLocation::InTree("kernel/drivers/x/in-abs.ko.zst".to_string())
        );
    }

    /// Facts of one bootable kernel built from index text, read from no file.
    fn facts_of(release: &str, dep: &str, builtin: &str) -> SystemFacts {
        SystemFacts {
            kernels: Ok(vec![BootKernel {
                release: release.to_string(),
                version: KernelVersion::from_release(release),
                modules: Ok(ModuleIndex::parse(release, dep, builtin)),
            }]),
            packages: Ok(BTreeSet::new()),
            notes: Vec::new(),
        }
    }

    // A `modules.dep` path with a `..`, `.` or empty part is
    // outside the tree, never normalised; every case is checked before the
    // test fails, so the red run lists them all.
    #[test]
    fn test_dot_and_empty_parts_are_outside_the_tree() {
        let release = "7.3.0-1-test";
        let cases = [
            ("kernel/../updates/dkms/x.ko", "kernel/../updates/dkms/x.ko"),
            (
                "/usr/lib/modules/7.3.0-1-test/kernel/../extra/x.ko",
                "kernel/../extra/x.ko",
            ),
            ("kernel/./x.ko", "kernel/./x.ko"),
            ("kernel//x.ko", "kernel//x.ko"),
            (
                "kernel/drivers/../../x.ko.zst",
                "kernel/drivers/../../x.ko.zst",
            ),
        ];
        let mut wrong = Vec::new();
        for (line, kept) in cases {
            let dep = format!("{line}:\n");
            let index = ModuleIndex::parse(release, &dep, "");
            let location = index.locate(&module("x"));
            if location != ModuleLocation::OutOfTree(kept.to_string()) {
                wrong.push(format!("{line}: locate gave {location:?}"));
            }
            let external = index.external_copy(&module("x"));
            if external != Some(kept) {
                wrong.push(format!("{line}: external_copy gave {external:?}"));
            }
            // An in-tree copy listed first does not hide it.
            let both = format!("kernel/drivers/media/x.ko.zst:\n{line}:\n");
            let index = ModuleIndex::parse(release, &both, "");
            let location = index.locate(&module("x"));
            if location != ModuleLocation::OutOfTree(kept.to_string()) {
                wrong.push(format!(
                    "{line} after an in-tree copy: locate gave {location:?}"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    // The predicate itself, on every shape it must refuse.
    #[test]
    fn test_in_tree_predicate_is_strict() {
        let mut wrong = Vec::new();
        for path in [
            "kernel/",
            "kernel",
            "kernel//",
            "kernel/../updates/dkms/x.ko",
            "kernel/../extra/x.ko",
            "kernel/./x.ko",
            "kernel//x.ko",
            "kernel/x/..",
            "kernel/x/.",
            "kernel/x.ko/",
            "./kernel/x.ko",
            "/kernel/x.ko",
            "/usr/lib/modules/7.3.0-1-test/kernel/x.ko",
            "kernels/x.ko",
            "updates/x.ko",
            "kernel/a\0b.ko",
            "kernel/a\tb.ko",
            "kernel/a\nb.ko",
            "kernel/a\u{7f}b.ko",
            "",
        ] {
            if is_in_tree(path) {
                wrong.push(path);
            }
        }
        assert!(wrong.is_empty(), "taken as in tree: {wrong:?}");
        assert!(is_in_tree("kernel/drivers/media/x.ko.zst"));
        assert!(is_in_tree("kernel/x.ko"));
    }

    // A `modules.builtin` line outside kernel/ is never
    // BuiltIn; an in-tree path stays InTree.
    #[test]
    fn test_builtin_line_outside_the_tree_is_not_builtin() {
        let release = "7.3.0-1-test";
        let mut wrong = Vec::new();
        for line in [
            "updates/x.ko",
            "extra/x.ko",
            "kernel/../updates/x.ko",
            "kernel/./x.ko",
            "kernel//x.ko",
            "/usr/lib/modules/7.3.0-1-test/kernel/x.ko",
        ] {
            let builtin = format!("{line}\n");
            let alone = ModuleIndex::parse(release, "", &builtin);
            let location = alone.locate(&module("x"));
            if location != ModuleLocation::Missing {
                wrong.push(format!("{line} alone: locate gave {location:?}"));
            }
            let with_dep =
                ModuleIndex::parse(release, "kernel/drivers/media/x.ko.zst:\n", &builtin);
            let location = with_dep.locate(&module("x"));
            if location != ModuleLocation::InTree("kernel/drivers/media/x.ko.zst".to_string()) {
                wrong.push(format!(
                    "{line} with an in-tree dep: locate gave {location:?}"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");

        let index = ModuleIndex::parse(release, "kernel/drivers/media/x.ko.zst:\n", "");
        assert_eq!(
            index.locate(&module("x")),
            ModuleLocation::InTree("kernel/drivers/media/x.ko.zst".to_string())
        );
        assert_eq!(index.external_copy(&module("x")), None);
        let builtin = ModuleIndex::parse(release, "", "kernel/drivers/media/x.ko\n");
        assert_eq!(builtin.locate(&module("x")), ModuleLocation::BuiltIn);
    }

    // Both checks fail closed on such lines.
    #[test]
    fn test_checks_block_on_dot_parts_and_outside_builtin() {
        let release = "7.3.0-1-test";
        let in_tree = droplet("kernel:\n  modules_in_tree: [x]\n");
        let not_external = droplet("kernel:\n  modules_not_external: [x]\n");

        let facts = facts_of(release, "kernel/../updates/dkms/x.ko:\n", "");
        assert_eq!(
            check(&in_tree, &facts),
            SystemVerdict::Blocked(vec![BlockReason::ModuleMasked {
                kernel: release.to_string(),
                module: module("x"),
                path: "kernel/../updates/dkms/x.ko".to_string(),
            }])
        );
        assert_eq!(
            check(&not_external, &facts),
            SystemVerdict::Blocked(vec![BlockReason::ExternalModule {
                kernel: release.to_string(),
                module: module("x"),
                path: "kernel/../updates/dkms/x.ko".to_string(),
            }])
        );

        let facts = facts_of(release, "", "updates/x.ko\n");
        assert_eq!(
            check(&in_tree, &facts),
            SystemVerdict::Blocked(vec![BlockReason::ModuleMissing {
                kernel: release.to_string(),
                module: module("x"),
            }])
        );

        let facts = facts_of(release, "kernel/drivers/media/x.ko.zst:\n", "");
        assert_eq!(check(&in_tree, &facts), SystemVerdict::Ok);
        assert_eq!(check(&not_external, &facts), SystemVerdict::Ok);
    }

    #[test]
    fn test_index_ignores_lines_that_are_not_modules() {
        let dep = "\n# comment\nno colon here\nkernel/a/readme.txt:\nkernel/a/.ko:\n";
        let index = ModuleIndex::parse("7.3.0", dep, "kernel/x/notes\n\n");
        assert_eq!(index, ModuleIndex::default());
    }

    // `min` filters the kernels whose modules are checked.
    #[test]
    fn test_modules_checked_only_on_kernels_meeting_min() {
        let tmp = scratch();
        kernel(tmp.path(), "6.12.10-1-lts", true, DKMS_DEP, "");
        kernel(tmp.path(), "7.3.0-1-test", true, IN_TREE_DEP, "");
        let facts = SystemFacts::read(tmp.path());
        let releases: Vec<_> = boot(&facts).iter().map(|k| k.release.as_str()).collect();
        assert_eq!(releases, ["7.3.0-1-test", "6.12.10-1-lts"]);

        let with_min = droplet(&format!(
            "conditions:\n  kernel:\n    min: \"6.19.8\"\n{CAMERA}"
        ));
        assert_eq!(check(&with_min, &facts), SystemVerdict::Ok);

        // Without `min`, the old kernel is checked too.
        let SystemVerdict::Blocked(reasons) = check(&droplet(CAMERA), &facts) else {
            panic!("expected Blocked");
        };
        assert_eq!(reasons.len(), 5);
        assert!(reasons.iter().all(|r| matches!(
            r,
            BlockReason::ModuleMasked { kernel, .. } | BlockReason::ExternalModule { kernel, .. }
                if kernel == "6.12.10-1-lts"
        )));
    }

    #[test]
    fn test_kernel_min_and_release_candidates() {
        let tmp = scratch();
        kernel(tmp.path(), "7.3.0-rc2-1-mainline", true, IN_TREE_DEP, "");
        let facts = SystemFacts::read(tmp.path());
        let min = |m: &str| droplet(&format!("conditions:\n  kernel:\n    min: \"{m}\"\n"));
        assert_eq!(check(&min("7.3-rc2"), &facts), SystemVerdict::Ok);
        assert_eq!(check(&min("7.2.15"), &facts), SystemVerdict::Ok);
        assert!(matches!(
            check(&min("7.3"), &facts),
            SystemVerdict::KernelTooOld { .. }
        ));
    }

    // Error branch: no kernel at all
    #[test]
    fn test_no_boot_kernel() {
        let tmp = scratch();
        let facts = SystemFacts::read(tmp.path());
        assert!(boot(&facts).is_empty());
        assert_eq!(
            check(&droplet(CAMERA), &facts),
            SystemVerdict::Blocked(vec![BlockReason::NoBootKernel])
        );
        assert_eq!(
            check(
                &droplet("conditions:\n  kernel:\n    min: \"7.0\"\n"),
                &facts
            ),
            SystemVerdict::KernelTooOld {
                newest: None,
                min: KernelVersion::new("7.0".to_string()).unwrap(),
            }
        );
    }

    // Error branch: a release name with no version never meets `min`, but
    // its modules are checked when there is no `min`.
    #[test]
    fn test_release_without_version() {
        let tmp = scratch();
        kernel(tmp.path(), "custom-kernel", true, IN_TREE_DEP, "");
        let facts = SystemFacts::read(tmp.path());
        assert_eq!(boot(&facts)[0].version, None);
        assert!(matches!(
            check(
                &droplet("conditions:\n  kernel:\n    min: \"6.0\"\n"),
                &facts
            ),
            SystemVerdict::KernelTooOld { newest: None, .. }
        ));
        assert_eq!(check(&droplet(CAMERA), &facts), SystemVerdict::Ok);
    }

    // Error branch: unreadable, too large, linked or missing index files
    #[test]
    fn test_unreadable_module_index_blocks() {
        let tmp = scratch();
        let root = tmp.path();
        let missing_dep = kernel(root, "7.3.0-1-a", true, "", "");
        fs::remove_file(missing_dep.join("modules.dep")).unwrap();
        let missing_builtin = kernel(root, "7.3.0-1-b", true, IN_TREE_DEP, "");
        fs::remove_file(missing_builtin.join("modules.builtin")).unwrap();
        let linked = kernel(root, "7.3.0-1-c", true, "", "");
        fs::remove_file(linked.join("modules.dep")).unwrap();
        symlink(
            missing_builtin.join("modules.dep"),
            linked.join("modules.dep"),
        )
        .unwrap();
        let big = kernel(root, "7.3.0-1-d", true, "", "");
        let file = fs::File::create(big.join("modules.dep")).unwrap();
        file.set_len(MAX_MODULES_DEP_BYTES + 1).unwrap();
        let folder = kernel(root, "7.3.0-1-e", true, "", "");
        fs::remove_file(folder.join("modules.builtin")).unwrap();
        fs::create_dir(folder.join("modules.builtin")).unwrap();
        let not_utf8 = kernel(root, "7.3.0-1-f", true, "", "");
        fs::write(not_utf8.join("modules.dep"), [0xff_u8, 0xfe, b'\n']).unwrap();

        let facts = SystemFacts::read(root);
        assert_eq!(boot(&facts).len(), 6);
        assert!(boot(&facts).iter().all(|k| k.modules.is_err()));

        let SystemVerdict::Blocked(reasons) =
            check(&droplet("kernel:\n  modules_in_tree: [usbio]\n"), &facts)
        else {
            panic!("expected Blocked");
        };
        assert_eq!(reasons.len(), 6);
        assert!(reasons
            .iter()
            .all(|r| matches!(r, BlockReason::ModuleIndexUnreadable { .. })));
        // A droplet without module checks is not affected.
        let other = droplet("conditions:\n  kernel:\n    min: \"7.0\"\n");
        assert_eq!(check(&other, &facts), SystemVerdict::Ok);
    }

    // Error branch: links and bad names in the kernel folder are skipped
    #[test]
    fn test_kernel_folder_links_and_bad_names_are_skipped() {
        let tmp = scratch();
        let root = tmp.path();
        let real = kernel(root, "7.3.0-1-test", true, IN_TREE_DEP, "");
        symlink(&real, root.join(MODULES_DIR).join("7.9.0-1-link")).unwrap();
        let linked_image = kernel(root, "7.8.0-1-test", false, IN_TREE_DEP, "");
        symlink(real.join(KERNEL_IMAGE), linked_image.join(KERNEL_IMAGE)).unwrap();
        kernel(root, "7.7.0 bad", true, IN_TREE_DEP, "");
        kernel(root, ".hidden", true, IN_TREE_DEP, "");
        fs::write(root.join(MODULES_DIR).join("7.6.0-file"), "").unwrap();

        let facts = SystemFacts::read(root);
        let releases: Vec<_> = boot(&facts).iter().map(|k| k.release.as_str()).collect();
        assert_eq!(releases, ["7.3.0-1-test"]);
        assert_eq!(facts.notes.len(), 2, "{:?}", facts.notes);
    }

    // packages.absent: present blocks, absent passes
    #[test]
    fn test_packages_absent() {
        let tmp = scratch();
        packages(
            tmp.path(),
            &["libcamera-0.5.0-1", "example-camera-dkms-1:0.1.r2.g1234-3"],
        );
        let facts = SystemFacts::read(tmp.path());
        let installed = facts.packages.as_ref().unwrap();
        assert_eq!(
            installed.iter().map(String::as_str).collect::<Vec<_>>(),
            ["example-camera-dkms", "libcamera"]
        );

        let d = droplet("packages:\n  absent: [example-camera-dkms, other-dkms]\n");
        let verdict = check(&d, &facts);
        let SystemVerdict::Blocked(reasons) = &verdict else {
            panic!("expected Blocked");
        };
        assert_eq!(
            reasons,
            &vec![BlockReason::PackagePresent {
                name: PackageName::new("example-camera-dkms".to_string()).unwrap(),
            }]
        );
        assert!(reasons[0].remedy().is_some());
        assert_eq!(
            check(&droplet("packages:\n  absent: [other-dkms]\n"), &facts),
            SystemVerdict::Ok
        );
    }

    // Error branch: no pacman database means `absent` cannot be proved
    #[test]
    fn test_packages_unreadable_blocks() {
        let tmp = scratch();
        let facts = SystemFacts::read(tmp.path());
        assert!(facts.packages.is_err());
        assert!(matches!(
            check(&droplet("packages:\n  absent: [other-dkms]\n"), &facts),
            SystemVerdict::Blocked(r)
                if matches!(r.as_slice(), [BlockReason::PackagesUnreadable { .. }])
        ));
        // Not asked for: not blocked.
        assert_eq!(check(&droplet(""), &facts), SystemVerdict::Ok);
    }

    // Error branch: odd entries in the pacman database are noted, skipped
    #[test]
    fn test_package_folder_names_not_understood() {
        let tmp = scratch();
        packages(tmp.path(), &["libcamera-0.5.0-1", "noversion", "Bad-1-1"]);
        let local = tmp.path().join(PACMAN_LOCAL_DIR);
        symlink(local.join("libcamera-0.5.0-1"), local.join("linked-1-1")).unwrap();
        let facts = SystemFacts::read(tmp.path());
        assert_eq!(
            facts
                .packages
                .as_ref()
                .unwrap()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["libcamera"]
        );
        assert_eq!(facts.notes.len(), 2, "{:?}", facts.notes);
    }

    /// The one reason of a blocked verdict, as text.
    fn single_reason(verdict: &SystemVerdict) -> String {
        match verdict {
            SystemVerdict::Blocked(reasons) if reasons.len() == 1 => reasons[0].to_string(),
            other => panic!("expected one block reason, got {other:?}"),
        }
    }

    // More than 8 bootable kernels make the kernel facts
    // one error; every droplet with a kernel check is blocked, none read.
    #[test]
    fn test_more_than_eight_boot_kernels_block_kernel_checks() {
        let tmp = scratch();
        for i in 0..8 {
            kernel(
                tmp.path(),
                &format!("7.3.{i}-1-test"),
                true,
                IN_TREE_DEP,
                "",
            );
        }
        let facts = SystemFacts::read(tmp.path());
        assert_eq!(check(&droplet(CAMERA), &facts), SystemVerdict::Ok);

        kernel(tmp.path(), "7.3.8-1-test", true, IN_TREE_DEP, "");
        let facts = SystemFacts::read(tmp.path());
        let reason = single_reason(&check(&droplet(CAMERA), &facts));
        assert!(
            reason.contains("bootable kernels not readable")
                && reason.contains("more than 8 bootable kernels"),
            "{reason}"
        );
        let with_min = droplet("conditions:\n  kernel:\n    min: \"7.0\"\n");
        let reason = single_reason(&check(&with_min, &facts));
        assert!(reason.contains("more than 8 bootable kernels"), "{reason}");
        // No kernel check: not affected.
        assert_eq!(check(&droplet(""), &facts), SystemVerdict::Ok);
    }

    /// Bytes this thread has read so far (`rchar` of
    /// `/proc/thread-self/io`); other tests run in other threads.
    fn bytes_read_by_this_thread() -> u64 {
        let io = fs::read_to_string("/proc/thread-self/io").unwrap();
        io.lines()
            .find_map(|line| line.strip_prefix("rchar: "))
            .unwrap()
            .parse()
            .unwrap()
    }

    // The module indexes of all kernels share one
    // 64 MiB budget, checked on their sizes before any is read: the run
    // reads no index byte.
    #[test]
    fn test_module_index_budget_is_per_run() {
        let tmp = scratch();
        for i in 0..5 {
            let dir = kernel(tmp.path(), &format!("7.3.{i}-1-test"), true, "", "");
            let file = fs::File::create(dir.join("modules.dep")).unwrap();
            file.set_len(15 * 1024 * 1024).unwrap();
        }
        let before = bytes_read_by_this_thread();
        let facts = SystemFacts::read(tmp.path());
        // What is left below one page is this thread's read of the counter.
        let read = bytes_read_by_this_thread().saturating_sub(before);
        assert!(read < 4096, "{read} bytes read before the budget refused");
        let not_external = droplet("kernel:\n  modules_not_external: [x]\n");
        let reason = single_reason(&check(&not_external, &facts));
        assert!(
            reason.contains("bootable kernels not readable")
                && reason.contains("larger than 67108864 bytes in all"),
            "{reason}"
        );
    }

    // More than 256 entries under usr/lib/modules make the
    // kernel facts one error, whatever the entries are.
    #[test]
    fn test_more_than_256_module_folder_entries_block_kernel_checks() {
        let tmp = scratch();
        kernel(tmp.path(), "7.3.0-1-test", true, IN_TREE_DEP, "");
        let dir = tmp.path().join(MODULES_DIR);
        for i in 0..255 {
            fs::write(dir.join(format!("file-{i:03}")), "").unwrap();
        }
        let facts = SystemFacts::read(tmp.path());
        assert_eq!(check(&droplet(CAMERA), &facts), SystemVerdict::Ok);

        fs::write(dir.join("file-255"), "").unwrap();
        let facts = SystemFacts::read(tmp.path());
        let reason = single_reason(&check(&droplet(CAMERA), &facts));
        assert!(reason.contains("more than 256 entries"), "{reason}");
    }

    // At most 64 notes, then one line that counts the
    // rest.
    #[test]
    fn test_notes_are_capped_with_a_summary_line() {
        let tmp = scratch();
        let dir = tmp.path().join(MODULES_DIR);
        for i in 0..65 {
            fs::create_dir_all(dir.join(format!("bad name {i:02}"))).unwrap();
        }
        let facts = SystemFacts::read(tmp.path());
        assert_eq!(facts.notes.len(), 65, "{:?}", facts.notes);
        assert!(facts.notes[..64]
            .iter()
            .all(|n| n.contains("not valid, skipped")));
        assert_eq!(facts.notes[64], "skipped entries not listed: 1");

        for i in 65..70 {
            fs::create_dir_all(dir.join(format!("bad name {i:02}"))).unwrap();
        }
        let facts = SystemFacts::read(tmp.path());
        assert_eq!(facts.notes.len(), 65, "{:?}", facts.notes);
        assert_eq!(facts.notes[64], "skipped entries not listed: 6");
    }

    // More than 16384 entries in the pacman local database
    // make `packages` an error; `packages.absent` is then blocked.
    #[test]
    fn test_more_than_16384_pacman_entries_is_an_error() {
        let tmp = scratch();
        packages(tmp.path(), &["libcamera-0.5.0-1"]);
        let local = tmp.path().join(PACMAN_LOCAL_DIR);
        // ALPM_DB_VERSION and one package folder are already there.
        for i in 0..16382 {
            fs::write(local.join(format!("f{i:05}")), "").unwrap();
        }
        let facts = SystemFacts::read(tmp.path());
        assert!(facts.packages.is_ok());

        fs::write(local.join("f16382"), "").unwrap();
        let facts = SystemFacts::read(tmp.path());
        let error = facts.packages.as_ref().unwrap_err();
        assert!(error.contains("more than 16384 entries"), "{error}");
        assert!(matches!(
            check(&droplet("packages:\n  absent: [other-dkms]\n"), &facts),
            SystemVerdict::Blocked(r)
                if matches!(r.as_slice(), [BlockReason::PackagesUnreadable { .. }])
        ));
    }

    // The listing of pending updates: only lines that do not end with
    // `[ignored]` count, and a code that disagrees with the listing is
    // not understood.
    #[test]
    fn test_from_query_counts_lines_not_ignored() {
        use SystemUpdates::{Pending, Unknown, UpToDate};
        let ask = SystemUpdates::from_query;
        let one = "linux 6.1-1 -> 6.2-1\n";
        let held = "linux 6.1-1 -> 6.2-1 [ignored]\n";
        let mixed = "linux 6.1-1 -> 6.2-1 [ignored]\nmesa 1-1 -> 2-1\n";
        assert_eq!(ask(Some(0), one), Pending);
        assert_eq!(ask(Some(0), mixed), Pending);
        assert_eq!(ask(Some(0), held), UpToDate);
        assert_eq!(ask(Some(1), held), UpToDate);
        assert_eq!(ask(Some(1), ""), UpToDate);
        assert_eq!(ask(Some(1), "\n  \n"), UpToDate);
        assert_eq!(ask(Some(0), ""), Unknown);
        assert_eq!(ask(Some(1), one), Unknown);
        assert_eq!(ask(Some(2), one), Unknown);
        assert_eq!(ask(Some(2), ""), Unknown);
        assert_eq!(ask(None, one), Unknown);
        assert_eq!(ask(None, ""), Unknown);
        // The marker counts at the end of the line only.
        assert_eq!(ask(Some(0), "a 1-1 -> 2-1 [ignored] x\n"), Pending);
        // A last line without a newline, with trailing blanks, still counts.
        assert_eq!(ask(Some(0), "a 1-1 -> 2-1 [ignored]  "), UpToDate);
    }

    #[test]
    fn test_system_update_needed_reason_has_text_and_remedy() {
        let reason = BlockReason::SystemUpdateNeeded;
        assert!(reason.to_string().contains("system updates are pending"));
        let remedy = reason.remedy().unwrap();
        assert!(remedy.contains("update the system first"), "{remedy}");
        // Said in words: op's error, which Settings may show, names no command.
        assert!(!remedy.contains("pacman"), "{remedy}");
    }

    const KERNEL_A: &str = "7.3.6-arch1-2";
    const KERNEL_B: &str = "7.3.7-arch1-1";
    const IN_PLACE_DEP: &str = "\
kernel/drivers/media/i2c/hm1092.ko.zst: kernel/drivers/media/v4l2-core/v4l2-fwnode.ko.zst
";
    const UNIT: &str = "hm1092-dkms";

    /// The `module/` folder of build `1.0` of DKMS unit `unit` for
    /// `release`, holding `files`; the unit folder is returned.
    fn dkms_build(root: &Path, unit: &str, release: &str, files: &[&str]) -> PathBuf {
        let unit_dir = root.join(DKMS_DIR).join(unit);
        let module_dir = unit_dir.join("1.0").join(release).join("x86_64");
        let module_dir = module_dir.join("module");
        fs::create_dir_all(&module_dir).unwrap();
        for file in files {
            fs::write(module_dir.join(file), "").unwrap();
        }
        unit_dir
    }

    /// Records that build as installed for `release`, as dkms writes it.
    fn dkms_install(root: &Path, unit: &str, release: &str) {
        let link = root
            .join(DKMS_DIR)
            .join(unit)
            .join(format!("kernel-{release}-x86_64"));
        symlink(format!("1.0/{release}/x86_64"), link).unwrap();
    }

    /// A built and installed `hm1092` for `release`.
    fn dkms_installed_hm1092(root: &Path, release: &str) {
        dkms_build(root, UNIT, release, &["hm1092.ko.zst"]);
        dkms_install(root, UNIT, release);
    }

    /// Whether `release` of the tree under `root` has a DKMS copy of `name`.
    fn has_dkms_copy(root: &Path, release: &str, name: &str) -> bool {
        let facts = SystemFacts::read(root);
        let kernel = boot(&facts).iter().find(|k| k.release == release).unwrap();
        let index = kernel.modules.as_ref().unwrap();
        index.external_copy(&module(name)).is_some()
    }

    // A copy under kernel/ that DKMS installed in place counts, once its
    // record says installed for that kernel: for the index, the locate
    // answer, dkms_built and the two module checks.
    #[test]
    fn test_dkms_in_place_copy_counts_with_the_record() {
        let tmp = scratch();
        kernel(tmp.path(), KERNEL_A, true, IN_PLACE_DEP, "");
        dkms_installed_hm1092(tmp.path(), KERNEL_A);
        let facts = SystemFacts::read(tmp.path());
        let path = "kernel/drivers/media/i2c/hm1092.ko.zst";

        let index = boot(&facts)[0].modules.as_ref().unwrap();
        assert_eq!(index.external_copy(&module("hm1092")), Some(path));
        assert_eq!(
            index.locate(&module("hm1092")),
            ModuleLocation::OutOfTree(path.to_string())
        );
        assert_eq!(
            check_dkms_built(&built_spec(), &facts),
            Ok(vec![KERNEL_A.to_string()])
        );
        let external = droplet("kernel:\n  modules_not_external: [hm1092]\n");
        assert_eq!(
            check(&external, &facts),
            SystemVerdict::Blocked(vec![BlockReason::ExternalModule {
                kernel: KERNEL_A.to_string(),
                module: module("hm1092"),
                path: path.to_string(),
            }])
        );
        let in_tree = droplet("kernel:\n  modules_in_tree: [hm1092]\n");
        assert_eq!(
            check(&in_tree, &facts),
            SystemVerdict::Blocked(vec![BlockReason::ModuleMasked {
                kernel: KERNEL_A.to_string(),
                module: module("hm1092"),
                path: path.to_string(),
            }])
        );
    }

    // The same copy with no record, or a build that was never installed, is
    // the kernel's own module: not counted.
    #[test]
    fn test_dkms_in_place_copy_without_the_record_is_not_counted() {
        let tmp = scratch();
        kernel(tmp.path(), KERNEL_A, true, IN_PLACE_DEP, "");
        let facts = SystemFacts::read(tmp.path());
        assert_eq!(
            check_dkms_built(&built_spec(), &facts),
            Err(format!("kernel {KERNEL_A}: hm1092 not built"))
        );
        let in_tree = droplet("kernel:\n  modules_in_tree: [hm1092]\n");
        assert_eq!(check(&in_tree, &facts), SystemVerdict::Ok);

        dkms_build(tmp.path(), UNIT, KERNEL_A, &["hm1092.ko.zst"]);
        assert!(!has_dkms_copy(tmp.path(), KERNEL_A, "hm1092"));
    }

    // Outside kernel/ the copy counts as before, with or without the tree.
    #[test]
    fn test_dkms_copy_outside_kernel_counts_with_or_without_the_tree() {
        let tmp = scratch();
        kernel(tmp.path(), KERNEL_A, true, HM1092_DKMS, "");
        assert!(has_dkms_copy(tmp.path(), KERNEL_A, "hm1092"));
        dkms_build(tmp.path(), "other-dkms", KERNEL_B, &["other.ko"]);
        dkms_install(tmp.path(), "other-dkms", KERNEL_B);
        assert!(has_dkms_copy(tmp.path(), KERNEL_A, "hm1092"));
        dkms_installed_hm1092(tmp.path(), KERNEL_A);
        assert!(has_dkms_copy(tmp.path(), KERNEL_A, "hm1092"));
    }

    // A record installed for another kernel only does not count on this one.
    #[test]
    fn test_dkms_record_for_another_kernel_is_not_counted() {
        let tmp = scratch();
        kernel(tmp.path(), KERNEL_A, true, IN_PLACE_DEP, "");
        kernel(tmp.path(), KERNEL_B, true, IN_PLACE_DEP, "");
        dkms_installed_hm1092(tmp.path(), KERNEL_B);
        assert!(!has_dkms_copy(tmp.path(), KERNEL_A, "hm1092"));
        assert!(has_dkms_copy(tmp.path(), KERNEL_B, "hm1092"));
    }

    // Every compression of the module file is read; other files are not
    // modules.
    #[test]
    fn test_dkms_record_reads_every_module_suffix() {
        for file in ["hm1092.ko", "hm1092.ko.zst", "hm1092.ko.xz", "hm1092.ko.gz"] {
            let tmp = scratch();
            kernel(tmp.path(), KERNEL_A, true, IN_PLACE_DEP, "");
            dkms_build(tmp.path(), UNIT, KERNEL_A, &[file, "Module.symvers"]);
            dkms_install(tmp.path(), UNIT, KERNEL_A);
            assert!(has_dkms_copy(tmp.path(), KERNEL_A, "hm1092"), "{file}");
        }
    }

    // A link that is missing, absolute, climbs out, names a version that is
    // absent, another kernel or another architecture, or a build whose
    // module/ holds no .ko, is no record. Every case is checked before the
    // test fails.
    #[test]
    fn test_dkms_bad_records_are_not_counted() {
        let k = KERNEL_A;
        let ko: &[&str] = &["hm1092.ko.zst"];
        let no_ko: &[&str] = &["Module.symvers", "hm1092.o"];
        let cases: Vec<(&str, Option<String>, &[&str])> = vec![
            ("no link", None, ko),
            (
                "absolute",
                Some(format!("/{DKMS_DIR}/{UNIT}/1.0/{k}/x86_64")),
                ko,
            ),
            ("climbs out", Some(format!("../{UNIT}/1.0/{k}/x86_64")), ko),
            ("dot dot version", Some(format!("../{k}/x86_64")), ko),
            ("dot dot last", Some(format!("1.0/{k}/..")), ko),
            ("version absent", Some(format!("2.0/{k}/x86_64")), ko),
            ("other kernel", Some("1.0/7.3.9-x/x86_64".to_string()), ko),
            ("other arch", Some(format!("1.0/{k}/aarch64")), ko),
            ("bare version", Some("1.0".to_string()), ko),
            ("no module file", Some(format!("1.0/{k}/x86_64")), no_ko),
        ];
        let mut wrong = Vec::new();
        for (label, target, files) in cases {
            let tmp = scratch();
            kernel(tmp.path(), k, true, IN_PLACE_DEP, "");
            let unit_dir = dkms_build(tmp.path(), UNIT, k, files);
            if let Some(target) = target {
                symlink(target, unit_dir.join(format!("kernel-{k}-x86_64"))).unwrap();
            }
            if has_dkms_copy(tmp.path(), k, "hm1092") {
                wrong.push(label);
            }
        }
        assert!(wrong.is_empty(), "counted: {wrong:?}");
    }

    // A kernel-* entry that is a plain file is no record either.
    #[test]
    fn test_dkms_record_that_is_not_a_link_is_not_counted() {
        let tmp = scratch();
        kernel(tmp.path(), KERNEL_A, true, IN_PLACE_DEP, "");
        let unit_dir = dkms_build(tmp.path(), UNIT, KERNEL_A, &["hm1092.ko.zst"]);
        let record = unit_dir.join(format!("kernel-{KERNEL_A}-x86_64"));
        fs::write(record, format!("1.0/{KERNEL_A}/x86_64")).unwrap();
        assert!(!has_dkms_copy(tmp.path(), KERNEL_A, "hm1092"));
    }

    // A DKMS tree that is a link, or a unit that is a link, is ignored: the
    // reading falls back on modules.dep alone, without an error.
    #[test]
    fn test_dkms_tree_or_unit_that_is_a_link_is_ignored() {
        let elsewhere = scratch();
        dkms_installed_hm1092(elsewhere.path(), KERNEL_A);

        let linked_tree = scratch();
        kernel(linked_tree.path(), KERNEL_A, true, IN_PLACE_DEP, "");
        fs::create_dir_all(linked_tree.path().join("var/lib")).unwrap();
        symlink(
            elsewhere.path().join(DKMS_DIR),
            linked_tree.path().join(DKMS_DIR),
        )
        .unwrap();
        assert!(!has_dkms_copy(linked_tree.path(), KERNEL_A, "hm1092"));

        let linked_unit = scratch();
        kernel(linked_unit.path(), KERNEL_A, true, IN_PLACE_DEP, "");
        fs::create_dir_all(linked_unit.path().join(DKMS_DIR)).unwrap();
        symlink(
            elsewhere.path().join(DKMS_DIR).join(UNIT),
            linked_unit.path().join(DKMS_DIR).join(UNIT),
        )
        .unwrap();
        assert!(!has_dkms_copy(linked_unit.path(), KERNEL_A, "hm1092"));

        // The copy outside kernel/ still counts under a linked tree.
        let outside = scratch();
        kernel(outside.path(), KERNEL_A, true, HM1092_DKMS, "");
        fs::create_dir_all(outside.path().join("var/lib")).unwrap();
        symlink(
            elsewhere.path().join(DKMS_DIR),
            outside.path().join(DKMS_DIR),
        )
        .unwrap();
        assert!(has_dkms_copy(outside.path(), KERNEL_A, "hm1092"));
    }

    // Recorded as installed but absent from modules.dep: nothing to count.
    #[test]
    fn test_dkms_record_absent_from_modules_dep_is_not_counted() {
        let tmp = scratch();
        kernel(tmp.path(), KERNEL_A, true, IN_TREE_DEP, "");
        dkms_installed_hm1092(tmp.path(), KERNEL_A);
        assert!(!has_dkms_copy(tmp.path(), KERNEL_A, "hm1092"));
        let facts = SystemFacts::read(tmp.path());
        assert_eq!(
            check_dkms_built(&built_spec(), &facts),
            Err(format!("kernel {KERNEL_A}: hm1092 not built"))
        );
    }

    // End to end on two 7.3 kernels: one in place with its record, one
    // under updates/dkms.
    #[test]
    fn test_dkms_built_on_an_in_place_and_an_updates_kernel() {
        let tmp = scratch();
        kernel(tmp.path(), KERNEL_A, true, IN_PLACE_DEP, "");
        kernel(tmp.path(), KERNEL_B, true, HM1092_DKMS, "");
        dkms_installed_hm1092(tmp.path(), KERNEL_A);
        let facts = SystemFacts::read(tmp.path());
        assert_eq!(
            check_dkms_built(&built_spec(), &facts),
            Ok(vec![KERNEL_B.to_string(), KERNEL_A.to_string()])
        );
    }

    // Caps: 256 entries under the tree are read, one more and the tree is
    // ignored; the same for 64 entries in a module/ folder.
    #[test]
    fn test_dkms_tree_over_a_cap_is_ignored() {
        let units_over = |junk: usize| {
            let tmp = scratch();
            kernel(tmp.path(), KERNEL_A, true, IN_PLACE_DEP, "");
            dkms_installed_hm1092(tmp.path(), KERNEL_A);
            for i in 0..junk {
                fs::write(tmp.path().join(DKMS_DIR).join(format!("junk-{i}")), "").unwrap();
            }
            has_dkms_copy(tmp.path(), KERNEL_A, "hm1092")
        };
        assert!(units_over(MAX_DKMS_UNITS - 1));
        assert!(!units_over(MAX_DKMS_UNITS));

        let files_over = |junk: usize| {
            let tmp = scratch();
            kernel(tmp.path(), KERNEL_A, true, IN_PLACE_DEP, "");
            let names: Vec<String> = (0..junk).map(|i| format!("junk-{i}")).collect();
            let mut files: Vec<&str> = names.iter().map(String::as_str).collect();
            files.push("hm1092.ko.zst");
            dkms_build(tmp.path(), UNIT, KERNEL_A, &files);
            dkms_install(tmp.path(), UNIT, KERNEL_A);
            has_dkms_copy(tmp.path(), KERNEL_A, "hm1092")
        };
        assert!(files_over(MAX_DKMS_MODULE_FILES - 1));
        assert!(!files_over(MAX_DKMS_MODULE_FILES));
    }
}

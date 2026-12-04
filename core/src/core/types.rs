use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

use crate::error::DropletError;

/// Longest droplet name.
const DROPLET_NAME_MAX_LEN: usize = 64;

/// Droplet name, `^[a-z0-9][a-z0-9_-]{0,63}$`, ASCII only (D2). It enters
/// a root path (`40-droplet-<name>.lua`), so it is checked on
/// deserialization too: a droplet with a bad name never loads.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DropletName(String);

fn is_droplet_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= DROPLET_NAME_MAX_LEN
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

impl DropletName {
    pub fn new(name: String) -> Result<Self, DropletError> {
        if !is_droplet_name(&name) {
            return Err(DropletError::InvalidDropletName(name));
        }
        Ok(Self(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for DropletName {
    type Error = DropletError;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        Self::new(name)
    }
}

impl From<DropletName> for String {
    fn from(name: DropletName) -> Self {
        name.0
    }
}

impl FromStr for DropletName {
    type Err = DropletError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s.to_string())
    }
}

impl fmt::Display for DropletName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DropletVersion(u32);

impl DropletVersion {
    #[allow(dead_code)]
    pub fn new(version: u32) -> Self {
        Self(version)
    }

    pub fn as_u32(&self) -> u32 {
        self.0
    }
}

impl fmt::Display for DropletVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PciVendorId(String);

impl PciVendorId {
    pub fn new(id: String) -> Result<Self, DropletError> {
        let normalized = id.to_lowercase().trim_start_matches("0x").to_string();
        if normalized.len() != 4 || !normalized.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(DropletError::InvalidPciVendorId(id));
        }
        Ok(Self(normalized))
    }

    #[allow(dead_code)]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for PciVendorId {
    type Err = DropletError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s.to_string())
    }
}

impl fmt::Display for PciVendorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PciDeviceId(String);

impl PciDeviceId {
    pub fn new(id: String) -> Result<Self, DropletError> {
        let normalized = id.to_lowercase().trim_start_matches("0x").to_string();
        if normalized.len() != 4 || !normalized.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(DropletError::InvalidPciDeviceId(id));
        }
        Ok(Self(normalized))
    }

    #[allow(dead_code)]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for PciDeviceId {
    type Err = DropletError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s.to_string())
    }
}

impl fmt::Display for PciDeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PciClass(String);

impl PciClass {
    pub fn new(class: String) -> Result<Self, DropletError> {
        let normalized = class.to_lowercase().trim_start_matches("0x").to_string();
        if normalized.len() < 4 || !normalized.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(DropletError::InvalidPciClass(class));
        }
        Ok(Self(normalized[..4].to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn starts_with(&self, prefix: &str) -> bool {
        self.0.starts_with(prefix)
    }
}

impl FromStr for PciClass {
    type Err = DropletError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s.to_string())
    }
}

impl fmt::Display for PciClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Name of a git repository of droplets. It names the cache folder and is
/// passed to git, so it is ASCII letters, digits, `-` and `_` only, and
/// never starts with `-` (Q18). Validated on deserialization: a
/// `repos.yaml` with a bad name fails to load.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RepoName(String);

impl RepoName {
    pub fn new(name: String) -> Result<Self, DropletError> {
        let allowed = name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if name.is_empty() || !allowed || name.starts_with('-') {
            return Err(DropletError::InvalidRepoName(name));
        }
        Ok(Self(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RepoName {
    type Error = DropletError;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        Self::new(name)
    }
}

impl From<RepoName> for String {
    fn from(name: RepoName) -> Self {
        name.0
    }
}

/// URL of a git repository of droplets: `https://` only, then printable
/// ASCII with no space (Q18). Validated at `repo add` and on
/// deserialization, before git is ever started for it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RepoUrl(String);

impl RepoUrl {
    pub fn new(url: String) -> Result<Self, DropletError> {
        let Some(rest) = url.strip_prefix("https://") else {
            return Err(DropletError::RepoRefused(
                "repository URL must start with https://".to_string(),
            ));
        };
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(DropletError::RepoRefused(format!(
                "repository URL '{}' must be printable ASCII with no space",
                url.escape_debug()
            )));
        }
        Ok(Self(url))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Read as text, as the GUI shows it.
impl std::ops::Deref for RepoUrl {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RepoUrl {
    type Error = DropletError;

    fn try_from(url: String) -> Result<Self, Self::Error> {
        Self::new(url)
    }
}

impl From<RepoUrl> for String {
    fn from(url: RepoUrl) -> Self {
        url.0
    }
}

impl fmt::Display for RepoUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for RepoName {
    type Err = DropletError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s.to_string())
    }
}

impl fmt::Display for RepoName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// ACPI hardware ID (`_HID`), compared exactly, never as a pattern.
///
/// Two shapes are accepted: an ACPI ID (4 upper-case letters or digits, then
/// 4 upper-case hex digits, e.g. `OVTI08F4`) or a PNP ID (3 upper-case
/// letters, then 4 upper-case hex digits, e.g. `PNP0C02`). Validated on
/// deserialization, so a droplet with a bad ID fails to load.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AcpiHid(String);

impl AcpiHid {
    pub fn new(id: String) -> Result<Self, DropletError> {
        if is_acpi_id(&id) || is_pnp_id(&id) {
            Ok(Self(id))
        } else {
            Err(DropletError::InvalidAcpiHid(id))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn is_upper_hex(b: &u8) -> bool {
    b.is_ascii_digit() || (b'A'..=b'F').contains(b)
}

fn is_acpi_id(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 8
        && b[..4]
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && b[4..].iter().all(is_upper_hex)
}

fn is_pnp_id(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 7 && b[..3].iter().all(u8::is_ascii_uppercase) && b[3..].iter().all(is_upper_hex)
}

impl TryFrom<String> for AcpiHid {
    type Error = DropletError;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        Self::new(id)
    }
}

impl From<AcpiHid> for String {
    fn from(hid: AcpiHid) -> Self {
        hid.0
    }
}

impl FromStr for AcpiHid {
    type Err = DropletError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s.to_string())
    }
}

impl fmt::Display for AcpiHid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Linux kernel version `X.Y[.Z][-rcN]`, compared by number. A release
/// candidate sorts before its final release (`7.3-rc2 < 7.3 == 7.3.0`).
///
/// In a droplet (`conditions.kernel.min`) only that strict shape loads. The
/// version of an installed kernel is read from its release name with
/// [`KernelVersion::from_release`].
#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct KernelVersion {
    text: String,
    major: u32,
    minor: u32,
    patch: u32,
    rc: Option<u32>,
}

/// Longest version accepted in a droplet.
const KERNEL_VERSION_MAX_LEN: usize = 32;
/// Longest kernel release name (`/usr/lib/modules/<release>`) read.
pub const KERNEL_RELEASE_MAX_LEN: usize = 128;

impl KernelVersion {
    /// Strict form, for droplet files: `X.Y`, `X.Y.Z`, optionally `-rcN`.
    pub fn new(text: String) -> Result<Self, DropletError> {
        if text.len() > KERNEL_VERSION_MAX_LEN {
            return Err(DropletError::InvalidKernelVersion(text));
        }
        let (numbers, rc) = match text.split_once('-') {
            Some((numbers, suffix)) => match parse_rc(suffix) {
                Some(rc) => (numbers, Some(rc)),
                None => return Err(DropletError::InvalidKernelVersion(text)),
            },
            None => (text.as_str(), None),
        };
        let Some((major, minor, patch)) = parse_numbers(numbers) else {
            return Err(DropletError::InvalidKernelVersion(text));
        };
        Ok(Self {
            text: text.clone(),
            major,
            minor,
            patch,
            rc,
        })
    }

    /// Version of an installed kernel from its release name, for example
    /// `7.2.15-arch1-1` or `6.13.0-rc1-1-mainline`: the leading numbers and
    /// an `-rcN` right after them; the local suffix is ignored. `None` when
    /// the name does not start that way.
    pub fn from_release(release: &str) -> Option<Self> {
        if release.len() > KERNEL_RELEASE_MAX_LEN {
            return None;
        }
        let mut parts = release.split('-');
        let numbers = parts.next()?;
        let (major, minor, patch) = parse_numbers(numbers)?;
        let rc = parts.next().and_then(parse_rc);
        let text = match rc {
            Some(rc) => format!("{major}.{minor}.{patch}-rc{rc}"),
            None => format!("{major}.{minor}.{patch}"),
        };
        Some(Self {
            text,
            major,
            minor,
            patch,
            rc,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// True for a kernel series in a droplet (`kernel.dkms_built.series`):
    /// `X.Y`, with no patch number and no `-rcN`.
    pub fn is_series(&self) -> bool {
        self.rc.is_none() && self.text.split('.').count() == 2
    }

    /// True when this version is of `series`: the same `X.Y`, whatever the
    /// patch number or `-rcN` (`7.3.6` and `7.3.0-rc1` are of `7.3`).
    pub fn in_series(&self, series: &KernelVersion) -> bool {
        self.major == series.major && self.minor == series.minor
    }

    fn key(&self) -> (u32, u32, u32) {
        (self.major, self.minor, self.patch)
    }
}

/// `X.Y` or `X.Y.Z`, each part 1 to 5 ASCII digits.
fn parse_numbers(numbers: &str) -> Option<(u32, u32, u32)> {
    let parts: Vec<&str> = numbers.split('.').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let mut values = [0u32; 3];
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() || part.len() > 5 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        values[i] = part.parse().ok()?;
    }
    Some((values[0], values[1], values[2]))
}

/// `rcN`, N being 1 to 3 ASCII digits.
fn parse_rc(suffix: &str) -> Option<u32> {
    let digits = suffix.strip_prefix("rc")?;
    if digits.is_empty() || digits.len() > 3 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

impl PartialEq for KernelVersion {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for KernelVersion {}

impl PartialOrd for KernelVersion {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for KernelVersion {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        self.key()
            .cmp(&other.key())
            .then(match (self.rc, other.rc) {
                (Some(a), Some(b)) => a.cmp(&b),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            })
    }
}

impl TryFrom<String> for KernelVersion {
    type Error = DropletError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::new(text)
    }
}

impl From<KernelVersion> for String {
    fn from(version: KernelVersion) -> Self {
        version.text
    }
}

impl FromStr for KernelVersion {
    type Err = DropletError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s.to_string())
    }
}

impl fmt::Debug for KernelVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KernelVersion({:?})", self.text)
    }
}

impl fmt::Display for KernelVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.text)
    }
}

/// Longest kernel module name: `MODULE_NAME_LEN` is 64 minus the size of
/// a pointer, NUL included, on 64-bit kernels.
const MODULE_NAME_MAX_LEN: usize = 55;

/// Kernel module name, `[a-z0-9_-]+`. `-` and `_` name the same module:
/// the name is kept with `_` only, as the kernel does.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ModuleName(String);

impl ModuleName {
    pub fn new(name: String) -> Result<Self, DropletError> {
        if name.is_empty()
            || name.len() > MODULE_NAME_MAX_LEN
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            return Err(DropletError::InvalidModuleName(name));
        }
        Ok(Self(name.replace('-', "_")))
    }

    /// The name with `_` only.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ModuleName {
    type Error = DropletError;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        Self::new(name)
    }
}

impl From<ModuleName> for String {
    fn from(name: ModuleName) -> Self {
        name.0
    }
}

impl FromStr for ModuleName {
    type Err = DropletError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s.to_string())
    }
}

impl fmt::Display for ModuleName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Longest package name accepted.
const PACKAGE_NAME_MAX_LEN: usize = 128;

/// pacman package name: lower-case letters, digits and `@._+-`, never
/// starting with `-` or `.`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PackageName(String);

impl PackageName {
    pub fn new(name: String) -> Result<Self, DropletError> {
        let valid = !name.is_empty()
            && name.len() <= PACKAGE_NAME_MAX_LEN
            && !name.starts_with('-')
            && !name.starts_with('.')
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"@._+-".contains(&b));
        if !valid {
            return Err(DropletError::InvalidPackageName(name));
        }
        Ok(Self(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PackageName {
    type Error = DropletError;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        Self::new(name)
    }
}

impl From<PackageName> for String {
    fn from(name: PackageName) -> Self {
        name.0
    }
}

impl FromStr for PackageName {
    type Err = DropletError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s.to_string())
    }
}

impl fmt::Display for PackageName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Longest part of a payload path or of a `files:` target, file or folder.
const PATH_PART_MAX_LEN: usize = 128;

/// One part of a path, file or folder: `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`.
/// Never empty, `.` or `..`, never hidden, never a control byte.
fn is_path_part(part: &str) -> bool {
    let b = part.as_bytes();
    !b.is_empty()
        && b.len() <= PATH_PART_MAX_LEN
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(c))
}

/// The only folder the patcher writes in, and the only file shape (D1).
const PATCH_TARGET_PREFIX: &str = "/etc/hyprnux/hyprland.d/40-droplet-";
const PATCH_TARGET_SUFFIX: &str = ".lua";

/// A `patches:` key: `/etc/hyprnux/hyprland.d/40-droplet-<name>.lua`, the
/// name being a valid droplet name (D1, D2). Any other path, relative or
/// not canonical, is refused on deserialization; [`Droplet::validate`]
/// then checks that the name is the droplet's own.
///
/// [`Droplet::validate`]: crate::core::droplet::Droplet::validate
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PatchTarget(String);

impl PatchTarget {
    pub fn new(path: String) -> Result<Self, DropletError> {
        match patch_target_name(&path) {
            Some(name) if is_droplet_name(name) => Ok(Self(path)),
            _ => Err(DropletError::InvalidPatchTarget(path)),
        }
    }

    /// The one target `droplet` may patch.
    pub fn for_droplet(droplet: &DropletName) -> Self {
        Self(format!(
            "{PATCH_TARGET_PREFIX}{}{PATCH_TARGET_SUFFIX}",
            droplet.as_str()
        ))
    }

    /// The droplet name inside the file name.
    pub fn droplet_name(&self) -> &str {
        patch_target_name(&self.0).unwrap_or_default()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn patch_target_name(path: &str) -> Option<&str> {
    path.strip_prefix(PATCH_TARGET_PREFIX)?
        .strip_suffix(PATCH_TARGET_SUFFIX)
}

impl TryFrom<String> for PatchTarget {
    type Error = DropletError;

    fn try_from(path: String) -> Result<Self, Self::Error> {
        Self::new(path)
    }
}

impl From<PatchTarget> for String {
    fn from(target: PatchTarget) -> Self {
        target.0
    }
}

impl fmt::Display for PatchTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Most parts in a payload path (`patches/x.lua` has two).
const REL_PATH_MAX_PARTS: usize = 4;

/// A payload path inside the droplet folder: `file:` of a patch and
/// `source` of `files:` (D16). Relative, canonical (no empty part, `.` or
/// `..`, no trailing `/`), 1 to 4 parts that each follow the path part
/// rule; never normalised. Links and owners are checked when the payload
/// is opened, not here.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RelPath(String);

impl RelPath {
    pub fn new(path: String) -> Result<Self, DropletError> {
        let parts = path.split('/').count();
        if parts > REL_PATH_MAX_PARTS || !path.split('/').all(is_path_part) {
            return Err(DropletError::InvalidRelPath(path));
        }
        Ok(Self(path))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<std::path::Path> for RelPath {
    fn as_ref(&self) -> &std::path::Path {
        std::path::Path::new(&self.0)
    }
}

impl TryFrom<String> for RelPath {
    type Error = DropletError;

    fn try_from(path: String) -> Result<Self, Self::Error> {
        Self::new(path)
    }
}

impl From<RelPath> for String {
    fn from(path: RelPath) -> Self {
        path.0
    }
}

impl fmt::Display for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// `files:` allow-list (D3): libcamera tuning files, one sub-folder at
/// most, and WirePlumber drop-ins, no sub-folder.
const LIBCAMERA_IPA_DIR: &str = "/etc/libcamera/ipa/";
const LIBCAMERA_EXTENSION: &str = ".yaml";
const WIREPLUMBER_CONF_DIR: &str = "/etc/wireplumber/wireplumber.conf.d/";
const WIREPLUMBER_EXTENSION: &str = ".conf";

/// A `files:` target (D3): `/etc/libcamera/ipa/[<folder>/]<name>.yaml` or
/// `/etc/wireplumber/wireplumber.conf.d/<name>.conf`. The file name and the
/// one folder under `/etc/libcamera/ipa/` follow the path part rule (Q7):
/// never `.`, `..` or empty. Anything else, `/etc/hyprnux/` included, is
/// refused on deserialization.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SystemPath(String);

impl SystemPath {
    pub fn new(path: String) -> Result<Self, DropletError> {
        let valid = if let Some(rest) = path.strip_prefix(LIBCAMERA_IPA_DIR) {
            match rest.split_once('/') {
                None => is_file_name(rest, LIBCAMERA_EXTENSION),
                Some((dir, file)) => is_path_part(dir) && is_file_name(file, LIBCAMERA_EXTENSION),
            }
        } else if let Some(file) = path.strip_prefix(WIREPLUMBER_CONF_DIR) {
            is_file_name(file, WIREPLUMBER_EXTENSION)
        } else {
            false
        };
        if !valid {
            return Err(DropletError::InvalidSystemPath(path));
        }
        Ok(Self(path))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The folders above this target, under `/etc`, outermost first: the
    /// ones the engine may create for it (D6), and no other.
    pub fn creatable_dirs(&self) -> Vec<CreatableDir> {
        self.0
            .match_indices('/')
            .skip(2)
            .map(|(end, _)| CreatableDir(self.0[..end].to_string()))
            .collect()
    }
}

fn is_file_name(name: &str, extension: &str) -> bool {
    is_path_part(name) && name.ends_with(extension)
}

impl TryFrom<String> for SystemPath {
    type Error = DropletError;

    fn try_from(path: String) -> Result<Self, Self::Error> {
        Self::new(path)
    }
}

impl From<SystemPath> for String {
    fn from(path: SystemPath) -> Self {
        path.0
    }
}

impl fmt::Display for SystemPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The fixed folders of D6; the one level under `/etc/libcamera/ipa/` is
/// checked by the path part rule.
const CREATABLE_DIRS: [&str; 4] = [
    "/etc/libcamera",
    "/etc/libcamera/ipa",
    "/etc/wireplumber",
    "/etc/wireplumber/wireplumber.conf.d",
];

/// A folder the engine may create for a `files:` target (D6, W4):
/// `/etc/libcamera`, `/etc/libcamera/ipa`, `/etc/libcamera/ipa/<folder>`,
/// `/etc/wireplumber` or `/etc/wireplumber/wireplumber.conf.d`. The one
/// `<folder>` follows the path part rule (Q7): never `.`, `..` or empty.
/// The patcher creates none (D1).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CreatableDir(String);

impl CreatableDir {
    pub fn new(path: String) -> Result<Self, DropletError> {
        let valid = CREATABLE_DIRS.contains(&path.as_str())
            || path
                .strip_prefix(LIBCAMERA_IPA_DIR)
                .is_some_and(is_path_part);
        if !valid {
            return Err(DropletError::InvalidCreatableDir(path));
        }
        Ok(Self(path))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Number of parts: the deepest folder is removed first (W10).
    pub fn depth(&self) -> usize {
        self.0.matches('/').count()
    }
}

impl fmt::Display for CreatableDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The modes a `files:` entry may ask for (D3), read as text: `"0644"`.
/// An unquoted `0644` reads as the same text, never as a number.
const FILE_MODES: [(&str, u32); 3] = [("0644", 0o644), ("0640", 0o640), ("0600", 0o600)];

/// Mode of a file the engine creates: `0644` (the default), `0640` or
/// `0600`. Never setuid, setgid, executable or writable by group or others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct FileMode(u32);

impl FileMode {
    pub fn new(text: String) -> Result<Self, DropletError> {
        FILE_MODES
            .iter()
            .find(|(name, _)| *name == text)
            .map(|(_, bits)| Self(*bits))
            .ok_or_else(|| DropletError::InvalidFileMode(text))
    }

    pub fn as_u32(&self) -> u32 {
        self.0
    }

    /// `0600`: read and written by its owner only (the journal, D13).
    pub const fn owner_only() -> Self {
        Self(0o600)
    }
}

impl Default for FileMode {
    fn default() -> Self {
        Self(0o644)
    }
}

impl TryFrom<String> for FileMode {
    type Error = DropletError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::new(text)
    }
}

impl From<FileMode> for String {
    fn from(mode: FileMode) -> Self {
        mode.to_string()
    }
}

impl fmt::Display for FileMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04o}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_droplet_name_valid() {
        assert!(DropletName::new("nvidia".to_string()).is_ok());
        assert!(DropletName::new("nvidia-rtx50xx".to_string()).is_ok());
        assert!(DropletName::new("intel_wifi".to_string()).is_ok());
    }

    #[test]
    fn test_droplet_name_invalid() {
        assert!(DropletName::new("".to_string()).is_err());
        assert!(DropletName::new("nvidia/foo".to_string()).is_err());
        assert!(DropletName::new("nvidia foo".to_string()).is_err());
    }

    // T53 (type side, D2): `^[a-z0-9][a-z0-9_-]{0,63}$`, ASCII, checked
    // by `new` and on deserialization.
    #[test]
    fn test_t53_droplet_name_shape() {
        let long = "a".repeat(65);
        for bad in [
            "../x",
            "a/b",
            "é",
            "Nvidia",
            "a.b",
            "-a",
            "_a",
            long.as_str(),
            "",
        ] {
            assert!(
                DropletName::new(bad.to_string()).is_err(),
                "{bad:?} should be refused"
            );
            assert!(
                serde_yaml::from_str::<DropletName>(&format!("\"{bad}\"")).is_err(),
                "{bad:?} should be refused on deserialization"
            );
        }
        let max = "a".repeat(64);
        for ok in ["intel-ipu6-camera", "intel_wifi", "0a", max.as_str()] {
            assert_eq!(DropletName::new(ok.to_string()).unwrap().as_str(), ok);
            let named: DropletName = serde_yaml::from_str(&format!("\"{ok}\"")).unwrap();
            assert_eq!(named.as_str(), ok);
        }
    }

    #[test]
    fn test_pci_vendor_id_valid() {
        assert_eq!(
            PciVendorId::new("10de".to_string()).unwrap().as_str(),
            "10de"
        );
        assert_eq!(
            PciVendorId::new("0x10de".to_string()).unwrap().as_str(),
            "10de"
        );
        assert_eq!(
            PciVendorId::new("10DE".to_string()).unwrap().as_str(),
            "10de"
        );
    }

    #[test]
    fn test_pci_vendor_id_invalid() {
        assert!(PciVendorId::new("xyz".to_string()).is_err());
        assert!(PciVendorId::new("10d".to_string()).is_err());
        assert!(PciVendorId::new("10dee".to_string()).is_err());
    }

    #[test]
    fn test_pci_class_valid() {
        assert_eq!(PciClass::new("0300".to_string()).unwrap().as_str(), "0300");
        assert_eq!(
            PciClass::new("0x030000".to_string()).unwrap().as_str(),
            "0300"
        );
    }

    #[test]
    fn test_pci_class_starts_with() {
        let class = PciClass::new("0300".to_string()).unwrap();
        assert!(class.starts_with("03"));
        assert!(class.starts_with("0300"));
        assert!(!class.starts_with("04"));
    }
}

#[cfg(test)]
mod acpi_hid_tests {
    use super::*;

    #[test]
    fn test_acpi_hid_valid() {
        for id in ["OVTI08F4", "INTC10B2", "INTC10B3", "INT3472", "PNP0C02"] {
            assert_eq!(AcpiHid::new(id.to_string()).unwrap().as_str(), id);
        }
    }

    // T6: lower case, too short, glob, empty, padded, lower-case hex tail.
    #[test]
    fn test_acpi_hid_invalid() {
        for id in [
            "ovti08f4",
            "OVTI08F",
            "OVTI*",
            "OVTI08F*",
            "",
            " OVTI08F4",
            "OVTI08F4 ",
            "OVTI08f4",
            "OVTI08F40",
            "INT347",
            "int3472",
        ] {
            assert!(
                AcpiHid::new(id.to_string()).is_err(),
                "{id:?} should be refused"
            );
        }
    }

    #[test]
    fn test_acpi_hid_serde_validates() {
        let ok: AcpiHid = serde_yaml::from_str("OVTI08F4").unwrap();
        assert_eq!(ok.as_str(), "OVTI08F4");
        assert!(serde_yaml::from_str::<AcpiHid>("ovti08f4").is_err());
        assert_eq!(serde_yaml::to_string(&ok).unwrap().trim(), "OVTI08F4");
    }
}

#[cfg(test)]
mod kernel_type_tests {
    use super::*;

    fn v(text: &str) -> KernelVersion {
        KernelVersion::new(text.to_string()).unwrap()
    }

    // A series is X.Y only; a kernel is of a series by its X.Y.
    #[test]
    fn test_kernel_series() {
        let v = |t: &str| KernelVersion::new(t.to_string()).unwrap();
        assert!(v("7.3").is_series());
        assert!(!v("7.3.4").is_series());
        assert!(!v("7.3-rc1").is_series());
        let series = v("7.3");
        for release in ["7.3.6-arch1-2", "7.3.0-rc1-1-mainline", "7.3.4-arch1-2"] {
            let kernel = KernelVersion::from_release(release).unwrap();
            assert!(kernel.in_series(&series), "{release}");
        }
        for release in ["7.4.1-arch1-1", "6.19.8-arch1-1", "17.3.0-1"] {
            let kernel = KernelVersion::from_release(release).unwrap();
            assert!(!kernel.in_series(&series), "{release}");
        }
    }

    // T13: numeric order, -rc before the final release
    #[test]
    fn test_kernel_version_order() {
        assert!(v("6.9") < v("6.10"));
        assert!(v("6.19.8") < v("6.19.10"));
        assert!(v("6.19.10") < v("7.0"));
        assert!(v("7.3-rc1") < v("7.3-rc2"));
        assert!(v("7.3-rc2") < v("7.3"));
        assert!(v("7.3.0-rc9") < v("7.3.0"));
        assert!(v("7.2.15") < v("7.3-rc1"));
        assert_eq!(v("7.3"), v("7.3.0"));
        assert_eq!(v("7.3").as_str(), "7.3");
    }

    // T13: invalid strings refused
    #[test]
    fn test_kernel_version_invalid() {
        for text in [
            "",
            "7",
            "7.",
            ".7",
            "7.3.",
            "7.3.0.1",
            "v7.3",
            "7.3 ",
            " 7.3",
            "+7.3",
            "7.-3",
            "7.3-rc",
            "7.3-rc1-1",
            "7.3-arch1",
            "7.3rc1",
            "7.3-RC1",
            "7.3-rc1234",
            "123456.0",
            "7.x",
            "7.3.0-rc1-1-mainline",
            "0000000000000000000000000000007.3",
        ] {
            assert!(
                KernelVersion::new(text.to_string()).is_err(),
                "{text:?} should be refused"
            );
        }
    }

    #[test]
    fn test_kernel_version_serde_validates() {
        let ok: KernelVersion = serde_yaml::from_str("\"6.19.8\"").unwrap();
        assert_eq!(ok, v("6.19.8"));
        assert_eq!(serde_yaml::to_string(&ok).unwrap().trim(), "6.19.8");
        assert!(serde_yaml::from_str::<KernelVersion>("\"6.19.8-arch1\"").is_err());
        assert!(serde_yaml::from_str::<KernelVersion>("6").is_err());
    }

    #[test]
    fn test_kernel_version_from_release() {
        let arch = KernelVersion::from_release("7.2.15-arch1-1").unwrap();
        assert_eq!(arch, v("7.2.15"));
        assert_eq!(arch.as_str(), "7.2.15");
        let mainline = KernelVersion::from_release("6.13.0-rc1-1-mainline").unwrap();
        assert_eq!(mainline, v("6.13-rc1"));
        assert!(mainline < v("6.13"));
        assert_eq!(
            KernelVersion::from_release("6.12.10-1-lts").unwrap(),
            v("6.12.10")
        );
        assert_eq!(KernelVersion::from_release("7.3").unwrap(), v("7.3"));
        for bad in ["", "arch1", "7", "7.x.1-arch1", "-7.3", "7..3"] {
            assert!(KernelVersion::from_release(bad).is_none(), "{bad:?}");
        }
        assert!(KernelVersion::from_release(&format!("7.3.0-{}", "a".repeat(130))).is_none());
    }

    // T16 (type side): `-` and `_` name the same module
    #[test]
    fn test_module_name_dash_is_underscore() {
        let dash = ModuleName::new("gpio-usbio".to_string()).unwrap();
        let underscore = ModuleName::new("gpio_usbio".to_string()).unwrap();
        assert_eq!(dash, underscore);
        assert_eq!(dash.as_str(), "gpio_usbio");
        assert_eq!(serde_yaml::to_string(&dash).unwrap().trim(), "gpio_usbio");
    }

    #[test]
    fn test_module_name_invalid() {
        for name in [
            "",
            "OV08X40",
            "ov08x40.ko",
            "../ov08x40",
            "ov08x40 ",
            "ov/08x40",
            "ov08x40*",
            "é",
        ] {
            assert!(
                ModuleName::new(name.to_string()).is_err(),
                "{name:?} should be refused"
            );
        }
        assert!(ModuleName::new("a".repeat(55)).is_ok());
        assert!(ModuleName::new("a".repeat(56)).is_err());
        assert!(serde_yaml::from_str::<ModuleName>("Usbio").is_err());
    }

    #[test]
    fn test_package_name() {
        for ok in [
            "libcamera",
            "pipewire-libcamera",
            "lib32-foo",
            "gtk+3",
            "foo@bar",
            "a.b_c",
        ] {
            assert_eq!(PackageName::new(ok.to_string()).unwrap().as_str(), ok);
        }
        for bad in [
            "",
            "-rf",
            ".hidden",
            "LibCamera",
            "foo bar",
            "foo/bar",
            "foo;bar",
            "foo\nbar",
            "café",
        ] {
            assert!(
                PackageName::new(bad.to_string()).is_err(),
                "{bad:?} should be refused"
            );
        }
        assert!(PackageName::new("a".repeat(129)).is_err());
        assert!(serde_yaml::from_str::<PackageName>("\"-Syu\"").is_err());
    }
}

#[cfg(test)]
mod path_type_tests {
    use super::*;

    // D1: the one patch target shape; the name inside is a droplet name.
    #[test]
    fn test_patch_target() {
        let target =
            PatchTarget::new("/etc/hyprnux/hyprland.d/40-droplet-intel_wifi.lua".to_string())
                .unwrap();
        assert_eq!(target.droplet_name(), "intel_wifi");
        assert_eq!(
            target.as_str(),
            "/etc/hyprnux/hyprland.d/40-droplet-intel_wifi.lua"
        );
        assert_eq!(
            PatchTarget::for_droplet(&DropletName::new("intel_wifi".to_string()).unwrap()),
            target
        );
        for bad in [
            "/etc/hyprnux/hyprland.d/40-droplet-.lua",
            "/etc/hyprnux/hyprland.d/40-droplet-a/b.lua",
            "/etc/hyprnux/hyprland.d/40-droplet-A.lua",
            "/etc/hyprnux/hyprland.d/40-droplet-a.b.lua",
            "/etc/hyprnux/hyprland.d/40-droplet-a.lua.lua",
            "/etc/hyprnux/hyprland.d/41-droplet-a.lua",
            "/etc/hyprnux/hyprland.d/40-droplet-a.lua\n",
            " /etc/hyprnux/hyprland.d/40-droplet-a.lua",
            "/usr/share/hyprnux/hyprland.d/40-droplet-a.lua",
        ] {
            assert!(
                PatchTarget::new(bad.to_string()).is_err(),
                "{bad:?} should be refused"
            );
        }
        assert!(PatchTarget::new(format!(
            "/etc/hyprnux/hyprland.d/40-droplet-{}.lua",
            "a".repeat(65)
        ))
        .is_err());
        let yaml = serde_yaml::to_string(&target).unwrap();
        assert_eq!(serde_yaml::from_str::<PatchTarget>(&yaml).unwrap(), target);
    }

    // D16: relative, canonical, short; never normalised.
    #[test]
    fn test_rel_path() {
        for ok in [
            "patches/hyprland.lua",
            "files/ov08x40.yaml",
            "a",
            "a/b/c/d.e",
        ] {
            let path = RelPath::new(ok.to_string()).unwrap();
            assert_eq!(path.as_str(), ok);
            assert_eq!(path.as_ref(), std::path::Path::new(ok));
        }
        let long = "a".repeat(129);
        for bad in [
            "",
            "/etc/shadow",
            "../x",
            "a/../x",
            "./a",
            "a/./b",
            "a//b",
            "a/",
            ".a",
            "a/.b",
            "-a",
            "a b",
            "a\\b",
            "a\0b",
            "a\nb",
            "é",
            "~/x",
            "a/b/c/d/e",
            long.as_str(),
        ] {
            assert!(
                RelPath::new(bad.to_string()).is_err(),
                "{bad:?} should be refused"
            );
        }
        assert!(serde_yaml::from_str::<RelPath>("\"../x\"").is_err());
    }

    // D3 and the Q7 addition: two folders, one sub-folder at most under
    // libcamera, extensions by folder, names by one rule.
    #[test]
    fn test_system_path() {
        for ok in [
            "/etc/libcamera/ipa/simple/ov08x40.yaml",
            "/etc/libcamera/ipa/ov08x40.yaml",
            "/etc/libcamera/ipa/ipu6/a.b.yaml",
            "/etc/wireplumber/wireplumber.conf.d/50-camera.conf",
        ] {
            assert_eq!(SystemPath::new(ok.to_string()).unwrap().as_str(), ok);
        }
        let long = format!("/etc/libcamera/ipa/{}.yaml", "a".repeat(124));
        for bad in [
            "",
            "/etc/libcamera/ipa/",
            "/etc/libcamera/ipa/.yaml",
            "/etc/libcamera/ipa/x.yml",
            "/etc/libcamera/ipa/x.conf",
            "/etc/libcamera/ipa/./x.yaml",
            "/etc/libcamera/ipa/../x.yaml",
            "/etc/libcamera/ipa//x.yaml",
            "/etc/libcamera/ipa/a/b/x.yaml",
            "/etc/libcamera/ipa/.a/x.yaml",
            "/etc/libcamera/ipa/x.yaml/",
            "/etc/libcamera/x.yaml",
            "/etc/wireplumber/wireplumber.conf.d/x.yaml",
            "/etc/wireplumber/wireplumber.conf.d/a/x.conf",
            "/etc/wireplumber/wireplumber.conf.d/.conf",
            "/etc/hyprnux/droplets/x.yaml",
            "/etc/hyprnux/hyprland.d/40-droplet-a.lua",
            "/etc/udev/rules.d/x.rules",
            "etc/libcamera/ipa/x.yaml",
            "/etc/libcamera/ipa/x\n.yaml",
            long.as_str(),
        ] {
            assert!(
                SystemPath::new(bad.to_string()).is_err(),
                "{bad:?} should be refused"
            );
        }
    }

    // D6 and the Q7 addition: the closed list of folders the engine may
    // create, the one level under libcamera by the name rule.
    #[test]
    fn test_creatable_dir() {
        for ok in [
            "/etc/libcamera",
            "/etc/libcamera/ipa",
            "/etc/libcamera/ipa/simple",
            "/etc/libcamera/ipa/a.b_c-1",
            "/etc/wireplumber",
            "/etc/wireplumber/wireplumber.conf.d",
        ] {
            assert_eq!(CreatableDir::new(ok.to_string()).unwrap().as_str(), ok);
        }
        let long = format!("/etc/libcamera/ipa/{}", "a".repeat(129));
        for bad in [
            "",
            "/",
            "/etc",
            "/etc/",
            "/etc/hyprnux",
            "/etc/hyprnux/droplets",
            "/etc/hyprnux/hyprland.d",
            "/etc/udev/rules.d",
            "/etc/libcamera/",
            "/etc/libcamera/ipa/",
            "/etc/libcamera/ipa/.",
            "/etc/libcamera/ipa/..",
            "/etc/libcamera/ipa/.a",
            "/etc/libcamera/ipa/a/b",
            "/etc/libcamera/ipa/a/",
            "/etc/libcamera/other",
            "/etc/wireplumber/wireplumber.conf.d/a",
            "/etc/wireplumber/other",
            "etc/libcamera",
            "/etc/libcamera/ipa/a\n",
            long.as_str(),
        ] {
            assert!(
                CreatableDir::new(bad.to_string()).is_err(),
                "{bad:?} should be refused"
            );
        }
    }

    // D6: the folders above a `files:` target, outermost first, all in
    // the closed list.
    #[test]
    fn test_system_path_creatable_dirs() {
        let dirs = |target: &str| -> Vec<String> {
            SystemPath::new(target.to_string())
                .unwrap()
                .creatable_dirs()
                .iter()
                .map(|d| d.as_str().to_string())
                .collect()
        };
        assert_eq!(
            dirs("/etc/libcamera/ipa/simple/x.yaml"),
            [
                "/etc/libcamera",
                "/etc/libcamera/ipa",
                "/etc/libcamera/ipa/simple"
            ]
        );
        assert_eq!(
            dirs("/etc/libcamera/ipa/x.yaml"),
            ["/etc/libcamera", "/etc/libcamera/ipa"]
        );
        assert_eq!(
            dirs("/etc/wireplumber/wireplumber.conf.d/50-camera.conf"),
            ["/etc/wireplumber", "/etc/wireplumber/wireplumber.conf.d"]
        );
        for target in [
            "/etc/libcamera/ipa/simple/x.yaml",
            "/etc/libcamera/ipa/x.yaml",
            "/etc/wireplumber/wireplumber.conf.d/50-camera.conf",
        ] {
            for dir in dirs(target) {
                assert!(CreatableDir::new(dir.clone()).is_ok(), "{dir}");
            }
        }
    }

    // D3: three modes only, read as text.
    #[test]
    fn test_file_mode() {
        for (text, bits) in [("0644", 0o644), ("0640", 0o640), ("0600", 0o600)] {
            let mode = FileMode::new(text.to_string()).unwrap();
            assert_eq!(mode.as_u32(), bits);
            let yaml = serde_yaml::to_string(&mode).unwrap();
            assert_eq!(serde_yaml::from_str::<FileMode>(&yaml).unwrap(), mode);
            assert_eq!(mode.to_string(), text);
        }
        assert_eq!(FileMode::default().as_u32(), 0o644);
        for bad in ["0666", "0755", "04644", "644", "0o644", "", "0644 "] {
            assert!(
                FileMode::new(bad.to_string()).is_err(),
                "{bad:?} should be refused"
            );
        }
        // Unquoted, the text is the same: never read as octal or decimal.
        assert_eq!(
            serde_yaml::from_str::<FileMode>("0644").unwrap().as_u32(),
            0o644
        );
        assert!(serde_yaml::from_str::<FileMode>("0666").is_err());
        assert!(serde_yaml::from_str::<FileMode>("420").is_err());
    }
}

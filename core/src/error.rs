use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DropletError {
    #[error("Failed to parse droplet YAML at {path}: {source}")]
    YamlParse {
        path: PathBuf,
        #[source]
        source: serde_yaml::Error,
    },

    #[error(
        "Invalid droplet name '{0}': must be 1 to 64 of a-z, 0-9, '_' or '-', \
         starting with a-z or 0-9"
    )]
    InvalidDropletName(String),

    #[error(
        "Invalid patch target '{0}': the only target is \
         /etc/hyprnux/hyprland.d/40-droplet-<droplet name>.lua"
    )]
    InvalidPatchTarget(String),

    #[error(
        "Invalid relative path '{0}': must be 1 to 4 parts inside the droplet folder, \
         each 1 to 128 of A-Z, a-z, 0-9, '.', '_' or '-', starting with a letter or digit"
    )]
    InvalidRelPath(String),

    #[error(
        "Invalid system path '{0}': must be /etc/libcamera/ipa/[<folder>/]<name>.yaml \
         or /etc/wireplumber/wireplumber.conf.d/<name>.conf"
    )]
    InvalidSystemPath(String),

    #[error(
        "Invalid created folder '{0}': must be /etc/libcamera, /etc/libcamera/ipa, \
         /etc/libcamera/ipa/<folder>, /etc/wireplumber or /etc/wireplumber/wireplumber.conf.d"
    )]
    InvalidCreatableDir(String),

    #[error("Invalid file mode '{0}': must be \"0644\", \"0640\" or \"0600\"")]
    InvalidFileMode(String),

    #[error("Invalid droplet '{droplet}': {reason}")]
    InvalidDroplet { droplet: String, reason: String },

    #[error("Invalid PCI vendor ID '{0}': must be 4 hex characters")]
    InvalidPciVendorId(String),

    #[error("Invalid PCI device ID '{0}': must be 4 hex characters")]
    InvalidPciDeviceId(String),

    #[error("Invalid PCI class '{0}': must be 4 hex characters")]
    InvalidPciClass(String),

    /// A `repos.yaml` entry or a local folder refused.
    #[error("{0}: refused")]
    RepoRefused(String),

    #[error(
        "Invalid ACPI hardware ID '{0}': must be 4 upper-case letters or digits \
         then 4 hex digits (OVTI08F4), or 3 upper-case letters then 4 hex digits (PNP0C02)"
    )]
    InvalidAcpiHid(String),

    #[error("Invalid kernel version '{0}': must be X.Y or X.Y.Z, optionally followed by -rcN")]
    InvalidKernelVersion(String),

    #[error("Invalid kernel module name '{0}': must be 1 to 55 of a-z, 0-9, '_' or '-'")]
    InvalidModuleName(String),

    #[error(
        "Invalid package name '{0}': must be lower-case letters, digits or @._+-, \
         not starting with '-' or '.'"
    )]
    InvalidPackageName(String),

    #[error("Refused to write {path}: {reason}")]
    WriteRefused { path: String, reason: String },

    #[error("Refused to read the payload {path}: {reason}")]
    PayloadRefused { path: String, reason: String },

    #[error("Droplet '{droplet}' stays applied, with its packages: kept {left}")]
    DisableIncomplete { droplet: String, left: String },

    /// A disable reverted every file, then pacman could not remove the
    /// packages: the droplet stays recorded, partial, with them (never
    /// retried with other options).
    #[error("{cause}: droplet '{droplet}' is partial (packages kept: {kept})")]
    PackagesKept {
        droplet: String,
        cause: Box<DropletError>,
        kept: String,
    },

    /// The old version of a droplet could not be taken out before its
    /// replacement: nothing of the new version was written, the
    /// droplet stays recorded `partial`, and `route` says exactly what to do.
    #[error(
        "droplet '{droplet}' was not brought to version {to}: version {from} could not be \
         taken out first, so nothing of version {to} was written and the droplet is \
         recorded partial. To get out: {route}"
    )]
    ReplaceBlocked {
        droplet: String,
        from: u32,
        to: u32,
        route: String,
    },

    #[error("Refused to write {0}: it already exists")]
    TargetExists(String),

    #[error("Refused to write {0}: the staging folder is on another filesystem")]
    CrossDevice(String),

    #[error("Writing {path} failed while {step}: {source}")]
    WriteFailed {
        path: String,
        step: &'static str,
        #[source]
        source: std::io::Error,
    },

    #[error("Hardware detection failed: {0}")]
    HardwareDetection(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Conflict: droplets '{a}' and '{b}' cannot coexist")]
    Conflict { a: String, b: String },

    #[error("Circular dependency detected: {cycle:?}")]
    CircularDependency { cycle: Vec<String> },

    #[error("Missing required droplet '{required}' for '{droplet}'")]
    MissingRequirement { droplet: String, required: String },

    #[error("Droplet '{droplet}' already applied to {file}")]
    AlreadyApplied { droplet: String, file: PathBuf },

    #[error("Marker not found for droplet '{droplet}' in {file}")]
    MarkerNotFound { droplet: String, file: PathBuf },

    /// The installed packages could not be read: a droplet with packages
    /// is refused before pacman starts.
    #[error("the pacman database cannot be read ({0}): droplets with packages are refused")]
    PackageDbUnreadable(String),

    /// pacman failed, or a signal was noted while it ran. The
    /// outcome says what was done about it; nothing is retried.
    #[error("pacman {action} failed ({status}): {outcome}")]
    PacmanFailed {
        action: &'static str,
        status: String,
        outcome: String,
    },

    /// pacman -S failed and the packages it added could not be removed:
    /// they stay installed, and the run records them as added.
    #[error(
        "pacman -S failed ({status}), and removing the packages it added failed \
         ({removal}): kept {}",
        package_list(.kept)
    )]
    PackagesLeft {
        status: String,
        removal: String,
        kept: Vec<crate::core::types::PackageName>,
    },

    /// The `kernel.dkms_built` check of a droplet failed once its packages
    /// were installed. The run rolls the droplet back.
    #[error(
        "DKMS did not build {modules} for kernel series {series}: {detail}. \
         Its DKMS package builds for {series}.x kernels only, and only for a \
         kernel whose headers are installed: on a {series}.x kernel, install \
         that kernel's headers (linux-headers for linux, linux-zen-headers for \
         linux-zen) then run hyprnux-droplet install again; on another series, \
         wait for an update of the package that covers it. dkms status lists \
         what DKMS built; {removal}"
    )]
    ModuleNotBuilt {
        modules: String,
        series: String,
        detail: String,
        removal: String,
    },

    /// No bootable kernel is of the series the droplet's DKMS package
    /// builds for: the install of the droplet ends with exit code
    /// 20, which the first boot reads as "not applicable".
    #[error(
        "no kernel of series {series} for {modules}: {detail}. Its DKMS \
         package builds for {series}.x kernels only: wait for an update of \
         the package that covers the installed kernel's series, or boot a \
         {series}.x kernel then run hyprnux-droplet install again. {removal}"
    )]
    KernelSeriesNotCovered {
        modules: String,
        series: String,
        detail: String,
        removal: String,
    },

    /// An engine file (the state) that is not what the engine wrote: a
    /// link, another owner, writable by others, too large.
    #[error("{label} {path} {reason}: refused")]
    EngineFileRefused {
        label: &'static str,
        path: String,
        reason: String,
    },

    #[error("state file {path} does not parse: {source}")]
    StateParse {
        path: String,
        #[source]
        source: serde_yaml::Error,
    },

    /// No install is left to undo: never a success.
    #[error("nothing to undo")]
    NothingToUndo,

    /// The last run is not an install that undo can revert:
    /// nothing is written.
    #[error("{0}")]
    UndoRefused(String),

    /// An undo left some droplets of the last install in place, each
    /// partial with what it kept.
    #[error(
        "undo disabled {reverted} of {total} droplets of the last install; left: {left}; \
         run undo again once that is resolved"
    )]
    UndoIncomplete {
        reverted: usize,
        total: usize,
        left: String,
    },

    /// The run lock is held by another run.
    #[error("another hyprnux-droplet run holds the lock: nothing is done")]
    LockBusy,

    /// A run that would not be safe to start or resume.
    #[error("{0}: nothing is done")]
    RunRefused(String),

    /// The edition could not be read, or is not one of the closed list.
    /// The message says why, and what is not done.
    #[error("{0}")]
    Edition(String),

    /// The real install refused the plan before anything was written:
    /// the message names the droplet and why.
    #[error("{0}: nothing is installed")]
    InstallRefused(String),

    #[error("journal file {path} does not parse: {reason}: refused, nothing is done")]
    JournalInvalid { path: String, reason: String },

    /// A run failed and `outcome` says what became of the droplet, after
    /// the cause: "rolled back: <summary>" when the rollback ended, or why it
    /// could not. `partial`: the rollback kept something (a file, a
    /// package), could not finish, or the droplet stays recorded after a
    /// replacement took its old version out, so the droplet is recorded
    /// `partial` or its journal is left to resume: a new run may settle it,
    /// whatever the cause was.
    #[error("{cause}; {outcome}")]
    RolledBack {
        cause: Box<DropletError>,
        outcome: String,
        partial: bool,
    },

    #[error("Droplet not found: {0}")]
    #[allow(dead_code)]
    DropletNotFound(String),

    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_yaml::Error),

    #[error("JSON serialization error: {0}")]
    JsonSerialization(#[from] serde_json::Error),

    #[error("Pattern match failed: {0}")]
    PatternMatchFailed(String),

    #[error("Persist error: {0}")]
    Persist(#[from] tempfile::PersistError),
}

impl DropletError {
    /// True for [`DropletError::KernelSeriesNotCovered`], also when a
    /// rollback wraps it, unless that rollback left the droplet
    /// `partial`: then a new run has something to finish, and
    /// "not applicable, do not retry" would be wrong.
    pub fn is_kernel_series_not_covered(&self) -> bool {
        match self {
            DropletError::KernelSeriesNotCovered { .. } => true,
            DropletError::RolledBack { cause, partial, .. } => {
                !*partial && cause.is_kernel_series_not_covered()
            }
            _ => false,
        }
    }

    /// This error once the droplet it ends is recorded `partial`: a rollback
    /// is marked `partial`, and a bare "no kernel of
    /// the series" is wrapped in one, so that neither reads as not
    /// applicable. Any other error is returned as it is. That bare error ends
    /// a droplet before anything of it is written, so the wrapper says there
    /// was nothing to roll back.
    pub fn into_partial(self) -> DropletError {
        match self {
            DropletError::RolledBack { cause, outcome, .. } => DropletError::RolledBack {
                cause,
                outcome,
                partial: true,
            },
            error @ DropletError::KernelSeriesNotCovered { .. } => DropletError::RolledBack {
                cause: Box::new(error),
                outcome: "nothing to roll back, the droplet is recorded partial".to_string(),
                partial: true,
            },
            other => other,
        }
    }
}

/// Package names for a message, comma separated.
pub fn package_list(names: &[crate::core::types::PackageName]) -> String {
    names
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn not_covered() -> DropletError {
        DropletError::KernelSeriesNotCovered {
            modules: "hm1092".to_string(),
            series: "7.3".to_string(),
            detail: "no bootable kernel is of series 7.3".to_string(),
            removal: "Nothing was installed or removed".to_string(),
        }
    }

    // A rollback that left the droplet partial is not "series not
    // covered", the error of a droplet recorded partial afterwards is
    // marked the same way, and any other error is left as it is.
    #[test]
    fn test_partial_is_not_series_not_covered() {
        assert!(not_covered().is_kernel_series_not_covered());
        let rolled = |partial| DropletError::RolledBack {
            cause: Box::new(not_covered()),
            outcome: "rolled back".to_string(),
            partial,
        };
        assert!(rolled(false).is_kernel_series_not_covered());
        assert!(!rolled(true).is_kernel_series_not_covered());

        let marked = rolled(false).into_partial();
        assert!(matches!(
            &marked,
            DropletError::RolledBack { partial: true, .. }
        ));
        assert!(!marked.is_kernel_series_not_covered());

        let wrapped = not_covered().into_partial();
        assert!(matches!(
            &wrapped,
            DropletError::RolledBack { partial: true, .. }
        ));
        assert!(!wrapped.is_kernel_series_not_covered());

        let other = DropletError::InstallRefused("x".to_string()).into_partial();
        assert!(matches!(other, DropletError::InstallRefused(_)));
    }

    // The message is the cause, then what became of the droplet. Only a
    // rollback that ended says "rolled back"; one that could not finish says
    // so, and a bare error made partial says there was nothing to roll back.
    #[test]
    fn test_rolled_back_shows_the_cause_then_its_outcome() {
        let cause = || Box::new(DropletError::InstallRefused("x".to_string()));
        let rolled = |outcome: &str| DropletError::RolledBack {
            cause: cause(),
            outcome: outcome.to_string(),
            partial: false,
        };
        assert_eq!(
            rolled("rolled back: 0 files and folders removed").to_string(),
            "x: nothing is installed; rolled back: 0 files and folders removed"
        );
        assert_eq!(
            rolled("the rollback could not finish (e): the next run resumes it").to_string(),
            "x: nothing is installed; the rollback could not finish (e): the next run resumes it"
        );
        assert_eq!(
            not_covered().into_partial().to_string(),
            format!(
                "{}; nothing to roll back, the droplet is recorded partial",
                not_covered()
            )
        );
    }
}

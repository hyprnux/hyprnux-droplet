//! `catalog`: the droplet catalogue, publisher's side and machine's side.
//! Hidden from the help, because only the publishing tool and the units of
//! the machine call it; nothing here asks anything.
//!
//! - `catalog build` writes the unsigned index and the objects of a new
//!   series into an empty folder laid out like the catalogue branch, from a
//!   droplets folder and, when there is one, the previous publication;
//! - `catalog check` reads a publication folder the way a machine will:
//!   signature, then every digest;
//! - `catalog admit` (root) takes what the unprivileged fetch left behind
//!   into the store: it checks everything again, writes the series and the
//!   status, and prints the outcome as one word. A second run while one is
//!   going exits with code 21 and changes nothing.
//!
//! A refusal is one line on the error stream and exit code 1, naming what
//! was refused; nothing is half written. The work is in the core library:
//! this file reads the flags, the clock, and prints the result. The only
//! program `check` and `admit` can start is the toolkit's `gpgv`.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::anyhow;
use clap::Args;
use hyprnux_droplet_core::catalog::admit::{self, AdmitError, AdmitReport, AdmitRequest, FetchDir};
use hyprnux_droplet_core::catalog::build::{
    self, BuildRequest, Promotion, UnixTime, WITHDRAWN_FILE_NAME,
};
use hyprnux_droplet_core::catalog::check::{self, AnchorSource, CheckRequest, SystemGpgv};
use hyprnux_droplet_core::catalog::store::{Outcome, Store};
use hyprnux_droplet_core::core::discovery::Trust;
use hyprnux_droplet_core::core::edition::Edition;
use hyprnux_droplet_core::engine::operation::OperationWriter;

use super::{CatalogBusy, CatalogCommands};

/// `catalog build`.
#[derive(Args)]
pub struct BuildArgs {
    /// The shipped droplets folder: one folder for each droplet
    #[arg(
        long,
        value_name = "DIR",
        required_unless_present = "refresh",
        conflicts_with = "refresh"
    )]
    pub droplets: Option<PathBuf>,
    /// The list of withdrawals; droplets/withdrawn.yaml when not given
    #[arg(long, value_name = "FILE", conflicts_with = "refresh")]
    pub withdrawn: Option<PathBuf>,
    /// The previous publication, a complete folder laid out like the branch
    #[arg(long, value_name = "DIR")]
    pub previous: Option<PathBuf>,
    /// The folder to write: empty, or not there yet
    #[arg(long, value_name = "DIR")]
    pub out: PathBuf,
    /// Offer a published version to one more edition (pro or enterprise)
    #[arg(long, value_name = "NAME@VERSION=EDITION", conflicts_with = "refresh")]
    pub promote: Vec<Promotion>,
    /// Issue the previous index again, unchanged, with new dates
    #[arg(long, requires = "previous")]
    pub refresh: bool,
}

/// `catalog check`.
#[derive(Args)]
pub struct CheckArgs {
    /// The publication folder, laid out like the catalogue branch
    #[arg(long, value_name = "DIR")]
    pub dir: PathBuf,
    /// A root prefix to read the anchors under, instead of the system's
    #[arg(long, value_name = "DIR")]
    pub anchors: Option<PathBuf>,
    /// The series to check, when it is not the one latest names
    #[arg(long, value_name = "SERIAL")]
    pub series: Option<u64>,
}

pub fn cmd_catalog(action: CatalogCommands) -> anyhow::Result<()> {
    match action {
        CatalogCommands::Build(args) => cmd_build(&args),
        CatalogCommands::Check(args) => cmd_check(&args),
        CatalogCommands::Admit => cmd_admit(),
    }
}

/// The time now. The core reads no clock: it is given this value.
fn now() -> anyhow::Result<UnixTime> {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| anyhow!("the clock is before 1970"))?;
    let seconds = i64::try_from(since.as_secs()).map_err(|_| anyhow!("the clock is too far on"))?;
    Ok(UnixTime(seconds))
}

fn cmd_build(args: &BuildArgs) -> anyhow::Result<()> {
    let now = now()?;
    let built = if args.refresh {
        let previous = args
            .previous
            .as_deref()
            .ok_or_else(|| anyhow!("--refresh needs --previous"))?;
        build::refresh(previous, &args.out, now)?
    } else {
        let droplets = args
            .droplets
            .as_deref()
            .ok_or_else(|| anyhow!("--droplets is needed without --refresh"))?;
        let withdrawn = args
            .withdrawn
            .clone()
            .unwrap_or_else(|| droplets.join(WITHDRAWN_FILE_NAME));
        build::build(&BuildRequest {
            droplets,
            withdrawn: &withdrawn,
            previous: args.previous.as_deref(),
            out: &args.out,
            now,
            promotions: &args.promote,
        })?
    };
    println!(
        "series {}: {} objects written, {} already in the previous publication",
        built.serial, built.written, built.reused
    );
    Ok(())
}

fn cmd_check(args: &CheckArgs) -> anyhow::Result<()> {
    let source = match &args.anchors {
        Some(root) => AnchorSource::Under {
            root: root.clone(),
            trust: Trust::root_and_euid(),
        },
        None => AnchorSource::System,
    };
    let anchors = check::load_anchors(&source);
    let report = check::check_publication(
        &SystemGpgv,
        &CheckRequest {
            dir: &args.dir,
            anchors: &anchors,
            series: args.series,
            now: now()?,
        },
    )?;
    println!(
        "series {} signed by {}: {} versions, {} objects",
        report.serial, report.signer, report.versions, report.objects
    );
    Ok(())
}

/// `catalog admit`: one admission of what the fetch left, as root. The
/// anchors are read now, the edition from the machine, and the copy of the
/// status goes to the folder Settings watches.
fn cmd_admit() -> anyhow::Result<()> {
    let store = Store::system();
    let fetch = FetchDir::system();
    let anchors = check::load_anchors(&AnchorSource::System);
    let edition = Edition::for_real_install()?;
    let writer = OperationWriter::system();
    let report = admit::admit(&AdmitRequest {
        store: &store,
        fetch: &fetch,
        runner: &SystemGpgv,
        anchors: &anchors,
        edition,
        now: now()?,
        pinned: &[],
        status_copy: Some(&writer),
        // Only the verb that chooses a developer's catalogue as the source
        // will say true; a plain admission never takes such an index.
        accept_local: false,
    });
    let report = match report {
        Ok(report) => report,
        Err(AdmitError::Busy) => return Err(anyhow::Error::new(CatalogBusy)),
        Err(other) => return Err(other.into()),
    };
    println!("{}", admit_line(&report));
    for note in &report.notes {
        eprintln!("warning: {note}");
    }
    if report.outcome == Outcome::StoreError {
        return Err(anyhow!(
            "the store could not be read or written: {}",
            report.detail.as_deref().unwrap_or("no detail")
        ));
    }
    Ok(())
}

/// The one line an admission prints: the outcome word, then the reason of an
/// invalid index and the series now current, when there are any.
fn admit_line(report: &AdmitReport) -> String {
    let mut line = report.outcome.as_str().to_string();
    if let Some(reason) = &report.reason {
        line.push_str(&format!(" ({reason})"));
    }
    if let (Some(anchor), Some(serial)) = (&report.anchor, report.serial) {
        line.push_str(&format!(": series {serial} signed by {anchor}"));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dirs::scratch;
    use std::fs::{self, DirBuilder};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::path::Path;

    /// A folder with mode 0755, as a source of droplets must be.
    fn dir(path: &Path) {
        DirBuilder::new().mode(0o755).create(path).unwrap();
    }

    /// A file with mode 0644.
    fn file(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    /// Two droplets, the second requiring the first, in `root/droplets`.
    fn droplets(root: &Path) -> PathBuf {
        let folder = root.join("droplets");
        dir(&folder);
        for (name, requires) in [("base", ""), ("app", "base")] {
            dir(&folder.join(name));
            file(
                &folder.join(name).join("droplet.yaml"),
                &format!(
                    "name: {name}\nversion: 1\ndescription: \"test\"\n\
                     selectors:\n  - type: pci\n    vendor: \"8086\"\nrequires: [{requires}]\n"
                ),
            );
        }
        folder
    }

    fn build_args(droplets: &Path, out: &Path) -> BuildArgs {
        BuildArgs {
            droplets: Some(droplets.to_path_buf()),
            withdrawn: None,
            previous: None,
            out: out.to_path_buf(),
            promote: Vec::new(),
            refresh: false,
        }
    }

    // A build writes the layout of the branch, and its objects are those the
    // check reads back; a second build into the same folder is refused.
    #[test]
    fn test_build_writes_a_publication() {
        let tmp = scratch("catalog-cli-");
        let folder = droplets(&tmp);
        let out = tmp.join("out");
        cmd_build(&build_args(&folder, &out)).unwrap();
        let latest = fs::read_to_string(out.join("v1/latest")).unwrap();
        assert!(
            latest.ends_with('\n') && latest.trim_end().len() == 10,
            "{latest:?}"
        );
        let index = out.join(format!("v1/index/{}.json", latest.trim_end()));
        assert!(index.is_file());
        // Two manifests and two files.
        assert_eq!(fs::read_dir(out.join("v1/objects")).unwrap().count(), 4);
        let error = cmd_build(&build_args(&folder, &out)).unwrap_err();
        assert!(!error.to_string().contains('\n'), "{error}");
    }

    // A refusal is one line, and nothing is written for it.
    #[test]
    fn test_build_refusal_is_one_line_and_writes_nothing() {
        let tmp = scratch("catalog-cli-");
        let folder = droplets(&tmp);
        let out = tmp.join("out");
        let mut args = build_args(&folder, &out);
        args.promote = vec!["ghost@1=pro".parse().unwrap()];
        let error = cmd_build(&args).unwrap_err().to_string();
        assert!(error.contains("ghost"), "{error}");
        assert!(!error.contains('\n'), "{error:?}");
        assert!(!out.exists());
    }

    // A refresh has nothing to re-issue without the previous publication:
    // it says so on one line, and writes nothing.
    #[test]
    fn test_refresh_needs_the_previous_publication() {
        let tmp = scratch("catalog-cli-");
        let out = tmp.join("out");
        let refresh = BuildArgs {
            droplets: None,
            withdrawn: None,
            previous: Some(tmp.join("none")),
            out,
            promote: Vec::new(),
            refresh: true,
        };
        let error = cmd_build(&refresh).unwrap_err().to_string();
        assert!(error.contains("latest"), "{error}");
        assert!(!error.contains('\n'), "{error:?}");
    }

    // With no anchor under the root given, nothing can verify the index: the
    // check says so on one line, and never starts `gpgv`.
    #[test]
    fn test_check_without_an_anchor_is_refused() {
        let tmp = scratch("catalog-cli-");
        let folder = droplets(&tmp);
        let out = tmp.join("out");
        cmd_build(&build_args(&folder, &out)).unwrap();
        let latest = fs::read_to_string(out.join("v1/latest")).unwrap();
        let signature = out.join(format!("v1/index/{}.json.sig", latest.trim_end()));
        fs::write(signature, [0x88, 0x03, 1, 2, 3]).unwrap();
        let empty = tmp.join("empty");
        dir(&empty);
        let args = CheckArgs {
            dir: out,
            anchors: Some(empty),
            series: None,
        };
        let error = cmd_check(&args).unwrap_err().to_string();
        assert!(error.contains("no anchor"), "{error}");
        assert!(!error.contains('\n'), "{error:?}");
    }

    // A folder that is not a publication is a refusal too.
    #[test]
    fn test_check_of_an_empty_folder_is_refused() {
        let tmp = scratch("catalog-cli-");
        let args = CheckArgs {
            dir: tmp.to_path_buf(),
            anchors: Some(tmp.join("none")),
            series: None,
        };
        let error = cmd_check(&args).unwrap_err().to_string();
        assert!(error.contains("v1/latest"), "{error}");
    }

    // The line of an admission is the outcome word, then what a person needs
    // to tell a refusal from a success: the reason, the series and its signer.
    #[test]
    fn test_admit_line_says_the_outcome_the_reason_and_the_series() {
        let report = |outcome, reason: Option<&str>, anchor: Option<&str>, serial| AdmitReport {
            outcome,
            reason: reason.map(str::to_string),
            detail: None,
            anchor: anchor.map(str::to_string),
            serial,
            cleaned: Default::default(),
            notes: Vec::new(),
        };
        let admitted = report(
            Outcome::Admitted,
            None,
            Some("hyprnux"),
            Some(1_790_000_100),
        );
        assert_eq!(
            admit_line(&admitted),
            "admitted: series 1790000100 signed by hyprnux"
        );
        let invalid = report(Outcome::Invalid, Some("malformed"), None, None);
        assert_eq!(admit_line(&invalid), "invalid (malformed)");
        let off = report(Outcome::Off, None, None, None);
        assert_eq!(admit_line(&off), "off");
    }

    // The command is for the publishing tool: nothing here starts a process
    // of its own, and the only runner named is the toolkit's.
    #[test]
    fn test_catalog_command_starts_no_process() {
        let source = include_str!("catalog.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        for marker in ["Command::new", "process::", "with_program", "geteuid"] {
            assert!(!code.contains(marker), "{marker} in catalog.rs");
        }
        assert!(code.contains("SystemGpgv"));
    }
}

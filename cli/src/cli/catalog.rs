//! `catalog`: the droplet catalogue, publisher's side and machine's side.
//! Hidden from the help, because only the publishing tool and the units of
//! the machine call it; nothing here asks anything.
//!
//! - `catalog build` writes the unsigned index and the objects of a new
//!   series into an empty folder laid out like the catalogue branch, from a
//!   droplets folder and, when there is one, the previous publication;
//! - `catalog check` reads a publication folder the way a machine will:
//!   signature, then every digest. Both follow intermediate links without
//!   checking their owners, so they are for the user who publishes and
//!   refuse to run as root;
//! - `catalog fetch` (no root, never asks for it, and refuses to run as root
//!   like the two above: its unit runs as a user of its own) asks the source
//!   for the files of the current publication and leaves them in the fetch
//!   folder, then prints one word: the result. It always exits 0 once the word is
//!   written, because a day without network is a result, not a failure of
//!   the unit. It starts nothing but `gpgv`, and `curl` through the core;
//! - `catalog admit` (root) takes what the unprivileged fetch left behind
//!   into the store: it checks everything again, writes the series and the
//!   status, and prints the outcome as one word. A second run while one is
//!   going exits with code 21 and changes nothing. It takes an index of a
//!   local signer only when `catalog.toml` says `developer = "local:NAME"`
//!   and the index is signed by the local anchor of that name;
//! - `catalog auto on|off` and `catalog source URL [--developer NAME]` (root)
//!   write `/etc/hyprnux/droplets/catalog.toml`, and nothing else;
//! - `catalog refresh` (root) is what "Check now" does without the Settings
//!   app: it starts the fetch unit and waits for it, starts the admission
//!   unit and waits for it, then prints what the admission said. It exits 0
//!   whatever that was, and fails only when the units could not be started;
//! - `catalog status [--json]` (no root) shows the configuration, the series
//!   now current and the last check.
//!
//! A refusal is one line on the error stream and exit code 1, naming what
//! was refused; nothing is half written. The work is in the core library:
//! this file reads the flags, the clock, and prints the result. The only
//! program this file starts is the toolkit's `gpgv`, and it names it only
//! through the core: `curl` is started in one file of the core, and so is
//! the program that starts the two units.
//!
//! A configuration file that cannot be read never stops a command that does
//! not write it: the same one line goes to the error stream, and the
//! defaults are used (the fetch does nothing and says `off` instead, since
//! the source in the file may be one the administrator changed).

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::anyhow;
use clap::{Args, ValueEnum};
use hyprnux_droplet_core::catalog::admit::{self, AdmitError, AdmitReport, AdmitRequest, FetchDir};
use hyprnux_droplet_core::catalog::build::{
    self, BuildRequest, Promotion, UnixTime, WITHDRAWN_FILE_NAME,
};
use hyprnux_droplet_core::catalog::check::{self, AnchorSource, CheckRequest, SystemGpgv};
use hyprnux_droplet_core::catalog::config::{CatalogConfig, ConfigStore, DeveloperMode, SourceUrl};
use hyprnux_droplet_core::catalog::curl::Curl;
use hyprnux_droplet_core::catalog::fetch::{self, FetchRequest};
use hyprnux_droplet_core::catalog::load::pinned_objects;
use hyprnux_droplet_core::catalog::store::{CatalogStatus, Outcome, Store, StoreError};
use hyprnux_droplet_core::catalog::units::{self, Systemctl};
use hyprnux_droplet_core::core::discovery::Trust;
use hyprnux_droplet_core::core::edition::Edition;
use hyprnux_droplet_core::engine::operation::OperationWriter;
use hyprnux_droplet_core::engine::state::State;
use hyprnux_droplet_core::DropletError;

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

/// `catalog fetch`.
#[derive(Args)]
pub struct FetchArgs {
    /// Fetch even when the automatic search is off (a check the
    /// administrator asked for now); a configuration that cannot be read
    /// still ends it with `off`
    #[arg(long)]
    pub force: bool,
}

/// What `catalog auto` is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AutoState {
    /// Search for the catalogue after a system update.
    On,
    /// Never search by itself.
    Off,
}

/// `catalog source`.
#[derive(Args)]
pub struct SourceArgs {
    /// The base URL of a publication: https, a host, a path ending with a slash
    #[arg(value_name = "URL")]
    pub url: SourceUrl,
    /// The source is a developer's catalogue, signed by the local anchor
    /// called NAME: an index signed by that anchor, and by no other local
    /// one, may be admitted. The signature stays the only rule
    #[arg(long, value_name = "NAME", value_parser = DeveloperMode::named)]
    pub developer: Option<DeveloperMode>,
}

pub fn cmd_catalog(action: CatalogCommands, json: bool) -> anyhow::Result<()> {
    match action {
        CatalogCommands::Build(args) => cmd_build(&args, crate::is_root()),
        CatalogCommands::Check(args) => cmd_check(&args, crate::is_root()),
        CatalogCommands::Admit => cmd_admit(),
        CatalogCommands::Fetch(args) => cmd_fetch(&args, crate::is_root()),
        CatalogCommands::Auto { state } => cmd_auto(state),
        CatalogCommands::Source(args) => cmd_source(&args),
        CatalogCommands::Refresh => cmd_refresh(),
        CatalogCommands::Status => cmd_status(json),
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

/// The publisher's verbs (`build`, `check`) follow intermediate links without
/// checking who owns them: they are tools for the release person running as
/// themselves, never for root. The fetch is the same, since it only refuses a
/// link as the last part of a name: it belongs to the user of its unit, whose
/// folder is theirs alone, and run by hand as root over a folder that someone
/// else changed it could write outside it. With an effective uid of 0 they
/// refuse on one line, before anything is read or written. `as_root` is that
/// test, given by the caller so that the tests need not run as root.
fn refuse_root(verb: &str, as_root: bool) -> anyhow::Result<()> {
    if as_root {
        return Err(anyhow!(
            "catalog {verb} refuses to run as root: it follows links without owner checks"
        ));
    }
    Ok(())
}

fn cmd_build(args: &BuildArgs, as_root: bool) -> anyhow::Result<()> {
    refuse_root("build", as_root)?;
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

fn cmd_check(args: &CheckArgs, as_root: bool) -> anyhow::Result<()> {
    refuse_root("check", as_root)?;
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
    let config = config_or_default(&ConfigStore::system());
    let store = Store::system();
    let fetch = FetchDir::system();
    let anchors = check::load_anchors(&AnchorSource::System);
    let edition = machine_edition()?;
    let writer = OperationWriter::system();
    // What is applied from the catalogue keeps its manifest and its files
    // through the cleanup of this pass, so that a droplet left partial can
    // still be repaired from its own copy. A state that cannot be read keeps
    // nothing more than the series the store holds anyway.
    let pinned = match State::load() {
        Ok(state) => pinned_objects(&store, &state.applied_droplets),
        Err(error) => {
            eprintln!(
                "warning: the applied droplets could not be read, so the cleanup keeps \
                 no object for them: {error}"
            );
            Vec::new()
        }
    };
    let report = admit::admit(&AdmitRequest {
        store: &store,
        fetch: &fetch,
        runner: &SystemGpgv,
        anchors: &anchors,
        edition,
        now: now()?,
        pinned: &pinned,
        status_copy: Some(&writer),
        // Only a source chosen with `--developer NAME` names a signer; with
        // no file, or one that cannot be read, or the old form that names
        // nobody, an index of a local signer is never taken.
        accept_local: config.developer.signer().cloned(),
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

/// The edition of the machine, for the fetch and for the admission alike: the
/// file of the edition package, read at `/` and owned by root, compared with
/// the environment variable when that is set. Both read it here and nowhere
/// else, so that the objects the fetch takes are the objects the admission
/// asks for.
fn machine_edition() -> Result<Edition, DropletError> {
    Edition::for_real_install()
}

/// The configuration, or the defaults when the file cannot be read, after
/// one line on the error stream that names the file and the error.
fn config_or_default(store: &ConfigStore) -> CatalogConfig {
    store.load().unwrap_or_else(|error| {
        eprintln!("{error}");
        CatalogConfig::default()
    })
}

/// `catalog fetch`: one pass of the unprivileged fetch. The result word is
/// printed and written in the fetch folder, and the exit code is 0 whatever
/// the word: only a folder that cannot be written fails. A configuration that
/// cannot be read makes the pass say `off`, with its one line on the error
/// stream; so does an automatic search that is off, unless `--force`. Run as
/// root it refuses first, before anything is read.
fn cmd_fetch(args: &FetchArgs, as_root: bool) -> anyhow::Result<()> {
    refuse_root("fetch", as_root)?;
    let config = match ConfigStore::system().load() {
        Ok(config) => Some(config),
        Err(error) => {
            eprintln!("{error}");
            None
        }
    };
    let store = Store::system();
    let folder = FetchDir::system();
    let anchors = check::load_anchors(&AnchorSource::System);
    // Read the way the admission reads it, so that both always agree on the
    // objects. When it cannot be read the pass ends `fetch-failed`.
    let edition = machine_edition().ok();
    let curl = Curl::system();
    let said = fetch::fetch(&FetchRequest {
        dir: folder.root(),
        config: config.as_ref(),
        force: args.force,
        store: &store,
        curl: &curl,
        runner: &SystemGpgv,
        anchors: &anchors,
        edition,
        now: now()?,
    })?;
    println!("{}", said.as_str());
    Ok(())
}

/// `catalog refresh`: the fetch unit, then the admission unit, each waited
/// for, then the words of the admission. This is what the Settings helper's
/// "Check now" runs through `op sync`, for a machine that has no Settings.
/// A unit that ended with a failure is one warning line, since the status
/// says how the pass went; only a program that cannot be run is an error.
fn cmd_refresh() -> anyhow::Result<()> {
    let refreshed = units::refresh(&Systemctl::system(), &Store::system())?;
    if refreshed.fetch_failed {
        eprintln!("warning: the fetch unit ended with a failure");
    }
    if refreshed.admit_failed {
        eprintln!("warning: the admission unit ended with a failure");
    }
    if let Err(error) = &refreshed.status {
        eprintln!("warning: {error}");
    }
    for line in refresh_lines(&refreshed.status) {
        println!("{line}");
    }
    Ok(())
}

/// The lines `catalog refresh` prints: the state, the reason of an invalid
/// index, the series now current and the date of the last check. A status
/// that could not be read is `unknown`, and one that is not there yet is
/// `never-checked`.
fn refresh_lines(status: &Result<Option<CatalogStatus>, StoreError>) -> Vec<String> {
    let Ok(last) = status else {
        return vec!["Catalogue: unknown".to_string()];
    };
    let last = last.as_ref();
    let mut lines = vec![format!("Catalogue: {}", state_word(last))];
    if let Some(status) = last {
        if let Some(reason) = &status.reason {
            lines.push(format!("Reason: {reason}"));
        }
        if let (Some(anchor), Some(serial)) = (&status.anchor, status.serial) {
            lines.push(format!("Series: {serial} signed by {anchor}"));
        }
        lines.push(format!("Last check: {}", status.last_check));
    }
    lines
}

/// `catalog auto on|off`: writes the key and keeps the rest. A file that
/// cannot be read is not replaced.
fn cmd_auto(state: AutoState) -> anyhow::Result<()> {
    let config = ConfigStore::system().set_auto(state == AutoState::On)?;
    println!("auto {}", if config.auto { "on" } else { "off" });
    Ok(())
}

/// `catalog source URL [--developer NAME]`: writes the two keys and keeps the
/// rest. The URL and the name were checked by clap, as a `SourceUrl` and the
/// name of a local anchor; without `--developer` the key is written `false`.
fn cmd_source(args: &SourceArgs) -> anyhow::Result<()> {
    let developer = args.developer.clone().unwrap_or_default();
    let config = ConfigStore::system().set_source(args.url.clone(), developer)?;
    println!("{}", source_line(&config));
    Ok(())
}

/// The line `catalog source` prints, and the status shows. The old form of
/// the key, `developer = true`, names no signer, and the line says that no
/// local index is admitted for it.
fn source_line(config: &CatalogConfig) -> String {
    let kind = match &config.developer {
        DeveloperMode::Off => String::new(),
        DeveloperMode::Unnamed => {
            " (developer's catalogue, no signer named: no local index is admitted)".to_string()
        }
        DeveloperMode::Signer(name) => format!(" (developer's catalogue, signer local:{name})"),
    };
    format!("source {}{kind}", config.source)
}

/// What `catalog status` shows of the series now current.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Held {
    serial: u64,
    anchor: String,
    withdrawn: usize,
}

/// `catalog status`: reads the configuration, the pointer and the status of
/// the last admission, as any user may. A store that cannot be read is one
/// warning line, and the series is then unknown.
fn cmd_status(json: bool) -> anyhow::Result<()> {
    let config = config_or_default(&ConfigStore::system());
    let store = Store::system();
    let (held, last) = match read_store(&store) {
        Ok(read) => read,
        Err(error) => {
            eprintln!("warning: {error}");
            (None, None)
        }
    };
    if json {
        let view = status_json(&config, held.as_ref(), last.as_ref())?;
        println!("{}", serde_json::to_string_pretty(&view)?);
    } else {
        for line in status_lines(&config, held.as_ref(), last.as_ref()) {
            println!("{line}");
        }
    }
    Ok(())
}

/// The series now current and the last status, when the store has them.
fn read_store(store: &Store) -> Result<(Option<Held>, Option<CatalogStatus>), StoreError> {
    let Some(root) = store.open()? else {
        return Ok((None, None));
    };
    let held = store.read_pointer(&root)?.map(|pointer| Held {
        serial: pointer.serial,
        anchor: pointer.anchor.to_string(),
        withdrawn: pointer.withdrawn.len(),
    });
    let last = store.read_status(&root)?;
    Ok((held, last))
}

/// The word for the state of the catalogue: what the last admission did, or
/// that none ran.
fn state_word(last: Option<&CatalogStatus>) -> &'static str {
    last.map_or("never-checked", |status| status.outcome.as_str())
}

/// The lines of `catalog status` for people.
fn status_lines(
    config: &CatalogConfig,
    held: Option<&Held>,
    last: Option<&CatalogStatus>,
) -> Vec<String> {
    let mut lines = vec![format!("Catalogue: {}", state_word(last))];
    if let Some(reason) = last.and_then(|status| status.reason.as_deref()) {
        lines.push(format!("Reason: {reason}"));
    }
    match held {
        Some(held) => {
            lines.push(format!("Series: {} signed by {}", held.serial, held.anchor));
            lines.push(format!("Withdrawals kept: {}", held.withdrawn));
        }
        None => lines.push("Series: none admitted".to_string()),
    }
    if let Some(status) = last {
        lines.push(format!("Last check: {}", status.last_check));
    }
    lines.push(format!(
        "Automatic search: {}",
        if config.auto { "on" } else { "off" }
    ));
    lines.push(source_line(config));
    if let Some(proxy) = &config.proxy {
        lines.push(format!("Proxy: {proxy}"));
    }
    lines
}

/// `catalog status --json`: one object, the same facts with fixed keys. A
/// fact that is not known is `null`.
fn status_json(
    config: &CatalogConfig,
    held: Option<&Held>,
    last: Option<&CatalogStatus>,
) -> serde_json::Result<serde_json::Value> {
    let last_status = last.map(serde_json::to_value).transpose()?;
    Ok(serde_json::json!({
        "state": state_word(last),
        "reason": last.and_then(|status| status.reason.clone()),
        "serial": held.map(|held| held.serial),
        "anchor": held.map(|held| held.anchor.clone()),
        "withdrawn": held.map(|held| held.withdrawn),
        "last_check": last.map(|status| status.last_check.clone()),
        "last_status": last_status,
        "config": {
            "auto": config.auto,
            "source": config.source.as_str(),
            "developer": config.developer.is_on(),
            "developer_signer": config.developer.signer().map(|name| format!("local:{name}")),
            "proxy": config.proxy.as_ref().map(|proxy| proxy.as_str().to_string()),
        },
    }))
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
    use hyprnux_droplet_core::catalog::config::ProxyUrl;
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
        cmd_build(&build_args(&folder, &out), false).unwrap();
        let latest = fs::read_to_string(out.join("v1/latest")).unwrap();
        assert!(
            latest.ends_with('\n') && latest.trim_end().len() == 10,
            "{latest:?}"
        );
        let index = out.join(format!("v1/index/{}.json", latest.trim_end()));
        assert!(index.is_file());
        // Two manifests and two files.
        assert_eq!(fs::read_dir(out.join("v1/objects")).unwrap().count(), 4);
        let again = build_args(&folder, &out);
        let error = cmd_build(&again, false).unwrap_err();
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
        let error = cmd_build(&args, false).unwrap_err().to_string();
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
        let error = cmd_build(&refresh, false).unwrap_err().to_string();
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
        cmd_build(&build_args(&folder, &out), false).unwrap();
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
        let error = cmd_check(&args, false).unwrap_err().to_string();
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
        let error = cmd_check(&args, false).unwrap_err().to_string();
        assert!(error.contains("v1/latest"), "{error}");
    }

    // The publisher's verbs follow links without owner checks, and the fetch
    // is run by the user of its unit: with an effective uid of 0 they refuse
    // on one line, before anything is read or written. The flag is the one
    // the command passes, so the test needs no root.
    #[test]
    fn test_build_and_check_refuse_to_run_as_root() {
        let tmp = scratch("catalog-cli-");
        let folder = droplets(&tmp);
        let out = tmp.join("out");
        let args = build_args(&folder, &out);
        let error = cmd_build(&args, true).unwrap_err().to_string();
        assert!(error.contains("build"), "{error}");
        assert!(error.contains("root"), "{error}");
        assert!(!error.contains('\n'), "{error:?}");
        assert!(!out.exists());
        // The same arguments as a user: the publication is written.
        cmd_build(&args, false).unwrap();
        assert!(out.join("v1/latest").is_file());
        // A check as root never looks at its folder: the refusal comes first,
        // where the same arguments as a user fail on the folder.
        let missing = CheckArgs {
            dir: tmp.join("none"),
            anchors: Some(tmp.join("none")),
            series: None,
        };
        let error = cmd_check(&missing, true).unwrap_err().to_string();
        assert!(error.contains("check"), "{error}");
        assert!(error.contains("root"), "{error}");
        assert!(!error.contains('\n'), "{error:?}");
        assert!(!error.contains("v1/latest"), "{error}");
        let error = cmd_check(&missing, false).unwrap_err().to_string();
        assert!(error.contains("v1/latest"), "{error}");
        // The fetch refuses the same way, before it reads the configuration
        // or the store of the system (the test could not run as a user
        // otherwise).
        let error = cmd_fetch(&FetchArgs { force: true }, true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("fetch"), "{error}");
        assert!(error.contains("root"), "{error}");
        assert!(!error.contains('\n'), "{error:?}");
        let source = include_str!("catalog.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        let body = code.split("fn cmd_fetch(").nth(1).unwrap();
        let refused = body.find("refuse_root(\"fetch\", as_root)?;").unwrap();
        assert!(refused < body.find("ConfigStore::system()").unwrap());
        assert!(code.contains("cmd_fetch(&args, crate::is_root())"));
    }

    // The fetch and the admission read the edition of the machine in one
    // function, the real install's, so that both always agree on the set of
    // objects: the fetch never has a reading of its own.
    #[test]
    fn test_fetch_and_admit_read_the_edition_the_same_way() {
        let source = include_str!("catalog.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        assert!(!code.contains("for_reading"));
        assert_eq!(code.matches("Edition::for_real_install()").count(), 1);
        assert!(code.contains("let edition = machine_edition()?;"));
        assert!(code.contains("let edition = machine_edition().ok();"));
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
    // of its own, and the only runner named is the toolkit's. The transfer
    // program is never named here, and the choice of a developer's catalogue
    // reaches the admission from the configuration only.
    #[test]
    fn test_catalog_command_starts_no_process() {
        let source = include_str!("catalog.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        for marker in [
            "Command::new",
            "process::",
            "with_program",
            "geteuid",
            "/usr/bin/curl",
            "CURL",
        ] {
            assert!(!code.contains(marker), "{marker} in catalog.rs");
        }
        assert!(code.contains("SystemGpgv"));
        // The two units are started through the core's one launcher, by the
        // refresh alone.
        assert_eq!(code.matches("units::refresh(").count(), 1);
        assert!(code.contains("units::refresh(&Systemctl::system(), &Store::system())"));
        assert!(code.contains("accept_local: config.developer.signer().cloned(),"));
        assert!(!code.contains("accept_local: true"));
    }

    fn last(outcome: Outcome, reason: Option<&str>) -> CatalogStatus {
        CatalogStatus {
            schema: 1,
            last_check: "2026-12-09T10:00:00Z".to_string(),
            outcome,
            reason: reason.map(str::to_string),
            anchor: Some("hyprnux".to_string()),
            serial: Some(1_790_000_100),
        }
    }

    fn held() -> Held {
        Held {
            serial: 1_790_000_100,
            anchor: "hyprnux".to_string(),
            withdrawn: 2,
        }
    }

    // The status for people names the state, the series, the date of the
    // last check and the configuration; a proxy and a developer's source are
    // said when there are any.
    #[test]
    fn test_status_lines_say_the_state_and_the_configuration() {
        let config = CatalogConfig::default();
        let admitted = last(Outcome::Admitted, None);
        assert_eq!(
            status_lines(&config, Some(&held()), Some(&admitted)),
            [
                "Catalogue: admitted",
                "Series: 1790000100 signed by hyprnux",
                "Withdrawals kept: 2",
                "Last check: 2026-12-09T10:00:00Z",
                "Automatic search: on",
                &format!("source {}", config.source),
            ]
        );
        assert_eq!(
            status_lines(&config, None, None),
            [
                "Catalogue: never-checked",
                "Series: none admitted",
                "Automatic search: on",
                &format!("source {}", config.source),
            ]
        );
        let custom = CatalogConfig {
            auto: false,
            source: "https://example.test/c/".parse().unwrap(),
            developer: DeveloperMode::named("dev").unwrap(),
            proxy: Some(ProxyUrl::parse("http://proxy.example.test:3128/").unwrap()),
        };
        let invalid = last(Outcome::Invalid, Some("malformed"));
        let lines = status_lines(&custom, None, Some(&invalid));
        assert_eq!(lines[0], "Catalogue: invalid");
        assert_eq!(lines[1], "Reason: malformed");
        assert!(lines.contains(&"Automatic search: off".to_string()));
        assert!(lines.contains(&format!(
            "source {} (developer's catalogue, signer local:dev)",
            custom.source
        )));
        // The old form of the key names nobody, and the status says so.
        let old = CatalogConfig {
            developer: DeveloperMode::Unnamed,
            ..custom
        };
        let said = source_line(&old);
        assert!(said.contains("developer's catalogue"), "{said}");
        assert!(said.contains("no signer named"), "{said}");
        assert!(said.contains("no local index is admitted"), "{said}");
        assert_eq!(
            lines.last().map(String::as_str),
            Some("Proxy: http://proxy.example.test:3128/")
        );
    }

    // The JSON has fixed keys, and `null` for what is not known.
    #[test]
    fn test_status_json_has_fixed_keys_and_null_for_the_unknown() {
        let config = CatalogConfig::default();
        let known =
            status_json(&config, Some(&held()), Some(&last(Outcome::Admitted, None))).unwrap();
        assert_eq!(known["state"], "admitted");
        assert_eq!(known["serial"], 1_790_000_100u64);
        assert_eq!(known["anchor"], "hyprnux");
        assert_eq!(known["withdrawn"], 2);
        assert_eq!(known["last_check"], "2026-12-09T10:00:00Z");
        assert_eq!(known["last_status"]["outcome"], "admitted");
        assert_eq!(known["config"]["auto"], true);
        assert_eq!(known["config"]["developer"], false);
        assert!(known["config"]["developer_signer"].is_null());
        assert_eq!(known["config"]["source"], config.source.as_str());
        assert!(known["config"]["proxy"].is_null());
        assert!(known["reason"].is_null());
        let named = CatalogConfig {
            developer: DeveloperMode::named("dev").unwrap(),
            ..CatalogConfig::default()
        };
        let named = status_json(&named, None, None).unwrap();
        assert_eq!(named["config"]["developer"], true);
        assert_eq!(named["config"]["developer_signer"], "local:dev");
        let old = CatalogConfig {
            developer: DeveloperMode::Unnamed,
            ..CatalogConfig::default()
        };
        let old = status_json(&old, None, None).unwrap();
        assert_eq!(old["config"]["developer"], true);
        assert!(old["config"]["developer_signer"].is_null());
        let unknown = status_json(&config, None, None).unwrap();
        assert_eq!(unknown["state"], "never-checked");
        for key in [
            "serial",
            "anchor",
            "withdrawn",
            "last_check",
            "last_status",
            "reason",
        ] {
            assert!(unknown[key].is_null(), "{key}");
        }
        assert_eq!(unknown.as_object().unwrap().len(), 8);
    }

    // The refresh says the state, the reason, the series and the date of
    // the last check, the way the status does; a status that is not there
    // yet is `never-checked`, and one that cannot be read is `unknown`.
    #[test]
    fn test_refresh_lines_say_what_the_admission_said() {
        let admitted = last(Outcome::Admitted, None);
        assert_eq!(
            refresh_lines(&Ok(Some(admitted))),
            [
                "Catalogue: admitted",
                "Series: 1790000100 signed by hyprnux",
                "Last check: 2026-12-09T10:00:00Z",
            ]
        );
        let invalid = last(Outcome::Invalid, Some("malformed"));
        let lines = refresh_lines(&Ok(Some(invalid)));
        assert_eq!(lines[0], "Catalogue: invalid");
        assert_eq!(lines[1], "Reason: malformed");
        assert_eq!(refresh_lines(&Ok(None)), ["Catalogue: never-checked"]);
        assert_eq!(
            refresh_lines(&Err(StoreError::Busy)),
            ["Catalogue: unknown"]
        );
    }
}

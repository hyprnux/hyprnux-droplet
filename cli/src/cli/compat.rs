//! `check-compat`, which the pacman hook runs after every transaction: does
//! each droplet the machine has applied still work on its kernels? A kernel
//! update can leave a DKMS module unbuilt for the new kernel, and the camera
//! then fails at the next boot with nobody told.
//!
//! The command never fails the transaction of the person who ran pacman: it
//! always ends well, and says any problem it meets on standard error in one
//! line. It takes no run lock, so it can run while an operation holds one.
//! It reads the state and the droplet sources the way a real install does,
//! and the kernels of `/` the way the engine does, so it agrees with the
//! inventory by construction.
//!
//! One line on standard output for each droplet that has a problem, even
//! with `--quiet`, which only drops the line that says all is well. As root
//! it also writes `compat.json` next to the operation file, even when the
//! list is empty, so that a Settings page watching the folder hears that a
//! problem went away. It writes `inventory.json` there too, since the
//! transaction may have added or removed a device's driver or a kernel; that
//! write starts no process and only warns on standard error (see
//! `inventory::refresh`).

use std::path::Path;

use colored::Colorize;
use hyprnux_droplet_core::catalog::overlay::lay_over_system;
use hyprnux_droplet_core::core::compat::{droplet_compat, CompatCode, CompatEntry, CompatReport};
use hyprnux_droplet_core::core::discovery::{discover, install_sources_for, Discovery};
use hyprnux_droplet_core::core::edition::Edition;
use hyprnux_droplet_core::core::system::SystemFacts;
use hyprnux_droplet_core::engine::operation::{OperationWriter, COMPAT_FILE};
use hyprnux_droplet_core::engine::state::State;
use hyprnux_droplet_core::repo::config::RepoConfig;

use super::inventory::{refresh, Refresh};
use super::sources::print_issues;

/// The line that says all is well, left out by `--quiet`.
const ALL_WELL: &str = "droplets: no compatibility problem";

/// Runs the check. `dry_run` writes no file: it is the one thing this
/// command could change.
pub(super) fn check(quiet: bool, dry_run: bool) -> anyhow::Result<()> {
    let state = match State::load() {
        Ok(state) => state,
        Err(error) => {
            eprintln!("check-compat: the state is not read, nothing is checked ({error})");
            return Ok(());
        }
    };
    let (local, warning) = RepoConfig::for_real_install();
    let found = discover(&install_sources_for(local.as_ref()));
    // A droplet applied from the catalogue is read from the catalogue, as the
    // inventory reads it. Without an edition, or with a catalogue that cannot
    // be used, the droplets of the package are all there is.
    let discovery = match Edition::for_real_install() {
        Ok(edition) => lay_over_system(found, edition, &state.applied_droplets).discovery,
        Err(_) => found,
    };
    let facts = SystemFacts::read(Path::new("/"));
    if !quiet {
        if let Some(warning) = warning {
            eprintln!("{} {}", "!".yellow(), warning);
        }
        print_issues(&discovery);
        for note in &facts.notes {
            eprintln!("{} {}", "!".yellow(), note);
        }
    }
    let entries = compat_entries(&state, &discovery, &facts);
    let writes = crate::is_root() && !dry_run;
    let writer = writes.then(OperationWriter::system);
    report(&entries, quiet, writer.as_ref());
    if writes {
        refresh(Refresh::Hook);
    }
    Ok(())
}

/// The droplets the state records, applied or partial, that a source ships
/// and that have at least one code. The droplet file read is the one shipped
/// today, found by name: a recorded droplet that no source ships any more
/// has no file to say what it needs, so it gets no code.
fn compat_entries(state: &State, discovery: &Discovery, facts: &SystemFacts) -> Vec<CompatEntry> {
    state
        .applied_droplets
        .iter()
        .filter_map(|record| {
            let shipped = discovery
                .droplets
                .iter()
                .find(|found| found.droplet.name == record.name)?;
            let compat = droplet_compat(&shipped.droplet, facts);
            (!compat.is_empty()).then(|| CompatEntry {
                name: record.name.to_string(),
                compat,
            })
        })
        .collect()
}

/// What a person reads for one droplet: its codes, then what can be done,
/// in words and never as a command, since pacman's output, where the hook's
/// lines show, may be read in a graphical updater too. Only a droplet whose
/// codes are all repairable gets the repair hint, like the Settings page,
/// which offers Retry in that case alone; otherwise the first code that is
/// not repairable, in the order of the closed list, gives the cause.
fn compat_line(entry: &CompatEntry) -> String {
    let words: Vec<&str> = entry.compat.iter().map(|code| code.as_str()).collect();
    let cause = entry
        .compat
        .iter()
        .copied()
        .find(|code| !code.is_repairable());
    let hint = hint_of(cause.unwrap_or(CompatCode::ModuleNotBuilt));
    format!("droplet {}: {} ({hint})", entry.name, words.join(", "))
}

/// What can be done about one code, in plain words.
fn hint_of(code: CompatCode) -> &'static str {
    match code {
        CompatCode::ModuleNotBuilt => "install this droplet again to rebuild it",
        CompatCode::KernelSeriesNotCovered => "waits for a newer droplet package",
        CompatCode::KernelTooOld => "the kernel is too old: update the system",
        CompatCode::NoBootKernel
        | CompatCode::KernelsUnreadable
        | CompatCode::ModuleIndexUnreadable => "the kernels cannot be read",
        CompatCode::ModuleMasked | CompatCode::ModuleMissing | CompatCode::ExternalModule => {
            "a kernel module it needs is missing or replaced"
        }
    }
}

/// The lines of the report: one for each droplet with a problem, else the
/// line that all is well, unless `quiet`.
fn lines(entries: &[CompatEntry], quiet: bool) -> Vec<String> {
    if entries.is_empty() {
        return if quiet {
            Vec::new()
        } else {
            vec![ALL_WELL.to_string()]
        };
    }
    entries.iter().map(compat_line).collect()
}

/// Prints the lines, then writes `compat.json` when there is a writer (root,
/// and no dry run). A write error is one line on standard error and nothing
/// more.
fn report(entries: &[CompatEntry], quiet: bool, writer: Option<&OperationWriter>) {
    for line in lines(entries, quiet) {
        println!("{line}");
    }
    if let Some(writer) = writer {
        if let Err(error) = writer.write_compat(&CompatReport::new(entries.to_vec())) {
            eprintln!("check-compat: {COMPAT_FILE} is not written ({error})");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dirs::scratch;
    use hyprnux_droplet_core::core::discovery::{DiscoveredDroplet, DropletSource};
    use hyprnux_droplet_core::core::droplet::Droplet;
    use hyprnux_droplet_core::core::system::{BootKernel, ModuleIndex};
    use hyprnux_droplet_core::core::types::{DropletName, KernelVersion};
    use hyprnux_droplet_core::engine::state::{AppliedDroplet, DropletStatus};
    use std::collections::BTreeSet;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    const BUILT: &str = "kernel:\n  dkms_built:\n    series: \"7.3\"\n    modules: [hm1092]\n";

    fn shipped(name: &str, tail: &str) -> DiscoveredDroplet {
        let yaml = format!(
            "name: {name}\nversion: 1\ndescription: \"test\"\n\
             selectors:\n  - type: acpi\n    hid: OVTI08F4\n{tail}"
        );
        DiscoveredDroplet {
            droplet: Droplet::from_yaml_str(&yaml, Path::new("droplet.yaml")).unwrap(),
            path: PathBuf::from(format!("/droplets/{name}/droplet.yaml")),
            source: DropletSource::System,
            access: None,
        }
    }

    fn record(name: &str, status: DropletStatus) -> AppliedDroplet {
        AppliedDroplet {
            name: DropletName::new(name.to_string()).unwrap(),
            version: 1,
            applied_at: "2026-12-07T09:30:00Z".parse().unwrap(),
            patches: Vec::new(),
            packages_added: Vec::new(),
            packages_listed: Vec::new(),
            repo: "system".to_string(),
            source_sha256: None,
            files: Vec::new(),
            dirs: Vec::new(),
            status,
            run: String::new(),
        }
    }

    /// One bootable kernel of series 7.3 whose index has no DKMS copy.
    fn kernel_without_module() -> SystemFacts {
        let release = "7.3.6-arch1-2";
        SystemFacts {
            kernels: Ok(vec![BootKernel {
                release: release.to_string(),
                version: KernelVersion::from_release(release),
                modules: Ok(ModuleIndex::parse(release, "", "")),
            }]),
            packages: Ok(BTreeSet::new()),
            notes: Vec::new(),
        }
    }

    /// A state that records `cam-broken` (its module is not built), `cam-fine`
    /// (asks for no module), `cam-partial` (broken too, partial) and `gone`
    /// (no source ships it); the sources also ship `cam-new`, not recorded
    /// and broken the same way.
    fn scenario() -> (State, Discovery) {
        let mut state = State::new();
        state.applied_droplets = vec![
            record("cam-broken", DropletStatus::Applied),
            record("cam-fine", DropletStatus::Applied),
            record("cam-partial", DropletStatus::Partial),
            record("gone", DropletStatus::Applied),
        ];
        let discovery = Discovery {
            droplets: vec![
                shipped("cam-broken", BUILT),
                shipped("cam-fine", ""),
                shipped("cam-partial", BUILT),
                shipped("cam-new", BUILT),
            ],
            issues: Vec::new(),
            ..Default::default()
        };
        (state, discovery)
    }

    fn entry(name: &str, compat: Vec<CompatCode>) -> CompatEntry {
        CompatEntry {
            name: name.to_string(),
            compat,
        }
    }

    // Only a recorded droplet that a source ships can have a code: a droplet
    // that works, one that is not recorded and one nothing ships are left
    // out; a partial one is checked like an applied one.
    #[test]
    fn test_entries_are_the_recorded_shipped_droplets_with_codes() {
        let (state, discovery) = scenario();
        let entries = compat_entries(&state, &discovery, &kernel_without_module());
        let expected = vec![
            entry("cam-broken", vec![CompatCode::ModuleNotBuilt]),
            entry("cam-partial", vec![CompatCode::ModuleNotBuilt]),
        ];
        assert_eq!(entries, expected);
    }

    // The words of the line and its hint: repairable codes say to install
    // the droplet again, any other code gives its cause, the first one that
    // is not repairable winning.
    #[test]
    fn test_line_format() {
        let built = entry("cam", vec![CompatCode::ModuleNotBuilt]);
        let not_covered = entry("cam", vec![CompatCode::KernelSeriesNotCovered]);
        let too_old = entry("cam", vec![CompatCode::KernelTooOld]);
        let unreadable = entry("cam", vec![CompatCode::KernelsUnreadable]);
        let codes = vec![CompatCode::ModuleNotBuilt, CompatCode::ModuleMissing];
        let mixed = entry("cam", codes);
        assert_eq!(
            compat_line(&built),
            "droplet cam: module_not_built (install this droplet again to rebuild it)"
        );
        assert_eq!(
            compat_line(&not_covered),
            "droplet cam: kernel_series_not_covered (waits for a newer droplet package)"
        );
        assert_eq!(
            compat_line(&too_old),
            "droplet cam: kernel_too_old (the kernel is too old: update the system)"
        );
        assert_eq!(
            compat_line(&unreadable),
            "droplet cam: kernels_unreadable (the kernels cannot be read)"
        );
        assert_eq!(
            compat_line(&mixed),
            "droplet cam: module_not_built, module_missing \
             (a kernel module it needs is missing or replaced)"
        );
    }

    // No line shows a command, whatever the code: pacman's output, where
    // the hook's lines go, may be read outside a terminal.
    #[test]
    fn test_no_line_shows_a_command() {
        let codes = [
            CompatCode::ModuleNotBuilt,
            CompatCode::KernelSeriesNotCovered,
            CompatCode::KernelTooOld,
            CompatCode::NoBootKernel,
            CompatCode::KernelsUnreadable,
            CompatCode::ModuleIndexUnreadable,
            CompatCode::ModuleMasked,
            CompatCode::ModuleMissing,
            CompatCode::ExternalModule,
        ];
        for code in codes {
            let line = compat_line(&entry("cam", vec![code]));
            for word in ["hyprnux-droplet", "sudo", "--", "terminal"] {
                assert!(!line.contains(word), "{line}");
            }
        }
    }

    // A problem is always said; the line that all is well is not, with
    // `--quiet`.
    #[test]
    fn test_quiet_drops_only_the_all_well_line() {
        assert_eq!(lines(&[], false), [ALL_WELL]);
        assert!(lines(&[], true).is_empty());
        let broken = [entry("cam", vec![CompatCode::ModuleNotBuilt])];
        for quiet in [false, true] {
            assert_eq!(
                lines(&broken, quiet),
                ["droplet cam: module_not_built (install this droplet again to rebuild it)"]
            );
        }
    }

    // As root the report is written from the droplets with codes only, and
    // written even when there are none; without a writer nothing is made.
    #[test]
    fn test_report_is_written_from_the_droplets_with_codes_even_when_empty() {
        let dir = scratch("check-compat-");
        let uid = std::fs::metadata(&*dir).unwrap().uid();
        let writer = OperationWriter::new(dir.join("run"), uid);
        let path = dir.join("run").join(COMPAT_FILE);
        let read = || -> CompatReport {
            let text = std::fs::read_to_string(&path).unwrap();
            serde_json::from_str(&text).unwrap()
        };

        let (state, discovery) = scenario();
        let entries = compat_entries(&state, &discovery, &kernel_without_module());
        report(&entries, true, None);
        assert!(!dir.join("run").exists());

        report(&entries, true, Some(&writer));
        let written = read();
        assert_eq!(written.schema, 1);
        let names: Vec<&str> = written.droplets.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["cam-broken", "cam-partial"]);
        assert_eq!(written.droplets[0].compat, [CompatCode::ModuleNotBuilt]);

        report(&[], true, Some(&writer));
        assert!(read().droplets.is_empty());
    }
}

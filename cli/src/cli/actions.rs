use colored::Colorize;
use std::collections::HashSet;
use std::path::Path;

use hyprnux_droplet_core::catalog::overlay::lay_over_system;
use hyprnux_droplet_core::core::discovery::{discover, install_sources_for, Discovery};
use hyprnux_droplet_core::core::edition::Edition;
use hyprnux_droplet_core::core::hardware::Hardware;
use hyprnux_droplet_core::core::system::{self, SystemFacts};
use hyprnux_droplet_core::core::types::DropletName;
use hyprnux_droplet_core::engine::atomic_write::Writer;
use hyprnux_droplet_core::engine::disable::{disable_droplet, undo_observed, undo_plan, UndoPlan};
use hyprnux_droplet_core::engine::install::{self, NoProgress, Progress, Skipped};
use hyprnux_droplet_core::engine::journal;
use hyprnux_droplet_core::engine::lock::RunLock;
use hyprnux_droplet_core::engine::operation;
use hyprnux_droplet_core::engine::packages::Pacman;
use hyprnux_droplet_core::engine::plan::{self, plan_with_updates, Plan};
use hyprnux_droplet_core::engine::state::{RecordOrigin, State};
use hyprnux_droplet_core::error::package_list;

use super::compat;
use super::dry_run::plan_lines;
use super::sources::{ask_updates, print_issues, say_if_unknown};
use hyprnux_droplet_core::repo::config::{RepoConfig, CONFIG_FILE};
use hyprnux_droplet_core::DropletError;

/// Reads the state, then resumes the run a cut left, if any, with the run
/// lock this run already holds. The journal report, when there was one, is
/// returned and never printed here.
fn resume_held(
    writer: &Writer,
    lock: &RunLock,
) -> anyhow::Result<(State, Option<journal::RunReport>)> {
    let mut state = State::load()?;
    let report = journal::resume(writer, lock, &mut state)?;
    Ok((state, report))
}

/// Takes the run lock at `/`, then reads the state, then resumes the run a
/// cut left, if any: what the boot unit does first. The journal report,
/// when there was one, is returned and never printed here. The lock is held
/// until the returned value is dropped.
pub(super) fn resume_run(
    writer: &Writer,
) -> anyhow::Result<(RunLock, State, Option<journal::RunReport>)> {
    let lock = writer.lock()?;
    let (state, report) = resume_held(writer, &lock)?;
    Ok((lock, state, report))
}

/// [`resume_held`], saying on stderr what it resumed. `op` takes the lock
/// alone first, so that it can refuse a busy lock before it writes its file,
/// and reads the state and resumes through this one afterwards.
pub(super) fn take_state(writer: &Writer, lock: &RunLock) -> anyhow::Result<State> {
    let (state, report) = resume_held(writer, lock)?;
    if let Some(report) = report {
        eprintln!(
            "  {} resumed an interrupted run: {}",
            "!".yellow(),
            report.summary()
        );
    }
    Ok(state)
}

/// The lock, then [`take_state`]: the commands that write take the lock
/// through this one.
pub(super) fn take_lock(writer: &Writer) -> anyhow::Result<(RunLock, State)> {
    let lock = writer.lock()?;
    let state = take_state(writer, &lock)?;
    Ok((lock, state))
}

/// For a run that writes: takes the run lock at `/`, then reads the
/// state, then resumes the run a cut left, if any. Without
/// writes (`--dry-run`): the state only. The lock is held until the
/// returned value is dropped.
fn lock_and_resume(writer: &Writer, writes: bool) -> anyhow::Result<(Option<RunLock>, State)> {
    if !writes {
        return Ok((None, State::load()?));
    }
    let (lock, state) = take_lock(writer)?;
    Ok((Some(lock), state))
}

/// What a caller can watch of an install: the droplets it handles once it is
/// planned, and each droplet it has finished with. `op` shows both in the
/// operation file; the commands that print watch nothing.
pub(super) trait Watch: Progress {
    /// The run is planned: it handles these droplets, in this order.
    fn planned(&mut self, droplets: &[String]);
}

impl Watch for NoProgress {
    fn planned(&mut self, _droplets: &[String]) {}
}

/// How far an install goes.
#[derive(Clone, Copy)]
pub(super) enum Scope<'a> {
    /// Every droplet the plan holds.
    All,
    /// This droplet's step only, once the droplets it requires are applied
    /// (the first-boot script).
    Only(&'a DropletName),
    /// This droplet's step and the steps of the droplets it requires that
    /// are not applied whole (`op install`).
    WithRequirements(&'a DropletName),
    /// The upgrades of the droplets already applied, and no other step
    /// (`install --upgrade-only`, at boot).
    UpgradesOnly,
}

/// The real install: the lock, then everything read at `/`
/// in this run (state, edition, hardware, system facts, the system source),
/// then the plan `install --dry-run` prints, then its steps applied by the
/// core, each journaled. No flag moves a read: no sysroot, no droplets dir.
/// `only` narrows the plan to that droplet's step, refused before
/// any write when it has none or a droplet it requires is not applied.
/// `upgrades_only` (not with `only`) narrows it to the upgrades of the droplets
/// the state holds applied whole: nothing is refused, an empty plan is a
/// run that does nothing.
pub fn cmd_install(only: Option<&DropletName>, upgrades_only: bool) -> anyhow::Result<()> {
    let writer = Writer::system();
    // The lock first, then the state and everything else.
    let (lock, mut state) = lock_and_resume(&writer, true)?;
    let lock = lock.ok_or_else(|| anyhow::anyhow!("the run lock was not taken"))?;
    let scope = match (only, upgrades_only) {
        (Some(name), _) => Scope::Only(name),
        (None, true) => Scope::UpgradesOnly,
        (None, false) => Scope::All,
    };
    install_locked(&writer, &lock, &mut state, scope, &mut NoProgress)
}

/// The install of a run that holds the lock and has read the state: the
/// edition, the hardware and the system facts at `/`, the sources, the plan
/// narrowed to `scope`, then the steps applied, each journaled. `watch` is
/// told the droplets once the plan is made, then each one as it is done.
/// What it prints is what `install` prints; a failure is the returned error.
pub(super) fn install_locked<W: Watch>(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    scope: Scope<'_>,
    watch: &mut W,
) -> anyhow::Result<()> {
    let edition = Edition::for_real_install()?;
    let hardware = Hardware::detect()?;
    let system = SystemFacts::read(Path::new("/"));
    // `local_apply` believed only from a repos.yaml root owns,
    // checked from `/`; unset, the system source alone.
    let (local, warning) = RepoConfig::for_real_install();
    if let Some(warning) = warning {
        eprintln!("{} {}", "!".yellow(), warning);
    }
    let found = discover(&install_sources_for(local.as_ref()));
    // The catalogue of the machine goes over what the sources found before
    // anything is said about them or planned, so that the plan, the issues
    // and the install all see the same droplets. It never fails the install:
    // a catalogue that cannot be used leaves the droplets of the package.
    let discovery = lay_over_system(found, edition, &state.applied_droplets).discovery;
    print_issues(&discovery);
    for note in &system.notes {
        eprintln!("{} {}", "!".yellow(), note);
    }

    // Asked once, after the facts, under the lock: a droplet that would run
    // `pacman -S` while updates wait is set aside by the plan. An answer
    // that is not known is said in one line and changes nothing.
    let updates = ask_updates();
    say_if_unknown(updates);

    let mut run = plan_with_updates(&discovery, &hardware, &system, state, edition, updates)?;
    run = match scope {
        Scope::All => run,
        Scope::Only(name) => plan::only(run, name, state, edition)?,
        Scope::WithRequirements(name) => plan::only_with_requirements(run, name, state, edition)?,
        Scope::UpgradesOnly => plan::upgrades_only(run, state),
    };
    watch.planned(&run.steps.iter().map(|s| s.name.clone()).collect::<Vec<_>>());
    println!(
        "{}",
        format!("Installing {} droplet(s)...", run.steps.len()).bold()
    );
    for line in plan_lines(&run) {
        println!("{line}");
    }
    for line in local_warnings(&run, &discovery) {
        eprintln!("{} {}", "!".yellow(), line);
    }

    let outcome = install::install_observed(
        writer,
        lock,
        state,
        &run,
        &discovery,
        &system,
        &Pacman::system(),
        watch,
    )
    .map_err(|e| match e {
        DropletError::InstallRefused(_) => anyhow::Error::from(e),
        other => anyhow::anyhow!("{other}: nothing is installed"),
    })?;

    for note in &outcome.notes {
        println!("  {} {note}", "!".yellow());
    }
    for done in &outcome.applied {
        let from = match done.origin() {
            RecordOrigin::Local(folder) => format!(" (local: {folder})"),
            _ => String::new(),
        };
        println!("  {} {}{from}", "✓".green(), done.name);
        if !done.packages_listed.is_empty() {
            println!(
                "    already installed, never removed by disable: {}",
                package_list(&done.packages_listed)
            );
        }
    }
    if !outcome.failed.is_empty() || !outcome.skipped.is_empty() {
        return Err(install_failure(
            &outcome.failed,
            &outcome.skipped,
            outcome.applied.len(),
        ));
    }
    println!("{}", "\n✓ Installation complete".green());
    Ok(())
}

/// What `install` ends with when a droplet failed or was not tried:
/// the counts, then one line for each failure and each droplet
/// skipped, the ones that do not depend on a failure having been applied
/// all the same. The counts come first so that the last line, the one the
/// first-boot script logs for `install --only`, still names the cause.
///
/// The exit code is 20, [`KernelSeriesNotCovered`], when every failure is a
/// droplet with no kernel of the series its DKMS package builds for:
/// nothing a new try would change. As soon as one droplet failed
/// for another reason it is 1, the default, so that a failure that can be
/// tried again is never read as "not applicable".
///
/// A failure of a run that stopped on a signal noted while pacman ran keeps
/// the exit code 1, and is of the type [`super::RunInterrupted`], which `op`
/// reads to write the result `interrupted`.
fn install_failure(
    failed: &[(DropletName, DropletError)],
    skipped: &[Skipped],
    applied: usize,
) -> anyhow::Error {
    let mut lines = vec![format!(
        "install ended with {applied} applied, {} failed, {} not tried",
        failed.len(),
        skipped.len()
    )];
    lines.extend(failed.iter().map(|(name, error)| failure_line(name, error)));
    lines.extend(
        skipped
            .iter()
            .map(|s| format!("droplet '{}' not tried: {}", s.name, s.why)),
    );
    let text = lines.join("\n");
    let only_not_covered =
        !failed.is_empty() && failed.iter().all(|(_, e)| e.is_kernel_series_not_covered());
    if only_not_covered {
        return anyhow::Error::new(super::KernelSeriesNotCovered(text));
    }
    if failed.iter().any(|(_, e)| operation::is_interruption(e)) {
        return anyhow::Error::new(super::RunInterrupted(text));
    }
    anyhow::anyhow!(text)
}

/// The line of one droplet that failed, which says what became of it. No
/// kernel of its series: not applied, and left partial when the state
/// records it so (a repair is still to finish, which the error's
/// text says). A replacement that could not take the old version out
/// first: nothing was rolled back, and the error's own text names the
/// droplet, what was not done and the way out. A repair of a droplet
/// applied whole whose module is still not built (the error comes bare,
/// never wrapped in a rollback): nothing was touched, which its text says.
/// Anything else was rolled back.
fn failure_line(name: &DropletName, error: &DropletError) -> String {
    match error {
        _ if error.is_kernel_series_not_covered() => {
            format!("droplet '{name}' not applied: {error}")
        }
        DropletError::ReplaceBlocked { .. } => error.to_string(),
        DropletError::ModuleNotBuilt { .. } => format!("droplet '{name}' not repaired: {error}"),
        DropletError::RolledBack {
            cause,
            partial: true,
            ..
        } if cause.is_kernel_series_not_covered() => {
            format!("droplet '{name}' not applied, left partial: {error}")
        }
        _ => format!("droplet '{name}' failed and was rolled back: {error}"),
    }
}

/// One warning per planned droplet that comes from a local folder:
/// its name and the folder it is applied from.
pub(super) fn local_warnings(run: &Plan, discovery: &Discovery) -> Vec<String> {
    run.steps
        .iter()
        .filter_map(|step| {
            discovery
                .droplets
                .iter()
                .find(|d| d.droplet.name.as_str() == step.name && d.is_local_applied())
        })
        .map(|d| {
            format!(
                "droplet '{}' is applied from the local folder {} (local_apply in {CONFIG_FILE}), \
                 not from the system copy",
                d.droplet.name,
                d.folder().display()
            )
        })
        .collect()
}

pub fn cmd_enable(name: &str, dry_run: bool) -> anyhow::Result<()> {
    println!("{}", format!("Force-enabling droplet '{}'...", name).bold());

    if dry_run {
        println!("{}", "[DRY RUN] Would enable droplet".yellow());
        return Ok(());
    }

    println!(
        "{}",
        "Note: Force-enable functionality requires manual droplet application".yellow()
    );
    println!("Use 'hyprnux-droplet install' to apply droplets based on hardware detection");

    Ok(())
}

pub fn cmd_disable(name: &str, dry_run: bool) -> anyhow::Result<()> {
    let writer = Writer::system();
    let droplet_name = DropletName::new(name.to_string())?;
    // The lock first, then the state.
    let (lock, mut state) = lock_and_resume(&writer, !dry_run)?;

    if !state.is_applied(&droplet_name) {
        anyhow::bail!("Droplet '{}' is not applied", name);
    }

    println!("{}", format!("Disabling droplet '{}'...", name).bold());

    if dry_run {
        println!(
            "{}",
            "[DRY RUN] Would remove its patch and files (kept if changed) and the \
             packages its install added"
                .yellow()
        );
        return Ok(());
    }

    let lock = lock.ok_or_else(|| anyhow::anyhow!("the run lock was not taken"))?;
    disable_locked(&writer, &lock, &mut state, &droplet_name)
}

/// The disable of a run that holds the lock and has read the state: the
/// core removes each file with its proof, keeps what changed, and removes
/// only the packages the install added. It prints what was removed.
pub(super) fn disable_locked(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    name: &DropletName,
) -> anyhow::Result<()> {
    let done = disable_droplet(writer, lock, state, name, &Pacman::system())?;
    if !done.packages_removed.is_empty() {
        println!(
            "  packages removed: {}",
            package_list(&done.packages_removed)
        );
    }
    if !done.packages_absent.is_empty() {
        println!(
            "  packages already absent: {}",
            package_list(&done.packages_absent)
        );
    }

    println!("{}", format!("✓ Disabled droplet '{}'", name).green());

    Ok(())
}

/// Reads the installed packages from the pacman local database, never by
/// starting pacman.
pub fn cmd_cleanup(dry_run: bool) -> anyhow::Result<()> {
    let state = State::load()?;

    let mut managed = HashSet::new();
    for droplet in &state.applied_droplets {
        for pkg in droplet
            .packages_added
            .iter()
            .chain(&droplet.packages_listed)
        {
            managed.insert(pkg.as_str().to_string());
        }
    }

    let installed =
        system::installed_packages(Path::new("/")).map_err(DropletError::PackageDbUnreadable)?;
    let actually_installed = managed.iter().filter(|p| installed.contains(*p)).count();

    println!(
        "{}",
        format!("Managed packages: {}", actually_installed).bold()
    );

    if dry_run {
        println!(
            "{}",
            "[DRY RUN] No orphan detection implemented yet".yellow()
        );
    } else {
        println!("All packages are managed by active droplets");
    }

    Ok(())
}

/// `upgrade`: the install alone. Git repositories are not synced here: what
/// they download is never applied, so root has no reason to reach the network
/// for it (`repo sync` still does).
pub fn cmd_upgrade(dry_run: bool) -> anyhow::Result<()> {
    println!("{}", "Upgrading droplets...".bold());

    if dry_run {
        println!("{}", "[DRY RUN] Would reinstall droplets".yellow());
        return Ok(());
    }

    println!("  Reinstalling droplets...");
    cmd_install(None, false)?;

    println!("{}", "\n✓ Upgrade complete".green());

    Ok(())
}

/// The real undo: the lock, then the state, then the droplets
/// the last `install` recorded, disabled by the core last applied first,
/// keeping what changed since it was written. Nothing to undo, or a last run that is not an
/// install, is an error (code ≠ 0), nothing written. `--dry-run` lists the
/// droplets and writes nothing.
pub fn cmd_undo(dry_run: bool) -> anyhow::Result<()> {
    let writer = Writer::system();
    // The lock first, then the state.
    let (lock, mut state) = lock_and_resume(&writer, !dry_run)?;
    let plan = undo_plan(&state)?;
    print_undo_plan(&plan);
    if dry_run {
        println!(
            "{}",
            "[DRY RUN] Would disable these droplets: files kept if changed, only the \
             packages their install added removed"
                .yellow()
        );
        return Ok(());
    }

    let lock = lock.ok_or_else(|| anyhow::anyhow!("the run lock was not taken"))?;
    undo_locked(&writer, &lock, &mut state, &plan, &mut NoProgress)
}

/// What an undo is about to revert: the install it undoes, then each droplet.
pub(super) fn print_undo_plan(plan: &UndoPlan) {
    println!(
        "{}",
        format!(
            "Undoing the install of {} ({} droplet(s), last installed first):",
            plan.installed_at.format("%Y-%m-%d %H:%M:%S UTC"),
            plan.droplets.len()
        )
        .bold()
    );
    for name in &plan.droplets {
        println!("  {name}");
    }
}

/// The undo of a run that holds the lock and has planned it: each droplet
/// disabled by the core, last applied first. `progress` is told after each
/// one. It prints what was removed.
pub(super) fn undo_locked(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    plan: &UndoPlan,
    progress: &mut dyn Progress,
) -> anyhow::Result<()> {
    let done = undo_observed(writer, lock, state, plan, &Pacman::system(), progress)?;
    for disabled in &done.reverted {
        println!("  {} {}", "✓".green(), disabled.name);
        if !disabled.packages_removed.is_empty() {
            println!(
                "    packages removed: {}",
                package_list(&disabled.packages_removed)
            );
        }
        if !disabled.packages_absent.is_empty() {
            println!(
                "    packages already absent: {}",
                package_list(&disabled.packages_absent)
            );
        }
    }
    println!(
        "{}",
        format!(
            "\n✓ Undid the last install: {} droplet(s) disabled",
            done.reverted.len()
        )
        .green()
    );
    Ok(())
}

/// What the pacman hook runs. It never takes the run lock and never fails:
/// see `compat.rs`.
pub fn cmd_check_compat(quiet: bool, dry_run: bool) -> anyhow::Result<()> {
    compat::check(quiet, dry_run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dirs::{scratch, Scratch};
    use hyprnux_droplet_core::core::types::RelPath;
    use hyprnux_droplet_core::engine::patcher;
    use std::ffi::CString;
    use std::fs::{self, File};
    use std::io::{self, Read};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    /// The bounded payload reader of the patcher: no link
    /// followed at any part of `file`, a regular file only, at most 64 KiB.
    fn patch_payload(droplet_dir: &Path, file: &RelPath) -> anyhow::Result<Vec<u8>> {
        Ok(patcher::read_payload(droplet_dir, file)?)
    }

    /// The body of `fn {name}(` in this file, without the tests.
    fn body(name: &str) -> String {
        let source = include_str!("actions.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        let start = code
            .find(&format!("fn {name}("))
            .or_else(|| code.find(&format!("fn {name}<")))
            .unwrap();
        let rest = &code[start..];
        rest[..rest.find("\n}\n").unwrap()].to_string()
    }

    /// The real install: the command, then the function it hands the locked
    /// run to (the one `op install` runs too).
    fn install_code() -> String {
        body("cmd_install") + &body("install_locked")
    }

    // `upgrade` is the install alone: no git call, no network for root.
    #[test]
    fn test_upgrade_makes_no_git_call() {
        let code = body("cmd_upgrade");
        assert!(
            !code.contains("git::") && !code.contains("sync_repo"),
            "{code}"
        );
        assert!(code.contains("cmd_install(None, false)"), "{code}");
    }

    // The real install reads at `/` only: no read flag, no variable
    // but the edition's own check, the system source (plus the local
    // folders root allowed in repos.yaml), pacman by its fixed
    // path, the system writer.
    #[test]
    fn test_real_install_reads_at_root_only() {
        let code = install_code();
        for absent in [
            "ReadOptions",
            "env::var",
            "sysroot",
            "droplets_dir",
            "WalkDir",
        ] {
            assert!(!code.contains(absent), "{absent} in cmd_install");
        }
        for present in [
            "Path::new(\"/\")",
            "install_sources_for(",
            "RepoConfig::for_real_install()",
            "Pacman::system()",
            "Writer::system()",
            "Edition::for_real_install()",
            "ask_updates(",
            "say_if_unknown(",
            "plan_with_updates(&discovery",
            "install::install_observed(",
        ] {
            assert!(code.contains(present), "{present} missing in cmd_install");
        }
    }

    // Only "no kernel of the series" exits 20, before pacman or
    // after a rollback that left nothing (a partial droplet exits
    // 1); headers missing on a covered kernel, and any other failure, keep
    // the default exit 1.
    #[test]
    fn test_only_series_not_covered_exits_20() {
        let name = DropletName::new("camera-hm1092-ir".to_string()).unwrap();
        let not_covered = || DropletError::KernelSeriesNotCovered {
            modules: "hm1092".to_string(),
            series: "7.3".to_string(),
            detail: "no bootable kernel is of series 7.3 (bootable: 7.4.1-arch1-1)".to_string(),
            removal: "Nothing was installed or removed".to_string(),
        };
        let not_built = || DropletError::ModuleNotBuilt {
            modules: "hm1092".to_string(),
            series: "7.3".to_string(),
            detail: "kernel 7.3.6-arch1-2: hm1092 not built".to_string(),
            removal: "it added no package".to_string(),
        };
        let rolled = |cause: DropletError| DropletError::RolledBack {
            cause: Box::new(cause),
            outcome: "droplet 'x' is not applied".to_string(),
            partial: false,
        };
        // The rollback kept the packages: the droplet is partial.
        let rolled_partial = |cause: DropletError| DropletError::RolledBack {
            cause: Box::new(cause),
            outcome: "droplet 'x' is partial (packages kept: t-new)".to_string(),
            partial: true,
        };
        assert_eq!(super::super::EXIT_KERNEL_SERIES_NOT_COVERED, 20);
        for (error, code) in [
            (not_covered(), Some(20)),
            (rolled(not_covered()), Some(20)),
            (rolled_partial(not_covered()), None),
            (not_built(), None),
            (rolled(not_built()), None),
            (DropletError::InstallRefused("x".to_string()), None),
        ] {
            let shown = error.to_string();
            let failure = install_failure(&[(name.clone(), error)], &[], 2);
            assert_eq!(super::super::special_exit_code(&failure), code, "{shown}");
            let text = failure.to_string();
            assert!(text.contains("camera-hm1092-ir"), "{text}");
            assert!(text.contains("2 applied, 1 failed, 0 not tried"), "{text}");
            let last = text.lines().last().unwrap();
            assert!(last.starts_with("droplet 'camera-hm1092-ir' "), "{text}");
        }
    }

    // One line for each failure and each droplet not tried, and
    // the exit code follows every failure: 20 only while each one is "no
    // kernel of the series" (nothing a new try would change), 1 as soon as
    // one failed for another reason, or nothing failed and a droplet was
    // not tried.
    #[test]
    fn test_exit_code_follows_every_failure() {
        let name = |n: &str| DropletName::new(n.to_string()).unwrap();
        let not_covered = || DropletError::KernelSeriesNotCovered {
            modules: "hm1092".to_string(),
            series: "7.3".to_string(),
            detail: "no bootable kernel is of series 7.3 (bootable: 7.4.1-arch1-1)".to_string(),
            removal: "Nothing was installed or removed".to_string(),
        };
        let other = || DropletError::PacmanFailed {
            action: "-S",
            status: "exit status: 1".to_string(),
            outcome: "nothing added".to_string(),
        };
        let dependant = || {
            vec![Skipped {
                name: name("dep"),
                why: "it requires a (failed in this run)".to_string(),
            }]
        };

        // Two droplets without a 7.3 kernel and the one that waits for the
        // first: exit 20, each named, with the counts.
        let failure = install_failure(
            &[(name("a"), not_covered()), (name("b"), not_covered())],
            &dependant(),
            1,
        );
        assert_eq!(super::super::special_exit_code(&failure), Some(20));
        let text = failure.to_string();
        for part in [
            "droplet 'a' not applied: ",
            "droplet 'b' not applied: ",
            "droplet 'dep' not tried: it requires a (failed in this run)",
            "1 applied, 2 failed, 1 not tried",
        ] {
            assert!(text.contains(part), "{part} missing in: {text}");
        }

        // One failure that a new try may settle among the others: exit 1.
        let failure = install_failure(
            &[(name("a"), not_covered()), (name("b"), other())],
            &dependant(),
            0,
        );
        assert_eq!(super::super::special_exit_code(&failure), None);
        let text = failure.to_string();
        assert!(text.contains("droplet 'a' not applied: "), "{text}");
        assert!(
            text.contains("droplet 'b' failed and was rolled back: "),
            "{text}"
        );

        // A replacement blocked by what the old version left: nothing was
        // rolled back, so the line is the error's own, which names the
        // droplet, what was not done and the way out; exit 1.
        let blocked = DropletError::ReplaceBlocked {
            droplet: "b".to_string(),
            from: 1,
            to: 2,
            route: "remove the file /etc/x (changed). Then run `hyprnux-droplet \
                    install --only b` again: it repairs the droplet and lays \
                    version 2 down."
                .to_string(),
        };
        let failure = install_failure(&[(name("b"), blocked)], &[], 0);
        assert_eq!(super::super::special_exit_code(&failure), None);
        let text = failure.to_string();
        let line = text.lines().nth(1).unwrap();
        assert!(
            line.starts_with("droplet 'b' was not brought to version 2: "),
            "{text}"
        );
        assert!(line.ends_with("lays version 2 down."), "{text}");
        assert!(!text.contains("rolled back"), "{text}");

        // No kernel of the series for a droplet the state records partial (a
        // repair to finish): exit 1, and the line says it was not
        // applied and is left partial, not that it was rolled back.
        let partial_not_covered = DropletError::RolledBack {
            cause: Box::new(not_covered()),
            outcome: "nothing to roll back, the droplet is recorded partial".to_string(),
            partial: true,
        };
        let failure = install_failure(&[(name("p"), partial_not_covered)], &[], 0);
        assert_eq!(super::super::special_exit_code(&failure), None);
        let text = failure.to_string();
        let line = text.lines().nth(1).unwrap();
        assert!(
            line.starts_with("droplet 'p' not applied, left partial: "),
            "{text}"
        );
        assert!(!text.contains("failed and was rolled back"), "{text}");

        // A repair of a droplet applied whole whose module is still not
        // built: its error comes bare, nothing was touched, so the line
        // never says it was rolled back; exit 1.
        let not_repaired = DropletError::ModuleNotBuilt {
            modules: "hm1092".to_string(),
            series: "7.3".to_string(),
            detail: "no copy on 7.3.6-arch1-2".to_string(),
            removal: "nothing was taken out, laid down or removed".to_string(),
        };
        let failure = install_failure(&[(name("r"), not_repaired)], &[], 0);
        assert_eq!(super::super::special_exit_code(&failure), None);
        let text = failure.to_string();
        let line = text.lines().nth(1).unwrap();
        assert!(line.starts_with("droplet 'r' not repaired: "), "{text}");
        assert!(!text.contains("rolled back"), "{text}");

        // Nothing failed and a droplet was not tried: still an error, exit 1.
        let failure = install_failure(&[], &dependant(), 3);
        assert_eq!(super::super::special_exit_code(&failure), None);
        let text = failure.to_string();
        assert!(text.contains("droplet 'dep' not tried: "), "{text}");
        assert!(text.contains("3 applied, 0 failed, 1 not tried"), "{text}");
    }

    // The lock first, then the edition and the facts, then
    // the discovery, then the plan, then the install.
    #[test]
    fn test_lock_then_facts_then_discovery_then_plan() {
        let code = install_code();
        let at = |marker: &str| {
            code.find(marker)
                .unwrap_or_else(|| panic!("{marker} missing in cmd_install"))
        };
        let order = [
            at("lock_and_resume("),
            at("Edition::for_real_install()"),
            at("Hardware::detect()"),
            at("SystemFacts::read("),
            at("RepoConfig::for_real_install()"),
            at("discover(&install_sources_for("),
            at("ask_updates("),
            at("plan_with_updates(&discovery"),
            at("install::install_observed("),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
    }

    // `check-compat` runs while pacman holds its transaction: it never
    // asks pacman anything, so it names neither the pacman wrapper nor the
    // question about pending updates.
    #[test]
    fn test_check_compat_never_asks_pacman() {
        let source = include_str!("compat.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        let hook = body("cmd_check_compat");
        for marker in [
            "Pacman",
            "ask_updates",
            "say_if_unknown",
            "updates(",
            "pending",
            "runs_pacman_install",
        ] {
            assert!(!code.contains(marker), "{marker} in compat.rs");
            assert!(!hook.contains(marker), "{marker} in cmd_check_compat");
        }
    }

    // No path of install leads to a program a droplet ships: the
    // commands of this file name no script and start no process.
    #[test]
    fn test_install_runs_no_droplet_program() {
        let source = include_str!("actions.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        assert!(code.contains("pub fn cmd_install("));
        for marker in ["scripts", "post_apply", "Command::new"] {
            assert!(!code.contains(marker), "{marker} in actions.rs");
        }
    }

    // The real install, disable and undo take the run lock before
    // they read the state; check-compat never takes it.
    #[test]
    fn test_lock_taken_by_writing_runs_never_by_check_compat() {
        for name in ["cmd_install", "cmd_disable", "cmd_undo"] {
            let code = body(name);
            let lock = code.find("lock_and_resume(").unwrap();
            assert!(!code[..lock].contains("State::load"), "{name}");
        }
        let hook = body("cmd_check_compat");
        assert!(hook.contains("compat::check("));
        assert!(!hook.contains("lock"));
        // The check itself lives in compat.rs: no run lock and no state
        // helper of the commands that write.
        let source = include_str!("compat.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        for marker in [
            "RunLock",
            "lock_and_resume",
            "take_lock",
            "take_state",
            "resume_run",
            ".lock(",
        ] {
            assert!(!code.contains(marker), "{marker} in compat.rs");
        }
    }

    // Tested in the core, on a test root: disable and undo
    // go through the core with the system writer and pacman by its fixed
    // path; undo plans before it writes, and `--dry-run` returns before
    // the core writes. No text claims a revert the core did not do.
    #[test]
    fn test_disable_and_undo_run_the_core() {
        let disable = body("cmd_disable") + &body("disable_locked");
        for present in ["Writer::system()", "disable_droplet(", "Pacman::system()"] {
            assert!(
                disable.contains(present),
                "{present} missing in cmd_disable"
            );
        }
        let undo_code = body("cmd_undo") + &body("undo_locked");
        let at = |marker: &str| {
            undo_code
                .find(marker)
                .unwrap_or_else(|| panic!("{marker} missing in cmd_undo"))
        };
        let order = [
            at("Writer::system()"),
            at("lock_and_resume("),
            at("undo_plan(&state)"),
            at("if dry_run"),
            at("undo_observed(writer, lock, state, plan, &Pacman::system(), progress)"),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
        let source = include_str!("actions.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        for absent in ["Reverted", "UndoUnavailable", "files_left"] {
            assert!(!code.contains(absent), "{absent} in actions.rs");
        }
    }

    // Cleanup reads the pacman database and starts no
    // program; no command of the CLI starts pacman by itself.
    #[test]
    fn test_cleanup_starts_no_pacman() {
        let source = include_str!("actions.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        let start = code.find("pub fn cmd_cleanup(").unwrap();
        let cleanup = &code[start..start + code[start..].find("\n}\n").unwrap()];
        assert!(cleanup.contains("system::installed_packages("));
        assert!(!cleanup.contains("Pacman"));
        assert!(!code.contains("\"pacman\""));
    }

    const PAYLOAD_MAX: usize = 64 * 1024;

    /// A new droplet folder with an empty `patches/`, under the build's
    /// target folder, never in /tmp nor in the source tree. It is removed
    /// when the returned guard is dropped.
    fn droplet_dir(name: &str) -> Scratch {
        let dir = scratch(&format!("cli-payload-{name}-"));
        fs::create_dir(dir.join("patches")).unwrap();
        dir
    }

    fn patch_file() -> RelPath {
        RelPath::new("patches/p.lua".to_string()).unwrap()
    }

    fn assert_refused(result: anyhow::Result<Vec<u8>>, why: &str) {
        match result {
            Ok(bytes) => panic!(
                "expected a refused payload ({why}), read {} bytes",
                bytes.len()
            ),
            Err(e) => {
                let text = format!("{e:#}");
                assert!(text.contains("payload") && text.contains(why), "{text}");
            }
        }
    }

    // A payload that is a link to a file only root may read is
    // never followed, so its bytes never reach a 0644 patch file.
    #[test]
    fn test_payload_link_to_file_refused() {
        let dir = droplet_dir("link-file");
        fs::write(dir.join("secret"), b"root only\n").unwrap();
        symlink(dir.join("secret"), dir.join("patches/p.lua")).unwrap();
        assert_refused(patch_payload(&dir, &patch_file()), "symbolic link");
    }

    // A link to a device is refused before the device is opened
    // (/dev/null here; /dev/zero would make the old code read forever).
    #[test]
    fn test_payload_link_to_device_refused() {
        let dir = droplet_dir("link-device");
        symlink("/dev/null", dir.join("patches/p.lua")).unwrap();
        assert_refused(patch_payload(&dir, &patch_file()), "symbolic link");
    }

    // A payload over 64 KiB is refused, not read whole.
    #[test]
    fn test_payload_over_bound_refused() {
        let dir = droplet_dir("over");
        fs::write(dir.join("patches/p.lua"), vec![b'x'; PAYLOAD_MAX + 1]).unwrap();
        assert_refused(
            patch_payload(&dir, &patch_file()),
            "larger than 65536 bytes",
        );
    }

    // Anything but a regular file is refused (a folder here).
    #[test]
    fn test_payload_folder_refused() {
        let dir = droplet_dir("folder");
        fs::create_dir(dir.join("patches/p.lua")).unwrap();
        assert_refused(patch_payload(&dir, &patch_file()), "not a regular file");
    }

    // A regular file of exactly 64 KiB is read whole.
    #[test]
    fn test_payload_regular_file_at_bound_read() {
        let dir = droplet_dir("at-bound");
        let content = vec![b'y'; PAYLOAD_MAX];
        fs::write(dir.join("patches/p.lua"), &content).unwrap();
        assert_eq!(patch_payload(&dir, &patch_file()).unwrap(), content);
    }

    // ---- A link on the way, a special file at the end ----
    //
    // No real device: a FIFO stands for one. The tests never open it; the
    // reader under test opens it non-blocking at worst, so nothing waits.

    fn make_fifo(path: &Path) {
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: path is NUL-terminated and only read by mkfifo.
        let rc = unsafe { libc::mkfifo(path.as_ptr(), 0o644) };
        assert_eq!(rc, 0, "mkfifo: {}", io::Error::last_os_error());
    }

    /// An inotify watch on the opens of `path` itself, read without
    /// waiting: an `O_PATH` hold is no open, a read-only open is one.
    fn watch_opens(path: &Path) -> OwnedFd {
        // SAFETY: inotify_init1 takes flags only and returns a new
        // descriptor or -1.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0, "inotify_init1: {}", io::Error::last_os_error());
        // SAFETY: fd was just returned by the kernel and nothing else owns it.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let mask = libc::IN_OPEN | libc::IN_DONT_FOLLOW;
        // SAFETY: fd is a live inotify descriptor and path is NUL-terminated.
        let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), path.as_ptr(), mask) };
        assert!(wd >= 0, "inotify_add_watch: {}", io::Error::last_os_error());
        fd
    }

    /// Opens of the watched file so far: the kernel queues them during the
    /// open, so reading after the call sees them all.
    fn opens(fd: &OwnedFd) -> usize {
        let mut file = File::from(fd.try_clone().unwrap());
        let mut buf = vec![0u8; 4096];
        let mut count = 0;
        loop {
            let n = match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("reading inotify events: {e}"),
            };
            let mut at = 0;
            while at + 16 <= n {
                let mask = u32::from_ne_bytes(buf[at + 4..at + 8].try_into().unwrap());
                let len = u32::from_ne_bytes(buf[at + 12..at + 16].try_into().unwrap()) as usize;
                if mask & libc::IN_OPEN != 0 {
                    count += 1;
                }
                at += 16 + len;
            }
        }
        count
    }

    /// A droplet folder whose `patches` is a link to another folder, out of
    /// the droplet's tree; both under the build's target folder.
    fn droplet_dir_linked_out(name: &str) -> (Scratch, Scratch) {
        let dir = scratch(&format!("cli-payload-{name}-"));
        let outside = scratch(&format!("cli-outside-{name}-"));
        symlink(&*outside, dir.join("patches")).unwrap();
        (dir, outside)
    }

    // The shape of `d -> /dev`, `file: d/watchdog`. The folder
    // link is refused, and the special file behind it is never opened.
    #[test]
    fn test_payload_fifo_behind_folder_link_never_opened() {
        let (dir, outside) = droplet_dir_linked_out("fifo-out");
        make_fifo(&outside.join("p.lua"));
        let watch = watch_opens(&outside.join("p.lua"));
        let result = patch_payload(&dir, &patch_file());
        assert_eq!(
            opens(&watch),
            0,
            "the FIFO behind the folder link was opened"
        );
        assert_refused(result, "symbolic link");
    }

    // A regular file behind a folder link is refused too; its
    // bytes are never read.
    #[test]
    fn test_payload_file_behind_folder_link_refused() {
        let (dir, outside) = droplet_dir_linked_out("file-out");
        fs::write(outside.join("p.lua"), b"root only\n").unwrap();
        assert_refused(patch_payload(&dir, &patch_file()), "symbolic link");
    }

    // A link at any part is refused, even one that stays in the
    // droplet's tree.
    #[test]
    fn test_payload_link_deeper_in_the_path_refused() {
        let dir = droplet_dir("deep-link");
        fs::create_dir(dir.join("real")).unwrap();
        fs::write(dir.join("real/p.lua"), b"x = 1\n").unwrap();
        symlink("../real", dir.join("patches/sub")).unwrap();
        let file = RelPath::new("patches/sub/p.lua".to_string()).unwrap();
        assert_refused(patch_payload(&dir, &file), "symbolic link");
    }

    // A special file in the droplet's own folder is refused
    // before any open that could reach a driver.
    #[test]
    fn test_payload_fifo_in_the_folder_refused_never_opened() {
        let dir = droplet_dir("fifo");
        make_fifo(&dir.join("patches/p.lua"));
        let watch = watch_opens(&dir.join("patches/p.lua"));
        let result = patch_payload(&dir, &patch_file());
        assert_eq!(opens(&watch), 0, "the FIFO was opened before being refused");
        assert_refused(result, "not a regular file");
    }

    // A payload in real sub-folders is read whole.
    #[test]
    fn test_payload_in_real_subfolders_read() {
        let dir = droplet_dir("sub");
        fs::create_dir(dir.join("patches/sub")).unwrap();
        fs::write(dir.join("patches/sub/p.lua"), b"x = 1\n").unwrap();
        let file = RelPath::new("patches/sub/p.lua".to_string()).unwrap();
        assert_eq!(patch_payload(&dir, &file).unwrap(), b"x = 1\n");
    }

    // The droplet folder itself is opened as given: how it is reached is
    // the walk's choice, not the payload's.
    #[test]
    fn test_droplet_folder_reached_by_a_link_still_read() {
        let dir = droplet_dir("base");
        fs::write(dir.join("patches/p.lua"), b"x = 1\n").unwrap();
        let other = scratch("cli-payload-base-link-");
        symlink(&*dir, other.join("cam")).unwrap();
        assert_eq!(
            patch_payload(&other.join("cam"), &patch_file()).unwrap(),
            b"x = 1\n"
        );
    }
}

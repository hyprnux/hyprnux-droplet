//! `op` and `resume`: the hidden commands behind the Settings app and the
//! boot unit.
//!
//! `op install <name>`, `op remove <name>` and `op undo` make one change and
//! keep the operation file (`/run/hyprnux-droplet/operation.json`, described
//! in `SETTINGS-CONTRACT.md`) up to date from the first moment to the last,
//! so that Settings, which only reads that file, can show what is going on
//! even after its window was closed. Each one is the same run as the command
//! of the same name (`install`, `disable`, `undo`): the engine's own
//! messages go to the standard output and error, which is the unit's
//! journal, and never into the file. `op` adds only what a program needs
//! that a person does not: the file, a shutdown inhibitor, and a result.
//!
//! The file says `queued` from the first moment, and the check of the name
//! comes after it, so that even a bad name leaves a file closed `refused`.
//! The run lock is taken as `install` takes it and held until the process
//! ends: the file is closed while the lock is still held, so another run
//! never starts between the end of the work and the end of the file.
//!
//! `op finish` closes a file that still says `running` (the process was
//! killed or stopped past its time) and touches nothing else. `resume`
//! replays the journal a cut left, which the boot unit asks for.
//!
//! Exit codes: 0 for `ok` and `not_applicable`, 1 for every other result,
//! 2 for a usage error (the argument parser).

use std::path::Path;

use colored::Colorize;
use hyprnux_droplet_core::core::discovery::{discover, install_sources_for, Discovery};
use hyprnux_droplet_core::core::types::DropletName;
use hyprnux_droplet_core::engine::atomic_write::Writer;
use hyprnux_droplet_core::engine::disable::undo_plan;
use hyprnux_droplet_core::engine::install::Progress;
use hyprnux_droplet_core::engine::lock::RunLock;
use hyprnux_droplet_core::engine::operation::{
    inhibit_reason, is_interruption, Inhibitor, OperationFile, OperationWriter, Step, Tally, Verb,
    Verdict, LOCALE_CONF,
};
use hyprnux_droplet_core::engine::state::{DropletStatus, State};
use hyprnux_droplet_core::repo::config::RepoConfig;
use hyprnux_droplet_core::DropletError;

use super::actions::{self, Scope, Watch};
use super::sources::print_issues;
use super::{special_exit_code, OpCommands, RunInterrupted};

/// The most of a name the file shows: the file never grows past its bound,
/// whatever was typed.
const NAME_SHOWN_MAX: usize = 64;

/// What was asked, with the name as it was typed.
enum Request {
    Install(String),
    Remove(String),
    Undo,
}

impl Request {
    fn verb(&self) -> Verb {
        match self {
            Request::Install(_) => Verb::Install,
            Request::Remove(_) => Verb::Remove,
            Request::Undo => Verb::Undo,
        }
    }

    /// The name as typed, cut to what the file shows; `None` for `undo`.
    fn name(&self) -> Option<String> {
        match self {
            Request::Install(name) | Request::Remove(name) => {
                Some(name.chars().take(NAME_SHOWN_MAX).collect())
            }
            Request::Undo => None,
        }
    }
}

/// What was asked, with its name checked.
enum Job {
    Install(DropletName),
    Remove(DropletName),
    Undo,
}

impl Job {
    /// Refused when the name is not a droplet name.
    fn check(request: &Request) -> Result<Self, DropletError> {
        Ok(match request {
            Request::Install(name) => Job::Install(DropletName::new(name.clone())?),
            Request::Remove(name) => Job::Remove(DropletName::new(name.clone())?),
            Request::Undo => Job::Undo,
        })
    }
}

/// The operation file of this run, written at every change. A file that
/// cannot be written is said once on stderr, and the run goes on: the change
/// matters more than its progress report.
struct Tracker {
    writer: OperationWriter,
    file: OperationFile,
    warned: bool,
}

impl Tracker {
    /// Writes the file at once: running, queued, nothing planned.
    fn begin(writer: OperationWriter, verb: Verb, name: Option<String>) -> anyhow::Result<Self> {
        let file = OperationFile::start(verb, name)?;
        let mut tracker = Self {
            writer,
            file,
            warned: false,
        };
        tracker.save();
        Ok(tracker)
    }

    fn save(&mut self) {
        if let Err(error) = self.writer.write(&self.file) {
            if !self.warned {
                self.warned = true;
                eprintln!(
                    "{} the operation file is not written: {error}",
                    "!".yellow()
                );
            }
        }
    }

    fn step(&mut self, step: Step) {
        self.file.step = Some(step);
        self.save();
    }

    fn finish(&mut self, verdict: Verdict) {
        self.file.finish(verdict);
        self.save();
    }
}

impl Progress for Tracker {
    fn droplet_done(&mut self, _name: &DropletName, done: usize, total: usize) {
        self.file.progress = Some(Tally { done, total });
        self.save();
    }
}

impl Watch for Tracker {
    fn planned(&mut self, droplets: &[String]) {
        self.file.planned(droplets.to_vec());
        self.save();
    }
}

pub fn cmd_op(action: OpCommands) -> anyhow::Result<()> {
    match action {
        OpCommands::Install { name } => run(&Request::Install(name)),
        OpCommands::Remove { name } => run(&Request::Remove(name)),
        OpCommands::Undo => run(&Request::Undo),
        OpCommands::Finish => finish(),
    }
}

/// One operation from its first line of the file to its last: 0 when it is
/// `ok` or `not_applicable`, an error (exit 1) for every other result.
fn run(request: &Request) -> anyhow::Result<()> {
    let mut tracker = Tracker::begin(OperationWriter::system(), request.verb(), request.name())?;
    let verdict = match Job::check(request) {
        Ok(job) => operate(&mut tracker, job),
        Err(error) => conclude(&mut tracker, Some(anyhow::Error::from(error)), false),
    };
    match verdict {
        Verdict::Ok | Verdict::NotApplicable => Ok(()),
        other => anyhow::bail!("the operation ended: {}", other.as_str()),
    }
}

/// The work of a checked job under the shutdown inhibitor and the run lock,
/// both held until this returns, after the file is closed.
fn operate(tracker: &mut Tracker, job: Job) -> Verdict {
    let _inhibitor = hold_inhibitor();
    let writer = Writer::system();
    let (lock, mut state) = match actions::take_lock(&writer) {
        Ok(taken) => taken,
        Err(error) => return conclude(tracker, Some(error), false),
    };
    tracker.step(Step::Planning);
    let outcome = match &job {
        Job::Install(name) => actions::install_locked(
            &writer,
            &lock,
            &mut state,
            Scope::WithRequirements(name),
            tracker,
        ),
        Job::Remove(name) => remove(&writer, &lock, &mut state, name, tracker),
        Job::Undo => undo(&writer, &lock, &mut state, tracker),
    };
    tracker.step(Step::Finishing);
    let mut failure = outcome.err();
    let partial = match State::load() {
        Ok(reloaded) => left_partial(&reloaded, &tracker.file.droplets),
        Err(error) => {
            eprintln!(
                "{} the state cannot be read after the run: {error}",
                "!".yellow()
            );
            failure.get_or_insert_with(|| anyhow::Error::from(error));
            false
        }
    };
    conclude(tracker, failure, partial)
}

/// Says the failure on stderr as the commands do, closes the file with the
/// result and returns it.
fn conclude(tracker: &mut Tracker, failure: Option<anyhow::Error>, partial: bool) -> Verdict {
    let verdict = classify(failure.as_ref(), partial);
    if let Some(error) = &failure {
        eprintln!("Error: {error:?}");
    }
    tracker.finish(verdict);
    verdict
}

/// The shutdown inhibitor of the run, or none: a lock that cannot be taken
/// is said on stderr and must not stop the change.
fn hold_inhibitor() -> Option<Inhibitor> {
    match Inhibitor::start(inhibit_reason(Path::new(LOCALE_CONF))) {
        Ok(held) => Some(held),
        Err(error) => {
            eprintln!("{} no shutdown inhibitor: {error}", "!".yellow());
            None
        }
    }
}

/// `disable` for one droplet, refused before anything is written when it is
/// not applied or when another droplet, applied or partial, requires it.
fn remove(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    name: &DropletName,
    tracker: &mut Tracker,
) -> anyhow::Result<()> {
    if !state.is_applied(name) {
        return Err(DropletError::RunRefused(format!("droplet '{name}' is not applied")).into());
    }
    let (local, warning) = RepoConfig::for_real_install();
    if let Some(warning) = warning {
        eprintln!("{} {}", "!".yellow(), warning);
    }
    let discovery = discover(&install_sources_for(local.as_ref()));
    print_issues(&discovery);
    let needed_by = required_by(&discovery, state, name);
    if !needed_by.is_empty() {
        return Err(DropletError::RunRefused(format!(
            "droplet '{name}' is required by {}",
            needed_by.join(", ")
        ))
        .into());
    }
    println!("{}", format!("Disabling droplet '{name}'...").bold());
    tracker.planned(&[name.to_string()]);
    actions::disable_locked(writer, lock, state, name)?;
    tracker.droplet_done(name, 1, 1);
    Ok(())
}

/// `undo`: the last install, planned as `undo` plans it.
fn undo(
    writer: &Writer,
    lock: &RunLock,
    state: &mut State,
    tracker: &mut Tracker,
) -> anyhow::Result<()> {
    let plan = undo_plan(state)?;
    actions::print_undo_plan(&plan);
    tracker.planned(
        &plan
            .droplets
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
    );
    actions::undo_locked(writer, lock, state, &plan, tracker)
}

/// The recorded droplets, applied or partial, whose droplet file requires
/// `name`, in the state's order. A droplet only the state knows has no file
/// to read its requirements from and names none.
fn required_by(discovery: &Discovery, state: &State, name: &DropletName) -> Vec<String> {
    state
        .applied_droplets
        .iter()
        .filter(|record| record.name != *name)
        .filter(|record| {
            discovery
                .droplets
                .iter()
                .any(|d| d.droplet.name == record.name && d.droplet.requires.contains(name))
        })
        .map(|record| record.name.to_string())
        .collect()
}

/// Whether a droplet of the run is recorded `partial` in `state`.
fn left_partial(state: &State, droplets: &[String]) -> bool {
    state.applied_droplets.iter().any(|record| {
        record.status == DropletStatus::Partial
            && droplets.iter().any(|name| name == record.name.as_str())
    })
}

/// The result of a run: `failure` is what the run returned, `partial`
/// whether a droplet of the run is left `partial` in the reloaded state.
///
/// No failure is `ok`, or `partial` when a droplet is left. "No kernel of the
/// series" (the exit code 20 of `install`) is `not_applicable`. A run that
/// stopped on a signal noted while pacman ran is `interrupted`, whatever it
/// left. A lock held by another run is `busy`; what the engine refused before
/// writing anything (an install it will not make, a removal that would break
/// another droplet, an undo it will not do, a name that is not one) is
/// `refused`. Anything else is `partial` when a droplet is left, else
/// `failed`.
fn classify(failure: Option<&anyhow::Error>, partial: bool) -> Verdict {
    let Some(error) = failure else {
        return if partial {
            Verdict::Partial
        } else {
            Verdict::Ok
        };
    };
    if special_exit_code(error).is_some() {
        return Verdict::NotApplicable;
    }
    if error.downcast_ref::<RunInterrupted>().is_some() {
        return Verdict::Interrupted;
    }
    match error.downcast_ref::<DropletError>() {
        Some(engine) if is_interruption(engine) => Verdict::Interrupted,
        Some(DropletError::LockBusy) => Verdict::Busy,
        Some(
            DropletError::InstallRefused(_)
            | DropletError::RunRefused(_)
            | DropletError::UndoRefused(_)
            | DropletError::NothingToUndo
            | DropletError::DropletNotFound(_)
            | DropletError::InvalidDropletName(_),
        ) => Verdict::Refused,
        _ if partial => Verdict::Partial,
        _ => Verdict::Failed,
    }
}

/// `op finish`, for `ExecStopPost`: closes a file that still says running,
/// as failed and interrupted. It never touches the journal, and it never
/// fails the unit: a file it cannot close is said and left as it is.
fn finish() -> anyhow::Result<()> {
    if let Err(error) = OperationWriter::system().close_if_running() {
        eprintln!(
            "{} the operation file is left as it is: {error}",
            "!".yellow()
        );
    }
    Ok(())
}

/// `resume`, for the boot unit: the lock, then the journal a cut left is
/// replayed, if there is one. One line says what was done. A failure is an
/// error, so that the unit shows as failed.
pub fn cmd_resume() -> anyhow::Result<()> {
    let writer = Writer::system();
    let (_lock, _state, report) = actions::resume_run(&writer)?;
    match report {
        Some(report) => println!("resumed an interrupted run: {}", report.summary()),
        None => println!("nothing to resume"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::sources::ReadOptions;
    use crate::cli::KernelSeriesNotCovered;
    use crate::test_dirs::scratch;
    use hyprnux_droplet_core::engine::operation::{RunState, OPERATION_FILE};
    use hyprnux_droplet_core::engine::state::AppliedDroplet;
    use std::os::unix::fs::MetadataExt;

    const NOTED: &str = "exit 1; signal 2 noted while it ran";

    fn error<E: Into<anyhow::Error>>(error: E) -> anyhow::Error {
        error.into()
    }

    fn droplet(name: &str) -> DropletName {
        DropletName::new(name.to_string()).unwrap()
    }

    fn record(name: &str, status: DropletStatus) -> AppliedDroplet {
        AppliedDroplet {
            name: droplet(name),
            version: 1,
            applied_at: chrono::Utc::now(),
            patches: Vec::new(),
            packages_added: Vec::new(),
            packages_listed: Vec::new(),
            repo: "system".to_string(),
            files: Vec::new(),
            dirs: Vec::new(),
            status,
            run: String::new(),
        }
    }

    // What the run returned and what the state says make the result: each
    // result the contract lists, from the failure that gives it.
    #[test]
    fn test_classify_gives_each_result_its_failure() {
        let pacman = |status: &str| DropletError::PacmanFailed {
            action: "-S",
            status: status.to_string(),
            outcome: "nothing is applied".to_string(),
        };
        let rolled = |cause: DropletError| DropletError::RolledBack {
            cause: Box::new(cause),
            outcome: "rolled back".to_string(),
            partial: true,
        };
        // No failure.
        assert_eq!(classify(None, false), Verdict::Ok);
        assert_eq!(classify(None, true), Verdict::Partial);
        // The kernel series: not applicable, the exit code 20 of install.
        let series = error(KernelSeriesNotCovered("no kernel".to_string()));
        assert_eq!(classify(Some(&series), false), Verdict::NotApplicable);
        // A lock held by another run.
        assert_eq!(
            classify(Some(&error(DropletError::LockBusy)), false),
            Verdict::Busy
        );
        // What the engine refused before it wrote anything.
        for refused in [
            DropletError::InstallRefused("x".to_string()),
            DropletError::RunRefused("x".to_string()),
            DropletError::UndoRefused("x".to_string()),
            DropletError::NothingToUndo,
            DropletError::DropletNotFound("x".to_string()),
            DropletError::InvalidDropletName("X".to_string()),
        ] {
            let shown = refused.to_string();
            assert_eq!(
                classify(Some(&error(refused)), false),
                Verdict::Refused,
                "{shown}"
            );
        }
        // A signal noted while pacman ran, however it surfaces.
        let marked = error(RunInterrupted("install ended".to_string()));
        assert_eq!(classify(Some(&marked), true), Verdict::Interrupted);
        for interrupted in [
            pacman(NOTED),
            rolled(pacman(NOTED)),
            DropletError::PackagesKept {
                droplet: "x".to_string(),
                cause: Box::new(pacman(NOTED)),
                kept: "p".to_string(),
            },
            DropletError::UndoIncomplete {
                reverted: 0,
                total: 1,
                left: format!("droplet 'x' is partial: pacman -R failed ({NOTED})"),
            },
        ] {
            let shown = interrupted.to_string();
            let wrapped = error(interrupted);
            assert_eq!(
                classify(Some(&wrapped), true),
                Verdict::Interrupted,
                "{shown}"
            );
            assert_eq!(
                classify(Some(&wrapped), false),
                Verdict::Interrupted,
                "{shown}"
            );
        }
        // Any other failure: partial when a droplet is left, else failed.
        let other = error(pacman("exit 1"));
        assert_eq!(classify(Some(&other), false), Verdict::Failed);
        assert_eq!(classify(Some(&other), true), Verdict::Partial);
        let text = anyhow::anyhow!("install ended with 0 applied, 1 failed, 0 not tried");
        assert_eq!(classify(Some(&text), false), Verdict::Failed);
        assert_eq!(classify(Some(&text), true), Verdict::Partial);
        let conflict = error(DropletError::Conflict {
            a: "a".to_string(),
            b: "b".to_string(),
        });
        assert_eq!(classify(Some(&conflict), false), Verdict::Failed);
    }

    // The exit code of `op` follows the result: an interrupted install does
    // not exit with the code of "not applicable".
    #[test]
    fn test_interrupted_run_keeps_exit_code_1() {
        let interrupted = RunInterrupted("x".to_string());
        assert_eq!(special_exit_code(&error(interrupted)), None);
    }

    // A droplet of the run recorded partial makes the run partial; one
    // outside the run, or applied whole, does not.
    #[test]
    fn test_left_partial_looks_at_the_droplets_of_the_run() {
        let mut state = State::new();
        state
            .applied_droplets
            .push(record("camera-ipu6", DropletStatus::Applied));
        state
            .applied_droplets
            .push(record("camera-hm1092-ir", DropletStatus::Partial));
        let run = |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };
        assert!(left_partial(
            &state,
            &run(&["camera-ipu6", "camera-hm1092-ir"])
        ));
        assert!(left_partial(&state, &run(&["camera-hm1092-ir"])));
        assert!(!left_partial(&state, &run(&["camera-ipu6"])));
        assert!(!left_partial(&state, &run(&["face-ipu6-hm1092"])));
        assert!(!left_partial(&state, &[]));
    }

    // The droplets that require one are the recorded ones, applied or
    // partial, found through the droplet files; a droplet that requires
    // nothing, or only another, is not in the answer.
    #[test]
    fn test_required_by_lists_recorded_requirers() {
        let read = ReadOptions {
            droplets_dir: Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../droplets")),
            sysroot: None,
        };
        let (discovery, _) = read.discover(false).unwrap();
        let mut state = State::new();
        for (name, status) in [
            ("camera-ipu6", DropletStatus::Applied),
            ("camera-hm1092-ir", DropletStatus::Applied),
            ("face-ipu6-hm1092", DropletStatus::Partial),
        ] {
            state.applied_droplets.push(record(name, status));
        }
        assert_eq!(
            required_by(&discovery, &state, &droplet("camera-ipu6")),
            ["camera-hm1092-ir"]
        );
        assert_eq!(
            required_by(&discovery, &state, &droplet("camera-hm1092-ir")),
            ["face-ipu6-hm1092"]
        );
        assert!(required_by(&discovery, &state, &droplet("face-ipu6-hm1092")).is_empty());
        // A requirer that is not recorded is not applied: it requires nothing.
        state
            .applied_droplets
            .retain(|r| r.name.as_str() != "camera-hm1092-ir");
        assert!(required_by(&discovery, &state, &droplet("camera-ipu6")).is_empty());
    }

    // A name that is not a droplet name is refused, and a name is cut to
    // what the file shows.
    #[test]
    fn test_names_are_checked_and_shown_cut() {
        for bad in ["", "Camera-IPU6", "a b", "-x", "../x"] {
            assert!(matches!(
                Job::check(&Request::Install(bad.to_string())),
                Err(DropletError::InvalidDropletName(_))
            ));
            assert!(matches!(
                Job::check(&Request::Remove(bad.to_string())),
                Err(DropletError::InvalidDropletName(_))
            ));
        }
        assert!(matches!(
            Job::check(&Request::Install("camera-ipu6".to_string())),
            Ok(Job::Install(_))
        ));
        assert!(matches!(Job::check(&Request::Undo), Ok(Job::Undo)));
        let long = "a".repeat(5000);
        let request = Request::Remove(long);
        assert_eq!(request.name().unwrap().len(), NAME_SHOWN_MAX);
        assert_eq!(request.verb(), Verb::Remove);
        assert_eq!(Request::Undo.name(), None);
        assert_eq!(Request::Undo.verb(), Verb::Undo);
        assert_eq!(
            Request::Install("x".to_string()).name().as_deref(),
            Some("x")
        );
    }

    // The file follows the run: queued at once, planned with its droplets,
    // each droplet counted, then closed with the result; the file always
    // holds the whole truth of that moment.
    #[test]
    fn test_tracker_writes_each_moment_of_the_run() {
        let dir = scratch("op-");
        let uid = std::fs::metadata(&*dir).unwrap().uid();
        let writer = OperationWriter::new(dir.join("run"), uid);
        let mut tracker = Tracker::begin(
            writer.clone(),
            Verb::Install,
            Some("camera-ipu6".to_string()),
        )
        .unwrap();
        let now = |writer: &OperationWriter| writer.read().unwrap().unwrap();

        let first = now(&writer);
        assert_eq!(first.state, RunState::Running);
        assert_eq!(first.step, Some(Step::Queued));
        assert_eq!(first.progress, None);
        assert!(first.droplets.is_empty());
        assert_eq!(first.name.as_deref(), Some("camera-ipu6"));
        assert_eq!(first.result, None);

        tracker.step(Step::Planning);
        assert_eq!(now(&writer).step, Some(Step::Planning));

        tracker.planned(&["camera-ipu6".to_string(), "camera-hm1092-ir".to_string()]);
        let planned = now(&writer);
        assert_eq!(planned.step, Some(Step::Applying));
        assert_eq!(planned.progress, Some(Tally { done: 0, total: 2 }));
        assert_eq!(planned.droplets, ["camera-ipu6", "camera-hm1092-ir"]);

        tracker.droplet_done(&droplet("camera-ipu6"), 1, 2);
        assert_eq!(now(&writer).progress, Some(Tally { done: 1, total: 2 }));

        tracker.step(Step::Finishing);
        tracker.finish(Verdict::Partial);
        let last = now(&writer);
        assert_eq!(last.state, RunState::Failed);
        assert_eq!(last.step, None);
        assert_eq!(last.result, Some(Verdict::Partial));
        assert!(last.finished_at.is_some());
        assert_eq!(last.id, first.id);
        assert_eq!(last.pid, std::process::id());
        assert_eq!(last.droplets, planned.droplets);
    }

    // A folder that is not clean means no file, one warning, and a run that
    // goes on: every later change is attempted and none stops it.
    #[test]
    fn test_tracker_goes_on_when_the_file_cannot_be_written() {
        let dir = scratch("op-");
        let uid = std::fs::metadata(&*dir).unwrap().uid();
        // The folder belongs to the test's user, not to the user asked for.
        let writer = OperationWriter::new(dir.to_path_buf(), uid + 1);
        let mut tracker = Tracker::begin(writer, Verb::Undo, None).unwrap();
        assert!(tracker.warned);
        tracker.step(Step::Planning);
        tracker.planned(&["a".to_string()]);
        tracker.droplet_done(&droplet("a"), 1, 1);
        tracker.finish(Verdict::Ok);
        assert_eq!(tracker.file.result, Some(Verdict::Ok));
        assert!(!dir.join(OPERATION_FILE).exists());
    }

    // A name that is not a droplet name still gets its file, closed refused:
    // what `op` does before it takes the lock or starts the inhibitor.
    #[test]
    fn test_bad_name_closes_the_file_refused() {
        let dir = scratch("op-");
        let uid = std::fs::metadata(&*dir).unwrap().uid();
        let writer = OperationWriter::new(dir.join("run"), uid);
        let request = Request::Install("../X y".to_string());
        let mut tracker = Tracker::begin(writer.clone(), request.verb(), request.name()).unwrap();
        let refusal = Job::check(&request).err().unwrap();
        let verdict = conclude(&mut tracker, Some(anyhow::Error::from(refusal)), false);
        assert_eq!(verdict, Verdict::Refused);
        let file = writer.read().unwrap().unwrap();
        assert_eq!(file.state, RunState::Failed);
        assert_eq!(file.result, Some(Verdict::Refused));
        assert_eq!(file.step, None);
        assert_eq!(file.name.as_deref(), Some("../X y"));
        assert!(file.droplets.is_empty());
    }
}

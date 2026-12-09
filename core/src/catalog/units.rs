//! The one place that starts the service manager's control program.
//!
//! The catalogue is taken in two steps that run in two units, so that the
//! network side never has more than a handful of rights: the fetch unit runs
//! as an unprivileged user, the admission unit as root without a network.
//! Everything that asks for a refresh now (the `catalog refresh` command and
//! `op sync`, which Settings runs for "Check now") starts those two units
//! here, one after the other, and waits for each:
//!
//! - the program is started by its fixed path, [`SYSTEMCTL`], with an
//!   environment cleared down to `PATH=/usr/bin` and `LC_ALL=C`, so that no
//!   variable of the caller reaches it;
//! - the argument list is fixed ([`argv`]): the verb `start` and the name of
//!   one of the two units, which is a constant of this file and never a value
//!   that came from outside. `start` blocks until the job is done, and both
//!   units are one-shot, so the end of the call is the end of the pass;
//! - nothing of what the program prints is kept: the result of a pass is
//!   read afterwards from the status the admission wrote, in the closed words
//!   of [`CatalogStatus`], and the text of a failed job is in the journal of
//!   the unit.
//!
//! The fetch ends with success whatever its word (a day without network is a
//! result, not a failure), and it starts the admission when it ends, with
//! `OnSuccess=` and `OnFailure=`. Starting the admission here as well is what
//! makes the refresh independent of that link: a start that finds the
//! admission already queued by the link waits for the same job; one that
//! comes after it ended runs the admission once more on the same folder,
//! which finds the same series and says `unchanged`.
//!
//! Nothing else in the crate starts this program (a test reads the sources
//! to check it), and the only way to change the program in a build that ships
//! is none: the constructor that takes another path exists in tests only.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use thiserror::Error;

use super::store::{CatalogStatus, Store, StoreError};

/// The only program of the service manager the crate starts.
pub const SYSTEMCTL: &str = "/usr/bin/systemctl";

/// The whole environment of the program.
const SYSTEMCTL_ENV: [(&str, &str); 2] = [("PATH", "/usr/bin"), ("LC_ALL", "C")];

/// One of the two units of the catalogue. The names are fixed here: no
/// other unit can be started through this file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// The unprivileged fetch.
    Fetch,
    /// The admission, as root and without a network.
    Admit,
}

impl Unit {
    /// The name of the unit, as the package installs it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Fetch => "hyprnux-droplet-catalog-fetch.service",
            Self::Admit => "hyprnux-droplet-catalog-admit.service",
        }
    }
}

/// The argument list that starts `unit` and waits for it. Asking for no
/// password keeps the program from waiting for an agent that is not there.
pub const fn argv(unit: Unit) -> [&'static str; 3] {
    ["--no-ask-password", "start", unit.name()]
}

/// How a start that the program answered ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Started {
    /// The job is done and the unit ended with success.
    Finished,
    /// The program ran and did not report success: the job failed, the unit
    /// ended with a failure, or the program was stopped by a signal. The
    /// reason is in the journal of the unit.
    Failed,
}

/// The program could not be run at all (it is missing, or the system refused
/// to start it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("the program that starts units could not be run for {unit}")]
pub struct NotStarted {
    /// The unit that was asked for.
    pub unit: &'static str,
}

/// The program of the service manager, by its path.
pub struct Systemctl {
    program: PathBuf,
}

impl Systemctl {
    /// The program of the running system.
    pub fn system() -> Self {
        Self {
            program: PathBuf::from(SYSTEMCTL),
        }
    }

    /// Tests only: a fake program.
    #[cfg(test)]
    pub(crate) fn with_program(program: &std::path::Path) -> Self {
        Self {
            program: program.to_path_buf(),
        }
    }

    /// Starts `unit` and waits until the job is done. The program has no
    /// input and its output is dropped.
    pub fn start(&self, unit: Unit) -> Result<Started, NotStarted> {
        let mut command = Command::new(&self.program);
        command
            .env_clear()
            .envs(SYSTEMCTL_ENV)
            .current_dir("/")
            .args(argv(unit))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let status = command
            .status()
            .map_err(|_| NotStarted { unit: unit.name() })?;
        Ok(if status.success() {
            Started::Finished
        } else {
            Started::Failed
        })
    }
}

/// What one refresh found when both units were done.
#[derive(Debug)]
pub struct Refreshed {
    /// The fetch unit ended with a failure. It does so only when it could not
    /// leave its result (its folder cannot be written) or could not run at
    /// all, so the folder the admission then read may be an older one.
    pub fetch_failed: bool,
    /// The admission unit ended with a failure: another admission was
    /// running, or the store could not be read or written.
    pub admit_failed: bool,
    /// What the last admission wrote: `None` when none ever ran, an error
    /// when the status cannot be read.
    pub status: Result<Option<CatalogStatus>, StoreError>,
}

/// Fetches, then admits, then reads what the admission said. The fetch's
/// own ending is not what tells how it went: its word is the admission's
/// business, which the status carries. Only a program that cannot be run
/// stops the refresh, since nothing was asked of the machine then.
pub fn refresh(systemctl: &Systemctl, store: &Store) -> Result<Refreshed, NotStarted> {
    let fetch = systemctl.start(Unit::Fetch)?;
    let admit = systemctl.start(Unit::Admit)?;
    Ok(Refreshed {
        fetch_failed: fetch == Started::Failed,
        admit_failed: admit == Started::Failed,
        status: read_status(store),
    })
}

/// `status.json` of the store, or `None` when the store is not there yet.
fn read_status(store: &Store) -> Result<Option<CatalogStatus>, StoreError> {
    match store.open()? {
        Some(root) => store.read_status(&root),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::signals::serial;
    use crate::test_dirs::scratch;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;
    use tempfile::TempDir;

    /// A fake program in its own folder. Each call appends its arguments
    /// and its whole environment to a log, then runs `body`. `$n` in the
    /// body is the number of calls so far, this one included.
    struct Fake {
        dir: TempDir,
    }

    impl Fake {
        fn new(body: &str) -> Self {
            let dir = scratch("catalog-units-");
            let script = format!(
                "#!/bin/sh\n\
                 n=$(( $(grep -c '^call' '{top}/log' 2>/dev/null) + 1 ))\n\
                 {{\n\
                 echo call\n\
                 for a in \"$@\"; do printf 'arg %s\\n' \"$a\"; done\n\
                 tr '\\0' '\\n' < /proc/$$/environ | \
                 while read -r l; do printf 'env %s\\n' \"$l\"; done\n\
                 }} >> '{top}/log'\n\
                 {body}\n",
                top = dir.path().display(),
            );
            let program = dir.path().join("systemctl");
            fs::write(&program, script).unwrap();
            fs::set_permissions(&program, Permissions::from_mode(0o755)).unwrap();
            Self { dir }
        }

        fn systemctl(&self) -> Systemctl {
            Systemctl::with_program(&self.dir.path().join("systemctl"))
        }

        /// The lines of the log with `key`, the key taken off.
        fn lines(&self, key: &str) -> Vec<String> {
            let log = fs::read_to_string(self.dir.path().join("log")).unwrap_or_default();
            log.lines()
                .filter_map(|line| line.strip_prefix(&format!("{key} ")))
                .map(str::to_string)
                .collect()
        }
    }

    /// A store at a folder of its own, owned by the test's user, with the
    /// text of `status.json` when there is one.
    fn store_with(status: Option<&str>) -> (TempDir, Store) {
        let dir = scratch("catalog-units-store-");
        let uid = fs::metadata(dir.path()).unwrap().uid();
        if let Some(text) = status {
            let path = dir.path().join("status.json");
            fs::write(&path, text).unwrap();
            fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        }
        let store = Store::new(dir.path().to_path_buf(), uid);
        (dir, store)
    }

    const ADMITTED: &str = "{\"schema\":1,\"last_check\":\"2026-12-09T10:00:00Z\",\
                            \"outcome\":\"admitted\",\"anchor\":\"hyprnux\",\"serial\":1790000100}\n";

    // The units are the two the package installs, and the argument list is
    // the verb and one of them: nothing else, in this order.
    #[test]
    fn test_the_units_and_the_argument_list_are_fixed() {
        assert_eq!(Unit::Fetch.name(), "hyprnux-droplet-catalog-fetch.service");
        assert_eq!(Unit::Admit.name(), "hyprnux-droplet-catalog-admit.service");
        assert_eq!(
            argv(Unit::Fetch),
            [
                "--no-ask-password",
                "start",
                "hyprnux-droplet-catalog-fetch.service"
            ]
        );
        assert_eq!(
            argv(Unit::Admit)[2],
            "hyprnux-droplet-catalog-admit.service"
        );
    }

    // The program gets exactly the fixed list and an environment of two
    // variables, and an exit code of 0 is the only success.
    #[test]
    fn test_start_runs_the_fixed_argv_in_a_cleared_environment() {
        let _serial = serial();
        let fake = Fake::new("exit 0");
        assert_eq!(fake.systemctl().start(Unit::Admit), Ok(Started::Finished));
        assert_eq!(
            fake.lines("arg"),
            [
                "--no-ask-password",
                "start",
                "hyprnux-droplet-catalog-admit.service"
            ]
        );
        let mut env = fake.lines("env");
        env.sort();
        assert_eq!(env, ["LC_ALL=C", "PATH=/usr/bin"]);
        let failing = Fake::new("exit 1");
        assert_eq!(failing.systemctl().start(Unit::Fetch), Ok(Started::Failed));
        let killed = Fake::new("kill -9 $$");
        assert_eq!(killed.systemctl().start(Unit::Fetch), Ok(Started::Failed));
    }

    // A program that is not there is its own failure, not a failed unit.
    #[test]
    fn test_a_missing_program_is_not_started() {
        let systemctl = Systemctl::with_program(Path::new("/nonexistent/systemctl"));
        assert_eq!(
            systemctl.start(Unit::Fetch),
            Err(NotStarted {
                unit: "hyprnux-droplet-catalog-fetch.service"
            })
        );
    }

    // A refresh starts the fetch, waits for it, then starts the admission,
    // then reads the status the admission wrote.
    #[test]
    fn test_refresh_starts_the_fetch_then_the_admission_and_reads_the_status() {
        let _serial = serial();
        let fake = Fake::new("exit 0");
        let (_dir, store) = store_with(Some(ADMITTED));
        let refreshed = refresh(&fake.systemctl(), &store).unwrap();
        assert!(!refreshed.fetch_failed);
        assert!(!refreshed.admit_failed);
        let status = refreshed.status.unwrap().unwrap();
        assert_eq!(status.outcome, crate::catalog::store::Outcome::Admitted);
        assert_eq!(status.serial, Some(1_790_000_100));
        let started: Vec<String> = fake
            .lines("arg")
            .into_iter()
            .filter(|arg| arg.ends_with(".service"))
            .collect();
        assert_eq!(
            started,
            [
                "hyprnux-droplet-catalog-fetch.service",
                "hyprnux-droplet-catalog-admit.service"
            ]
        );
    }

    // A fetch that ends with a failure does not stop the refresh: the
    // admission is started all the same, and the failure is reported. So is
    // a failed admission. With no store yet there is no status.
    #[test]
    fn test_refresh_goes_on_after_a_failed_unit_and_says_which_failed() {
        let _serial = serial();
        let first_fails = Fake::new("[ \"$n\" -ne 1 ]");
        let (_dir, store) = store_with(None);
        let refreshed = refresh(&first_fails.systemctl(), &store).unwrap();
        assert!(refreshed.fetch_failed);
        assert!(!refreshed.admit_failed);
        assert!(matches!(refreshed.status, Ok(None)));
        assert_eq!(first_fails.lines("arg").len(), 6);
        let second_fails = Fake::new("[ \"$n\" -ne 2 ]");
        let refreshed = refresh(&second_fails.systemctl(), &store).unwrap();
        assert!(!refreshed.fetch_failed);
        assert!(refreshed.admit_failed);
    }

    // With no program to run, nothing is asked: the refresh is an error and
    // the second unit is never tried.
    #[test]
    fn test_refresh_without_the_program_is_an_error() {
        let systemctl = Systemctl::with_program(Path::new("/nonexistent/systemctl"));
        let (_dir, store) = store_with(Some(ADMITTED));
        let error = refresh(&systemctl, &store).unwrap_err();
        assert_eq!(error.unit, "hyprnux-droplet-catalog-fetch.service");
    }

    // A status that is not one is an error of the read, never a guess.
    #[test]
    fn test_refresh_reports_a_status_that_cannot_be_read() {
        let _serial = serial();
        let fake = Fake::new("exit 0");
        let (_dir, store) = store_with(Some("not json\n"));
        let refreshed = refresh(&fake.systemctl(), &store).unwrap();
        assert!(refreshed.status.is_err());
    }

    // The program is started by its fixed path from one place; the
    // constructor that takes another path is for tests only; nothing here
    // reads the environment; and only the two units can be named.
    #[test]
    fn test_systemctl_by_fixed_path_only() {
        let source = include_str!("units.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        assert!(code.contains("pub const SYSTEMCTL: &str = \"/usr/bin/systemctl\";"));
        assert!(code.contains("program: PathBuf::from(SYSTEMCTL),"));
        assert_eq!(code.matches("Command::new(").count(), 1);
        assert!(code.contains("Command::new(&self.program)"));
        assert!(code.contains(".env_clear()"));
        assert!(code.contains("const SYSTEMCTL_ENV: [(&str, &str); 2] = "));
        assert!(!code.contains("env::var"));
        let test_only = code.find("pub(crate) fn with_program(").unwrap();
        assert!(code[..test_only].trim_end().ends_with("#[cfg(test)]"));
        assert_eq!(code.matches("with_program").count(), 1);
        assert_eq!(code.matches(".service\"").count(), 2);
    }
}

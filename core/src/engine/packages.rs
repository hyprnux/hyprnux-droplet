//! The system package manager.
//!
//! pacman is started by its fixed path [`PACMAN`] only, with fixed options
//! and `--` before the names, which are [`PackageName`]s (none starts with
//! `-`): [`INSTALL_ARGS`], [`REINSTALL_ARGS`] and [`REMOVE_ARGS`], never `-y`,
//! `-u`, `-s`, `-c`, `-dd` or `--overwrite`. Its environment is cleared, then
//! [`PACMAN_ENV`] only; its folder is `/`, its input `/dev/null`, its outputs
//! inherited; there is no time limit. The engine's own descriptors (lock,
//! journal, staging) are all close-on-exec, so pacman inherits none. Signals
//! sent to the engine meanwhile are noted, never ignored ([`signals`]).
//!
//! The one other start is a read-only query, [`PENDING_ARGS`], which asks
//! whether system updates are waiting ([`Pacman::pending`]). It has the same
//! path, environment, folder and input; its standard output is captured with
//! a bound ([`PENDING_MAX_BYTES`]) and its standard error is dropped. It reads
//! the sync databases already on disk, never the network, and changes nothing.
//! It is also the one start with a time limit ([`PENDING_LIMIT`]).
//!
//! Which packages an install added is read from the pacman local database
//! before and after it, never by asking pacman: only those are recorded as
//! added, and only those are ever removed, once the same database shows them
//! still installed. The path of a fake pacman reaches this file only through
//! the library, in tests.
//!
//! [`signals`]: crate::engine::signals

use std::collections::BTreeSet;
use std::io::Read;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::core::system::{self, SystemUpdates};
use crate::core::types::PackageName;
use crate::engine::journal::PackageStep;
use crate::engine::signals::Noting;
use crate::error::{package_list, DropletError};

/// The only package manager the engine starts.
pub const PACMAN: &str = "/usr/bin/pacman";
/// pacman's whole environment.
pub const PACMAN_ENV: [(&str, &str); 2] = [("PATH", "/usr/bin"), ("LC_ALL", "C")];
/// Options of an install, before the names.
pub const INSTALL_ARGS: [&str; 4] = ["-S", "--needed", "--noconfirm", "--"];
/// Options of a reinstall, before the names: no `--needed`, so that pacman
/// installs the package again and runs its hooks, DKMS build included.
pub const REINSTALL_ARGS: [&str; 3] = ["-S", "--noconfirm", "--"];
/// Options of a removal, before the names.
pub const REMOVE_ARGS: [&str; 3] = ["-R", "--noconfirm", "--"];
/// The one read-only query: the packages with a newer version in the sync
/// databases already on disk, one line each; exit 1 when there is none.
pub const PENDING_ARGS: [&str; 1] = ["-Qu"];
/// The most of the listing of [`PENDING_ARGS`] that is read, in bytes.
pub const PENDING_MAX_BYTES: u64 = 1024 * 1024;
/// The longest the listing of [`PENDING_ARGS`] may take, from the start of
/// pacman to its exit. The query runs under the run lock and in the first
/// boot, so a pacman that hangs must not hold them for ever.
pub const PENDING_LIMIT: Duration = Duration::from_secs(30);
/// How often a pacman that closed its output is checked for its exit.
const PENDING_POLL: Duration = Duration::from_millis(10);

/// The package manager of a root.
#[derive(Debug, Clone)]
pub struct Pacman {
    program: PathBuf,
    root: PathBuf,
}

impl Pacman {
    /// The system's: [`PACMAN`], its database under `/`.
    pub fn system() -> Self {
        Self {
            program: PathBuf::from(PACMAN),
            root: PathBuf::from("/"),
        }
    }

    /// Tests only: a fake program, and the root of its database.
    #[cfg(test)]
    pub(crate) fn with_program(program: &std::path::Path, root: &std::path::Path) -> Self {
        Self {
            program: program.to_path_buf(),
            root: root.to_path_buf(),
        }
    }

    /// Installs `names` with `--needed` and returns those it added: absent
    /// from the database before, present after. A database that cannot be
    /// read before refuses the step, pacman never started. Names already in
    /// the database never reach pacman: a package installed by `pacman -U`
    /// and absent from every repository would fail the whole call (« target
    /// not found »). With all of them installed, pacman is not started at
    /// all. If pacman fails,
    /// or a signal is noted while it runs, the packages it added are
    /// removed and the step fails; if that removal fails too, the error
    /// lists them ([`DropletError::PackagesLeft`]).
    pub fn install(&self, names: &[PackageName]) -> Result<Vec<PackageName>, DropletError> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let before = self.installed()?;
        let missing: Vec<PackageName> = names
            .iter()
            .filter(|name| !before.contains(name.as_str()))
            .cloned()
            .collect();
        if missing.is_empty() {
            return Ok(Vec::new());
        }
        let names = missing.as_slice();
        let noting = Noting::start()?;
        let failure = match self.run(&INSTALL_ARGS, names) {
            Ok(status) if status.success() && noting.noted().is_none() => None,
            Ok(status) => Some(describe(status, noting.noted())),
            Err(e) => Some(format!("{} not started: {e}", self.program.display())),
        };
        let after = self.installed();
        let Some(status) = failure else {
            // Added packages that cannot be proven are never recorded as
            // added: they stay listed, and no disable removes them.
            return Ok(after
                .map(|after| added(names, &before, &after))
                .unwrap_or_default());
        };
        let added = match &after {
            Ok(after) => added(names, &before, after),
            Err(_) => names
                .iter()
                .filter(|name| !before.contains(name.as_str()))
                .cloned()
                .collect(),
        };
        if added.is_empty() {
            return Err(DropletError::PacmanFailed {
                action: "-S",
                status,
                outcome: "nothing was added, nothing is applied".to_string(),
            });
        }
        let removal = match self.run(&REMOVE_ARGS, &added) {
            Ok(removed) if removed.success() => None,
            Ok(removed) => Some(format!("pacman -R {}", describe(removed, None))),
            Err(e) => Some(format!("{} not started: {e}", self.program.display())),
        };
        drop(noting);
        Err(match removal {
            None => DropletError::PacmanFailed {
                action: "-S",
                status,
                outcome: "added packages are removed, nothing is applied".to_string(),
            },
            Some(removal) => DropletError::PackagesLeft {
                status,
                removal,
                kept: added,
            },
        })
    }

    /// Installs `names` again, which are all installed already, so that
    /// their hooks run once more: a DKMS package then builds its modules
    /// for every kernel with headers. The point is the hooks, never a new
    /// package: a name that is not in the database refuses the whole step
    /// before pacman starts, and so does a database that cannot be read.
    /// Nothing was added, so nothing is rolled back when pacman fails; a
    /// signal noted while it runs makes the step fail the way
    /// [`Pacman::install`] does.
    pub fn reinstall(&self, names: &[PackageName]) -> Result<(), DropletError> {
        if names.is_empty() {
            return Ok(());
        }
        let installed = self.installed()?;
        let absent: Vec<PackageName> = names
            .iter()
            .filter(|name| !installed.contains(name.as_str()))
            .cloned()
            .collect();
        if !absent.is_empty() {
            return Err(DropletError::PacmanFailed {
                action: "-S",
                status: format!("{} not installed", package_list(&absent)),
                outcome: "pacman was not started: a reinstall never installs a new package"
                    .to_string(),
            });
        }
        let noting = Noting::start()?;
        let status = match self.run(&REINSTALL_ARGS, names) {
            Ok(status) if status.success() && noting.noted().is_none() => return Ok(()),
            Ok(status) => describe(status, noting.noted()),
            Err(e) => format!("{} not started: {e}", self.program.display()),
        };
        Err(DropletError::PacmanFailed {
            action: "-S",
            status,
            outcome: "nothing was added, so nothing is rolled back".to_string(),
        })
    }

    /// Removes `names`, which an install recorded as added, and returns
    /// those already absent from the database: they count as removed and
    /// never reach pacman, so a disable can be run again. A
    /// database that cannot be read refuses the step, pacman never started.
    /// A failure is never retried with other options. A signal noted while
    /// pacman runs makes the step fail the way [`Pacman::install`] does,
    /// even when pacman succeeded, so no later step starts.
    pub fn remove(&self, names: &[PackageName]) -> Result<Vec<PackageName>, DropletError> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let installed = self.installed()?;
        let (present, absent): (Vec<PackageName>, Vec<PackageName>) = names
            .iter()
            .cloned()
            .partition(|name| installed.contains(name.as_str()));
        if present.is_empty() {
            return Ok(absent);
        }
        let noting = Noting::start()?;
        let status = match self.run(&REMOVE_ARGS, &present) {
            Ok(status) if status.success() && noting.noted().is_none() => return Ok(absent),
            Ok(status) => describe(status, noting.noted()),
            Err(e) => format!("{} not started: {e}", self.program.display()),
        };
        Err(DropletError::PacmanFailed {
            action: "-R",
            status,
            outcome: "nothing is retried".to_string(),
        })
    }

    /// Asks pacman whether system updates are waiting, with the read-only
    /// listing [`PENDING_ARGS`]: no root, no network, nothing written. It
    /// starts the same way as every other pacman call, except that its
    /// standard output is captured and its standard error dropped. At most
    /// [`PENDING_MAX_BYTES`] are read; a longer listing is cut after its last
    /// whole line and pacman is stopped. A cut listing that holds a counted
    /// line is `Pending`, since one is enough; one that holds only held-back
    /// lines is `Unknown`, since the part not read may hold more. A pacman
    /// that cannot start, is killed, answers in a way that means nothing or
    /// does not finish within [`PENDING_LIMIT`] is `Unknown` too, never an
    /// error. The other starts of pacman have no time limit.
    pub fn pending(&self) -> SystemUpdates {
        self.pending_within(PENDING_LIMIT)
    }

    /// [`Pacman::pending`] with the time limit `limit`, so that a test need
    /// not wait for the real one.
    fn pending_within(&self, limit: Duration) -> SystemUpdates {
        let deadline = Instant::now() + limit;
        let mut command = self.command(&PENDING_ARGS, &[]);
        command.stdout(Stdio::piped()).stderr(Stdio::null());
        let Ok(mut child) = command.spawn() else {
            return SystemUpdates::Unknown;
        };
        let Some(out) = child.stdout.take() else {
            stop(&mut child);
            return SystemUpdates::Unknown;
        };
        // A read cannot be given a time limit, so another thread reads and
        // this one waits for it. Stopping pacman closes the pipe, which ends
        // a reader that is still blocked, so it is never waited for.
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut listing = Vec::new();
            let read = out.take(PENDING_MAX_BYTES + 1).read_to_end(&mut listing);
            let _ = sender.send(read.map(|_| listing));
        });
        let wait = deadline.saturating_duration_since(Instant::now());
        let Ok(Ok(mut listing)) = receiver.recv_timeout(wait) else {
            stop(&mut child);
            return SystemUpdates::Unknown;
        };
        if listing.len() as u64 > PENDING_MAX_BYTES {
            stop(&mut child);
            // A half line could hide an ignored marker at its end.
            let whole = listing
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |at| at + 1);
            listing.truncate(whole);
            let text = String::from_utf8_lossy(&listing);
            // Held-back lines in the part read say nothing about the rest:
            // only a counted line can still be said.
            return match SystemUpdates::from_query(Some(0), &text) {
                SystemUpdates::Pending => SystemUpdates::Pending,
                _ => SystemUpdates::Unknown,
            };
        }
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let text = String::from_utf8_lossy(&listing);
                    return SystemUpdates::from_query(status.code(), &text);
                }
                Ok(None) if Instant::now() < deadline => std::thread::sleep(PENDING_POLL),
                _ => {
                    stop(&mut child);
                    return SystemUpdates::Unknown;
                }
            }
        }
    }

    fn installed(&self) -> Result<BTreeSet<String>, DropletError> {
        system::installed_packages(&self.root).map_err(DropletError::PackageDbUnreadable)
    }

    /// pacman with `options` then `names`: cleared environment, folder `/`,
    /// input `/dev/null`, outputs inherited (the caller may change them).
    fn command(&self, options: &[&str], names: &[PackageName]) -> Command {
        let mut command = Command::new(&self.program);
        command
            .env_clear()
            .envs(PACMAN_ENV)
            .current_dir("/")
            .args(options)
            .args(names.iter().map(PackageName::as_str))
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        command
    }

    /// Runs pacman and waits for it, with no time limit.
    fn run(&self, options: &[&str], names: &[PackageName]) -> std::io::Result<ExitStatus> {
        self.command(options, names).status()
    }
}

impl PackageStep for Pacman {
    fn install(&self, names: &[PackageName]) -> Result<Vec<PackageName>, DropletError> {
        Pacman::install(self, names)
    }

    fn reinstall(&self, names: &[PackageName]) -> Result<(), DropletError> {
        Pacman::reinstall(self, names)
    }

    fn updates(&self) -> SystemUpdates {
        Pacman::pending(self)
    }
}

/// Stops a query that is not read to its end, and waits for it so that no
/// process is left behind. Both can only fail when it is gone already.
fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// The names asked for that were absent before and present after.
fn added(
    names: &[PackageName],
    before: &BTreeSet<String>,
    after: &BTreeSet<String>,
) -> Vec<PackageName> {
    names
        .iter()
        .filter(|name| !before.contains(name.as_str()) && after.contains(name.as_str()))
        .cloned()
        .collect()
}

/// How pacman ended, and the signal noted meanwhile, if any.
fn describe(status: ExitStatus, noted: Option<libc::c_int>) -> String {
    let ended = match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit {code}"),
        (None, Some(signal)) => format!("stopped by signal {signal}"),
        _ => status.to_string(),
    };
    match noted {
        Some(signal) => format!("{ended}; signal {signal} noted while it ran"),
        None => ended,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::droplet::DkmsBuilt;
    use crate::core::types::{DropletName, KernelVersion, ModuleName};
    use crate::engine::atomic_write::{OwnerPolicy, Writer};
    use crate::engine::disable::disable_droplet;
    use crate::engine::install::apply;
    use crate::engine::journal::{apply_droplet, Carried, DropletWrites, JOURNAL_FILE};
    use crate::engine::operation::is_interruption;
    use crate::engine::signals::serial;
    use crate::engine::state::{AppliedDroplet, DropletStatus, State};
    use crate::test_dirs::scratch;
    use std::ffi::CString;
    use std::fs::{self, File, OpenOptions, Permissions};
    use std::io::{self, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;
    use tempfile::TempDir;

    fn package(name: &str) -> PackageName {
        PackageName::new(name.to_string()).unwrap()
    }

    /// A fake pacman in its own folder, with a root holding its database
    /// and `/etc/hyprnux/droplets` (`0755`, the user's) for the engine.
    /// Each call logs its arguments, folder, input, environment and open
    /// descriptors, then adds (`-S`) or removes (`-R`) a database folder
    /// for each name, then exits with the code given for its mode. Like
    /// pacman, `-R` with a name not installed removes nothing and fails.
    struct Fake {
        dir: TempDir,
        uid: u32,
    }

    impl Fake {
        fn new(prefix: &str, s_exit: i32, r_exit: i32, s_hook: &str) -> Self {
            let dir = scratch(prefix);
            for part in [
                "root",
                "root/etc",
                "root/etc/hyprnux",
                "root/etc/hyprnux/droplets",
                "bin",
            ] {
                fs::create_dir(dir.path().join(part)).unwrap();
                fs::set_permissions(dir.path().join(part), Permissions::from_mode(0o755)).unwrap();
            }
            fs::create_dir_all(dir.path().join("root").join(system::PACMAN_LOCAL_DIR)).unwrap();
            let script = format!(
                "#!/bin/sh\n\
                 mode=$1\n\
                 top='{top}'\n\
                 root=\"$top/root\"\n\
                 db=\"$root/{local}\"\n\
                 log=\"$top/log\"\n\
                 if [ \"$mode\" = -Qu ]; then log=\"$top/query-log\"; fi\n\
                 {{\n\
                 printf 'call\\n'\n\
                 for a in \"$@\"; do printf 'arg %s\\n' \"$a\"; done\n\
                 printf 'cwd %s\\n' \"$(readlink /proc/$$/cwd)\"\n\
                 printf 'stdin %s\\n' \"$(readlink /proc/$$/fd/0)\"\n\
                 tr '\\0' '\\n' < /proc/$$/environ | while read -r l; do printf 'env %s\\n' \"$l\"; done\n\
                 for f in /proc/$$/fd/*; do printf 'fd %s\\n' \"$(readlink \"$f\")\"; done\n\
                 }} >> \"$log\"\n\
                 if [ \"$mode\" = -Qu ]; then\n\
                 [ ! -f \"$top/pending\" ] || cat \"$top/pending\"\n\
                 exit \"$(cat \"$top/pending-exit\" 2>/dev/null || echo 1)\"\n\
                 fi\n\
                 if [ \"$mode\" = -R ]; then\n\
                 for p in \"$@\"; do\n\
                 case $p in -*) ;; *)\n\
                 [ -d \"$db/$p-1.0-1\" ] || {{ printf 'error: target not found: %s\\n' \"$p\" >&2; exit 1; }} ;;\n\
                 esac\n\
                 done\n\
                 fi\n\
                 for p in \"$@\"; do\n\
                 case $p in -*) ;; *)\n\
                 case $mode in\n\
                 -S) mkdir -p \"$db/$p-1.0-1\" ;;\n\
                 -R) rmdir \"$db/$p-1.0-1\" ;;\n\
                 esac ;;\n\
                 esac\n\
                 done\n\
                 if [ \"$mode\" = -S ]; then\n\
                 {s_hook}\n\
                 exit {s_exit}\n\
                 fi\n\
                 exit {r_exit}\n",
                top = dir.path().display(),
                local = system::PACMAN_LOCAL_DIR,
            );
            let program = dir.path().join("bin/pacman");
            fs::write(&program, script).unwrap();
            fs::set_permissions(&program, Permissions::from_mode(0o755)).unwrap();
            let uid = fs::metadata(dir.path()).unwrap().uid();
            Self { dir, uid }
        }

        fn root(&self) -> PathBuf {
            self.dir.path().join("root")
        }

        fn pacman(&self) -> Pacman {
            Pacman::with_program(&self.dir.path().join("bin/pacman"), &self.root())
        }

        fn writer(&self) -> Writer {
            Writer::with_root(&self.root(), OwnerPolicy::with_uid(self.uid))
        }

        fn add_installed(&self, name: &str) {
            fs::create_dir(self.db().join(format!("{name}-1.0-1"))).unwrap();
        }

        fn db(&self) -> PathBuf {
            self.root().join(system::PACMAN_LOCAL_DIR)
        }

        fn installed(&self) -> BTreeSet<String> {
            system::installed_packages(&self.root()).unwrap()
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        /// Each install or removal call's lines with `key`, the key taken
        /// off. The listing of pending updates is never among them.
        fn calls(&self, key: &str) -> Vec<Vec<String>> {
            self.parsed("log", key)
        }

        /// Each listing of pending updates, the same way as [`Fake::calls`].
        fn queries(&self, key: &str) -> Vec<Vec<String>> {
            self.parsed("query-log", key)
        }

        /// What the listing of pending updates prints, and its exit code.
        fn set_pending(&self, listing: &str, exit: i32) {
            fs::write(self.path("pending"), listing).unwrap();
            fs::write(self.path("pending-exit"), exit.to_string()).unwrap();
        }

        fn parsed(&self, file: &str, key: &str) -> Vec<Vec<String>> {
            let log = fs::read_to_string(self.path(file)).unwrap_or_default();
            log.split("call\n")
                .skip(1)
                .map(|call| {
                    call.lines()
                        .filter_map(|l| l.strip_prefix(&format!("{key} ")))
                        .map(str::to_string)
                        .collect()
                })
                .collect()
        }
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    // A package installed before is not recorded as added, and the
    // removal of the added ones never names it; `--needed` is passed.
    // It is not asked of pacman either.
    #[test]
    fn test_present_package_not_added_not_removed() {
        let _serial = serial();
        let fake = Fake::new("pacman-had-", 0, 0, "");
        fake.add_installed("t-present");
        let asked = [package("t-present"), package("t-new")];
        let added = fake.pacman().install(&asked).unwrap();
        assert_eq!(added, vec![package("t-new")]);
        fake.pacman().remove(&added).unwrap();

        let calls = fake.calls("arg");
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(
            calls[0],
            args(&["-S", "--needed", "--noconfirm", "--", "t-new"])
        );
        assert_eq!(calls[1], args(&["-R", "--noconfirm", "--", "t-new"]));
        let installed = fake.installed();
        assert!(installed.contains("t-present"), "{installed:?}");
        assert!(!installed.contains("t-new"), "{installed:?}");
    }

    // `--` comes before the names, a name starting with `-`
    // cannot be built, and no call, a reinstall included, carries a
    // forbidden option.
    #[test]
    fn test_fixed_options_then_names() {
        let _serial = serial();
        assert!(PackageName::new("-dd".to_string()).is_err());
        assert!(PackageName::new("--overwrite=*".to_string()).is_err());
        let fake = Fake::new("pacman-opt-", 0, 0, "");
        fake.pacman()
            .install(&[package("n1"), package("n2")])
            .unwrap();
        fake.pacman().remove(&[package("n1")]).unwrap();
        fake.pacman().reinstall(&[package("n2")]).unwrap();
        let calls = fake.calls("arg");
        assert_eq!(calls[1], args(&["-R", "--noconfirm", "--", "n1"]));
        assert_eq!(calls[2], args(&["-S", "--noconfirm", "--", "n2"]));
        for call in &calls {
            let dashes = call.iter().position(|a| a == "--").unwrap();
            assert!(
                call[dashes + 1..].iter().all(|a| !a.starts_with('-')),
                "{call:?}"
            );
            for option in &call[..dashes] {
                for forbidden in ["-y", "-u", "-s", "-c", "-dd", "--overwrite", "-Sy", "-Syu"] {
                    assert_ne!(option, forbidden, "{call:?}");
                }
            }
        }
    }

    // pacman's environment is PATH and LC_ALL only, its folder `/`,
    // its input /dev/null, whatever the engine's own environment holds.
    #[test]
    fn test_cleared_environment_root_folder_null_input() {
        let _serial = serial();
        let fake = Fake::new("pacman-env-", 0, 0, "");
        fake.pacman().install(&[package("n1")]).unwrap();
        fake.pacman().remove(&[package("n1")]).unwrap();
        for (call, env) in fake.calls("env").into_iter().enumerate() {
            let mut env = env;
            env.sort();
            assert_eq!(env, args(&["LC_ALL=C", "PATH=/usr/bin"]), "call {call}");
        }
        assert!(fake.calls("cwd").iter().all(|c| c == &args(&["/"])));
        assert!(fake
            .calls("stdin")
            .iter()
            .all(|c| c == &args(&["/dev/null"])));
    }

    // A failed install removes what it added, keeps what was there before,
    // and says so.
    #[test]
    fn test_failed_install_removes_only_what_it_added() {
        let _serial = serial();
        let fake = Fake::new("pacman-fail-", 1, 0, "");
        fake.add_installed("t-present");
        let error = fake
            .pacman()
            .install(&[package("t-present"), package("t-new")])
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "pacman -S failed (exit 1): added packages are removed, nothing is applied"
        );
        assert_eq!(
            fake.calls("arg")[1],
            args(&["-R", "--noconfirm", "--", "t-new"])
        );
        let installed = fake.installed();
        assert!(installed.contains("t-present") && !installed.contains("t-new"));
    }

    // A failed install whose removal fails too names the packages left.
    #[test]
    fn test_failed_install_and_removal_lists_the_packages_left() {
        let _serial = serial();
        let fake = Fake::new("pacman-left-", 1, 1, "");
        match fake.pacman().install(&[package("t-new")]).unwrap_err() {
            DropletError::PackagesLeft {
                status,
                removal,
                kept,
            } => {
                assert_eq!(status, "exit 1");
                assert_eq!(removal, "pacman -R exit 1");
                assert_eq!(kept, vec![package("t-new")]);
            }
            other => panic!("expected PackagesLeft, got {other}"),
        }
    }

    // A database that cannot be read refuses the step; pacman is
    // never started.
    #[test]
    fn test_unreadable_database_refused_pacman_never_started() {
        let _serial = serial();
        let fake = Fake::new("pacman-nodb-", 0, 0, "");
        fs::remove_dir(fake.db()).unwrap();
        let error = fake.pacman().install(&[package("t-new")]).unwrap_err();
        assert!(
            matches!(error, DropletError::PackageDbUnreadable(_)),
            "{error}"
        );
        assert!(fake.calls("arg").is_empty());
        assert!(fake.pacman().install(&[]).unwrap().is_empty());
    }

    // A failed removal says how pacman ended and is never retried.
    #[test]
    fn test_failed_removal_not_retried() {
        let _serial = serial();
        let fake = Fake::new("pacman-rfail-", 0, 2, "");
        fake.add_installed("t-new");
        let error = fake.pacman().remove(&[package("t-new")]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "pacman -R failed (exit 2): nothing is retried"
        );
        assert_eq!(fake.calls("arg").len(), 1);
    }

    fn writes(packages: &[&str]) -> DropletWrites {
        DropletWrites {
            name: DropletName::new("t".to_string()).unwrap(),
            version: 1,
            repo: "official".to_string(),
            source_sha256: None,
            patches: Vec::new(),
            files: Vec::new(),
            packages: packages.iter().map(|p| package(p)).collect(),
            dkms_built: None,
            carried: Carried::default(),
            requires: Vec::new(),
        }
    }

    /// A bootable kernel under the fake's root, `dep` as its modules.dep.
    fn boot_kernel(fake: &Fake, release: &str, dep: &str) {
        let dir = fake.root().join(system::MODULES_DIR).join(release);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(system::KERNEL_IMAGE), "").unwrap();
        fs::write(dir.join("modules.dep"), dep).unwrap();
        fs::write(dir.join("modules.builtin"), "").unwrap();
    }

    /// `writes(packages)` with the check of camera-hm1092-ir.
    fn writes_built(packages: &[&str]) -> DropletWrites {
        DropletWrites {
            dkms_built: Some(DkmsBuilt {
                series: KernelVersion::new("7.3".to_string()).unwrap(),
                modules: vec![ModuleName::new("hm1092".to_string()).unwrap()],
                skip_when_uncovered: Vec::new(),
            }),
            ..writes(packages)
        }
    }

    /// The fake's DKMS hook: -S adds hm1092 to the 7.3.6 kernel's index.
    const BUILDS_HM1092: &str =
        "printf 'updates/dkms/hm1092.ko.zst:\\n' >> \"$root/usr/lib/modules/7.3.6-arch1-2/modules.dep\"";

    // Cases 1 and 2: the DKMS hook built the module for the
    // bootable 7.3 kernel (the running one is never asked): applied.
    #[test]
    fn test_module_built_droplet_applied() {
        let _serial = serial();
        let fake = Fake::new("pacman-module-bui-", 0, 0, BUILDS_HM1092);
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let applied = apply_droplet(
            &w,
            &lock,
            &mut state,
            &writes_built(&["t-new"]),
            &fake.pacman(),
        )
        .unwrap();
        assert_eq!(applied.status, DropletStatus::Applied);
        assert_eq!(applied.packages_added, vec![package("t-new")]);
        assert_eq!(fake.calls("arg").len(), 1);
        drop(lock);
    }

    // Case 3: nothing built (no headers, or another series): the
    // package it added is removed, the droplet is not recorded, the
    // journal is gone, and the message names the module, the kernel, the
    // series and what to do.
    #[test]
    fn test_module_not_built_rolls_the_packages_back() {
        let _serial = serial();
        let fake = Fake::new("pacman-module-not-", 0, 0, "");
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let error = apply_droplet(
            &w,
            &lock,
            &mut state,
            &writes_built(&["t-new"]),
            &fake.pacman(),
        )
        .unwrap_err()
        .to_string();
        for part in [
            "DKMS did not build hm1092 for kernel series 7.3: kernel 7.3.6-arch1-2: hm1092 not built",
            "builds for 7.3.x kernels only",
            "linux-headers for linux",
            "the packages it added are removed (t-new)",
            "droplet 't' is not applied",
        ] {
            assert!(error.contains(part), "{error}");
        }
        assert_eq!(
            fake.calls("arg")[1],
            args(&["-R", "--noconfirm", "--", "t-new"])
        );
        assert!(!fake.installed().contains("t-new"));
        assert!(!fake
            .root()
            .join(JOURNAL_FILE.trim_start_matches('/'))
            .exists());
        let saved = State::load_under(&fake.root(), &[fake.uid]).unwrap();
        assert!(saved.applied_droplets.is_empty());
        drop(lock);
    }

    // No bootable kernel of the series (another series only, or
    // none): the droplet fails before pacman starts, nothing is installed
    // or removed, no journal, not recorded, and the error is the one the
    // CLI exits 20 on.
    #[test]
    fn test_no_kernel_of_the_series_fails_before_pacman() {
        for (kernels, bootable) in [
            (&["7.4.1-arch1-1"][..], "7.4.1-arch1-1"),
            (
                &["6.18.9-1-lts", "7.4.1-arch1-1"][..],
                "7.4.1-arch1-1, 6.18.9-1-lts",
            ),
            (&[][..], "none"),
        ] {
            let _serial = serial();
            let fake = Fake::new("pacman-no-kernel-", 0, 0, BUILDS_HM1092);
            for release in kernels {
                boot_kernel(&fake, release, "");
            }
            let w = fake.writer();
            let lock = w.lock().unwrap();
            let mut state = State::new();
            let error = apply_droplet(
                &w,
                &lock,
                &mut state,
                &writes_built(&["t-new"]),
                &fake.pacman(),
            )
            .unwrap_err();
            assert!(error.is_kernel_series_not_covered(), "{error}");
            let text = error.to_string();
            let expected = format!("no bootable kernel is of series 7.3 (bootable: {bootable})");
            for part in [
                expected.as_str(),
                "no kernel of series 7.3 for hm1092",
                "Nothing was installed or removed; droplet 't' is not applied",
            ] {
                assert!(text.contains(part), "{text}");
            }
            assert!(fake.calls("arg").is_empty());
            assert!(!fake.installed().contains("t-new"));
            assert!(!fake
                .root()
                .join(JOURNAL_FILE.trim_start_matches('/'))
                .exists());
            let saved = State::load_under(&fake.root(), &[fake.uid]).unwrap();
            assert!(saved.applied_droplets.is_empty());
            drop(lock);
        }
    }

    // A kernel of another series next to a covered one does not
    // fail the droplet; headers missing on the covered kernel is not the
    // exit-20 case (it is rolled back and tried again later).
    #[test]
    fn test_headers_missing_is_not_series_not_covered() {
        let _serial = serial();
        let fake = Fake::new("pacman-headers-mi-", 0, 0, BUILDS_HM1092);
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        boot_kernel(&fake, "7.4.1-arch1-1", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        apply_droplet(
            &w,
            &lock,
            &mut state,
            &writes_built(&["t-new"]),
            &fake.pacman(),
        )
        .unwrap();
        drop(lock);

        let fake = Fake::new("pacman-headers-mi-", 0, 0, "");
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        boot_kernel(&fake, "7.4.1-arch1-1", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let error = apply_droplet(
            &w,
            &lock,
            &mut state,
            &writes_built(&["t-new"]),
            &fake.pacman(),
        )
        .unwrap_err();
        assert!(!error.is_kernel_series_not_covered(), "{error}");
        assert!(matches!(
            &error,
            DropletError::RolledBack { cause, .. }
                if matches!(**cause, DropletError::ModuleNotBuilt { .. })
        ));
        assert_eq!(fake.calls("arg").len(), 2);
        drop(lock);
    }

    /// `writes_built` with a second package the droplet can do without when
    /// no kernel is of the series.
    fn writes_skippable() -> DropletWrites {
        let mut w = writes_built(&["t-dkms", "t-stack"]);
        w.dkms_built.as_mut().unwrap().skip_when_uncovered = vec![package("t-dkms")];
        w
    }

    // A droplet that can do without its DKMS package is applied
    // without it when no bootable kernel is of the series (the note says
    // so), with it when a 7.3 kernel is there, and a missing build on that
    // 7.3 kernel is still a failure (not exit 20).
    #[test]
    fn test_skippable_package_left_out_off_series() {
        let command = crate::engine::atomic_write::random_name("").unwrap();
        let _serial = serial();
        let fake = Fake::new("pacman-skippable-", 0, 0, "");
        boot_kernel(&fake, "7.4.1-arch1-1", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let outcome = apply(
            &w,
            &lock,
            &mut state,
            &[writes_skippable()],
            &fake.pacman(),
            &command,
        );
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(outcome.applied[0].packages_added, vec![package("t-stack")]);
        assert!(fake.installed().contains("t-stack"));
        assert!(!fake.installed().contains("t-dkms"));
        assert_eq!(outcome.notes.len(), 1, "{:?}", outcome.notes);
        for part in [
            "droplet t: no bootable kernel is of series 7.3 (bootable: 7.4.1-arch1-1)",
            "so t-dkms is left out and the droplet is applied without it",
        ] {
            assert!(outcome.notes[0].contains(part), "{:?}", outcome.notes);
        }
        drop(lock);

        let fake = Fake::new("pacman-skippable-", 0, 0, BUILDS_HM1092);
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        boot_kernel(&fake, "7.4.1-arch1-1", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let outcome = apply(
            &w,
            &lock,
            &mut state,
            &[writes_skippable()],
            &fake.pacman(),
            &command,
        );
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert!(outcome.notes.is_empty());
        assert!(fake.installed().contains("t-dkms"));
        drop(lock);

        let fake = Fake::new("pacman-skippable-", 0, 0, "");
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let outcome = apply(
            &w,
            &lock,
            &mut state,
            &[writes_skippable()],
            &fake.pacman(),
            &command,
        );
        let (_, error) = outcome.failed.first().unwrap();
        assert!(!error.is_kernel_series_not_covered(), "{error}");
        assert!(outcome.notes.is_empty());
        assert!(!fake.installed().contains("t-dkms"));
        drop(lock);
    }

    // The removal fails too: the package stays recorded as added
    // and the droplet is partial, so disable removes it later.
    #[test]
    fn test_removal_fails_droplet_partial() {
        let _serial = serial();
        let fake = Fake::new("pacman-removal-fa-", 0, 1, "");
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let error = apply_droplet(
            &w,
            &lock,
            &mut state,
            &writes_built(&["t-new"]),
            &fake.pacman(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("removing the packages it added failed"),
            "{error}"
        );
        let saved = State::load_under(&fake.root(), &[fake.uid]).unwrap();
        let kept = saved.get_droplet(&droplet_t()).unwrap();
        assert_eq!(kept.status, DropletStatus::Partial);
        assert_eq!(kept.packages_added, vec![package("t-new")]);
        drop(lock);
    }

    /// The fake's pacman run takes the 7.3.6 kernel away: once it is done,
    /// no bootable kernel is of series 7.3.
    const TAKES_THE_KERNEL_AWAY: &str = "rm -rf \"$root/usr/lib/modules/7.3.6-arch1-2\"";

    // The packages are added, no kernel of the series is left by
    // the time of the check, and their removal fails. The droplet stays
    // recorded partial with them, so the error is not "series not covered"
    // (exit 20, which first boot reads as "do not retry") but one a new run
    // may settle (exit 1).
    #[test]
    fn test_partial_after_a_failed_removal_is_not_series_not_covered() {
        let _serial = serial();
        let fake = Fake::new("pacman-partial-af-", 0, 1, TAKES_THE_KERNEL_AWAY);
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let error = apply_droplet(
            &w,
            &lock,
            &mut state,
            &writes_built(&["t-new"]),
            &fake.pacman(),
        )
        .unwrap_err();
        assert!(
            matches!(
                &error,
                DropletError::RolledBack { cause, partial: true, .. }
                    if matches!(**cause, DropletError::KernelSeriesNotCovered { .. })
            ),
            "{error}"
        );
        assert!(!error.is_kernel_series_not_covered(), "{error}");
        let text = error.to_string();
        assert!(
            text.contains("removing the packages it added failed"),
            "{text}"
        );
        let saved = State::load_under(&fake.root(), &[fake.uid]).unwrap();
        let kept = saved.get_droplet(&droplet_t()).unwrap();
        assert_eq!(kept.status, DropletStatus::Partial);
        assert_eq!(kept.packages_added, vec![package("t-new")]);
        drop(lock);
    }

    // The other side: the removal works, nothing is kept and the
    // droplet is not recorded, so "series not covered" (exit 20) stands.
    #[test]
    fn test_clean_rollback_stays_series_not_covered() {
        let _serial = serial();
        let fake = Fake::new("pacman-clean-roll-", 0, 0, TAKES_THE_KERNEL_AWAY);
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let error = apply_droplet(
            &w,
            &lock,
            &mut state,
            &writes_built(&["t-new"]),
            &fake.pacman(),
        )
        .unwrap_err();
        assert!(
            matches!(
                &error,
                DropletError::RolledBack { cause, partial: false, .. }
                    if matches!(**cause, DropletError::KernelSeriesNotCovered { .. })
            ),
            "{error}"
        );
        assert!(error.is_kernel_series_not_covered(), "{error}");
        assert!(!fake.installed().contains("t-new"));
        let saved = State::load_under(&fake.root(), &[fake.uid]).unwrap();
        assert!(saved.applied_droplets.is_empty());
        drop(lock);
    }

    // The package was there before, is not named `*-dkms` and nothing is
    // built: pacman is asked nothing, since it is there and no reinstall
    // rebuilds a module for it. Nothing is removed, the droplet is not
    // recorded.
    #[test]
    fn test_present_package_that_is_not_dkms_is_not_reinstalled() {
        let _serial = serial();
        let fake = Fake::new("pacman-present-pa-", 0, 0, "");
        fake.add_installed("t-new");
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let error = apply_droplet(
            &w,
            &lock,
            &mut state,
            &writes_built(&["t-new"]),
            &fake.pacman(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("it added no package"), "{error}");
        assert!(fake.calls("arg").is_empty());
        assert!(fake.installed().contains("t-new"));
        let saved = State::load_under(&fake.root(), &[fake.uid]).unwrap();
        assert!(saved.applied_droplets.is_empty());
        drop(lock);
    }

    /// The fake's DKMS hook that builds hm1092 only for a reinstall: pacman
    /// asked for `--needed` is an install, and its hook is not what the
    /// check waits for here.
    const BUILDS_ON_REINSTALL: &str = concat!(
        "case \" $* \" in *\" --needed \"*) ;; *) ",
        "printf 'updates/dkms/hm1092.ko.zst:\\n' >> ",
        "\"$root/usr/lib/modules/7.3.6-arch1-2/modules.dep\" ;; esac"
    );

    // The DKMS package is installed already and the module is not built
    // for the kernel: the apply installs it again without `--needed`, its
    // hook builds the module, the check passes and the droplet is applied
    // with nothing recorded as added.
    #[test]
    fn test_installed_dkms_package_is_reinstalled_then_applied() {
        let _serial = serial();
        let fake = Fake::new("pacman-reinstall-", 0, 0, BUILDS_ON_REINSTALL);
        fake.add_installed("t-dkms");
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let applied = apply_droplet(
            &w,
            &lock,
            &mut state,
            &writes_built(&["t-dkms"]),
            &fake.pacman(),
        )
        .unwrap();
        assert_eq!(applied.status, DropletStatus::Applied);
        assert!(applied.packages_added.is_empty());
        assert_eq!(
            fake.calls("arg"),
            [args(&["-S", "--noconfirm", "--", "t-dkms"])]
        );
        assert!(fake.installed().contains("t-dkms"));
        drop(lock);
    }

    // Only the DKMS packages are installed again: a package that is not
    // named `*-dkms` stays as it is while one is.
    #[test]
    fn test_only_the_dkms_packages_are_reinstalled() {
        let _serial = serial();
        let fake = Fake::new("pacman-only-dkms-", 0, 0, BUILDS_ON_REINSTALL);
        fake.add_installed("t-dkms");
        fake.add_installed("t-stack");
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        apply_droplet(
            &w,
            &lock,
            &mut state,
            &writes_built(&["t-stack", "t-dkms"]),
            &fake.pacman(),
        )
        .unwrap();
        assert_eq!(
            fake.calls("arg"),
            [args(&["-S", "--noconfirm", "--", "t-dkms"])]
        );
        drop(lock);
    }

    // The first install adds the DKMS package: pacman's hook has just run
    // for every kernel, so it is not installed again. The module is not
    // built, the package it added is removed and the droplet is refused.
    #[test]
    fn test_a_dkms_package_just_added_is_not_reinstalled() {
        let _serial = serial();
        let fake = Fake::new("pacman-just-added-", 0, 0, BUILDS_ON_REINSTALL);
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let error = apply_droplet(
            &w,
            &lock,
            &mut state,
            &writes_built(&["t-dkms"]),
            &fake.pacman(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("hm1092 not built"), "{error}");
        assert_eq!(
            fake.calls("arg"),
            [
                args(&["-S", "--needed", "--noconfirm", "--", "t-dkms"]),
                args(&["-R", "--noconfirm", "--", "t-dkms"])
            ]
        );
        assert!(!fake.installed().contains("t-dkms"));
        drop(lock);
    }

    /// The state of a machine that records droplet `t` applied whole with
    /// its DKMS package `t-dkms`, which it added.
    fn recorded_with_dkms() -> State {
        let mut state = State::new();
        state.add_droplet(AppliedDroplet {
            name: droplet_t(),
            version: 1,
            applied_at: chrono::Utc::now(),
            patches: Vec::new(),
            packages_added: vec![package("t-dkms")],
            packages_listed: Vec::new(),
            repo: "official".to_string(),
            source_sha256: None,
            files: Vec::new(),
            dirs: Vec::new(),
            status: DropletStatus::Applied,
            run: String::new(),
        });
        state
    }

    /// What a repair by reinstall leaves of the record of `t`: it is the
    /// one it was (applied whole, `t-dkms` added), nothing is written to
    /// the root and no journal is there.
    fn assert_record_untouched(fake: &Fake, state: &State) {
        let kept = state.get_droplet(&droplet_t()).unwrap();
        assert_eq!(kept.status, DropletStatus::Applied);
        assert_eq!(kept.version, 1);
        assert_eq!(kept.packages_added, vec![package("t-dkms")]);
        let saved = State::load_under(&fake.root(), &[fake.uid]).unwrap();
        assert!(saved.applied_droplets.is_empty());
        assert!(!fake
            .root()
            .join(JOURNAL_FILE.trim_start_matches('/'))
            .exists());
    }

    // A repair of an applied droplet whose module is not built for the
    // kernel: its DKMS package is installed again, nothing else, and the
    // droplet stays applied as it was: nothing is written.
    #[test]
    fn test_repair_reinstalls_the_carried_dkms_package() {
        let _serial = serial();
        let fake = Fake::new("pacman-repair-", 0, 0, BUILDS_ON_REINSTALL);
        fake.add_installed("t-dkms");
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = recorded_with_dkms();
        let command = "a".repeat(32);
        let outcome = apply(
            &w,
            &lock,
            &mut state,
            &[writes_built(&["t-dkms"])],
            &fake.pacman(),
            &command,
        );
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(outcome.applied.len(), 1);
        assert_eq!(
            fake.calls("arg"),
            [args(&["-S", "--noconfirm", "--", "t-dkms"])]
        );
        assert_record_untouched(&fake, &state);
        drop(lock);
    }

    // The same repair when the reinstall does not build the module: the
    // record stays applied whole (the module still works on the kernels that
    // have it), the package stays installed, and the error says the module
    // is not built and that nothing was touched.
    #[test]
    fn test_repair_that_builds_nothing_leaves_the_record_applied() {
        let _serial = serial();
        let fake = Fake::new("pacman-repair-par-", 0, 0, "");
        fake.add_installed("t-dkms");
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = recorded_with_dkms();
        let command = "a".repeat(32);
        let outcome = apply(
            &w,
            &lock,
            &mut state,
            &[writes_built(&["t-dkms"])],
            &fake.pacman(),
            &command,
        );
        let (name, error) = outcome.failed.first().unwrap();
        assert_eq!(name, &droplet_t());
        let text = error.to_string();
        assert!(text.contains("hm1092 not built"), "{text}");
        assert!(text.contains("stays applied at version 1"), "{text}");
        assert_eq!(
            fake.calls("arg"),
            [args(&["-S", "--noconfirm", "--", "t-dkms"])]
        );
        assert!(fake.installed().contains("t-dkms"));
        assert_record_untouched(&fake, &state);
        drop(lock);
    }

    // A repair of a droplet that lists other packages installs again the
    // `-dkms` one only.
    #[test]
    fn test_repair_with_other_packages_reinstalls_only_the_dkms_one() {
        let _serial = serial();
        let fake = Fake::new("pacman-repair-oth-", 0, 0, BUILDS_ON_REINSTALL);
        fake.add_installed("t-dkms");
        fake.add_installed("t-stack");
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = recorded_with_dkms();
        let command = "a".repeat(32);
        let outcome = apply(
            &w,
            &lock,
            &mut state,
            &[writes_built(&["t-stack", "t-dkms"])],
            &fake.pacman(),
            &command,
        );
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(
            fake.calls("arg"),
            [args(&["-S", "--noconfirm", "--", "t-dkms"])]
        );
        assert_record_untouched(&fake, &state);
        drop(lock);
    }

    // A pacman that fails leaves the record applied; the error names the
    // package and how pacman ended.
    #[test]
    fn test_repair_failed_pacman_leaves_the_record_applied() {
        let _serial = serial();
        let fake = Fake::new("pacman-repair-fai-", 1, 0, "");
        fake.add_installed("t-dkms");
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = recorded_with_dkms();
        let command = "a".repeat(32);
        let outcome = apply(
            &w,
            &lock,
            &mut state,
            &[writes_built(&["t-dkms"])],
            &fake.pacman(),
            &command,
        );
        assert!(outcome.applied.is_empty());
        let (name, error) = outcome.failed.first().unwrap();
        assert_eq!(name, &droplet_t());
        let text = error.to_string();
        assert!(text.contains("installing t-dkms again failed"), "{text}");
        assert!(text.contains("exit 1"), "{text}");
        assert_record_untouched(&fake, &state);
        drop(lock);
    }

    // A DKMS package that is not installed never starts pacman: a repair
    // installs nothing new.
    #[test]
    fn test_repair_of_a_dkms_package_not_installed_never_starts_pacman() {
        let _serial = serial();
        let fake = Fake::new("pacman-repair-not-", 0, 0, BUILDS_ON_REINSTALL);
        boot_kernel(&fake, "7.3.6-arch1-2", "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = recorded_with_dkms();
        let command = "a".repeat(32);
        let outcome = apply(
            &w,
            &lock,
            &mut state,
            &[writes_built(&["t-dkms"])],
            &fake.pacman(),
            &command,
        );
        let (_, error) = outcome.failed.first().unwrap();
        let text = error.to_string();
        assert!(text.contains("t-dkms not installed"), "{text}");
        assert!(fake.calls("arg").is_empty());
        assert!(!fake.installed().contains("t-dkms"));
        assert_record_untouched(&fake, &state);
        drop(lock);
    }

    // A reinstall is pacman without `--needed`, and nothing else changes in
    // the call: the same fixed options before `--`, the names after it.
    #[test]
    fn test_reinstall_is_pacman_without_needed() {
        let _serial = serial();
        assert_eq!(REINSTALL_ARGS, ["-S", "--noconfirm", "--"]);
        let fake = Fake::new("pacman-reinst-", 0, 0, "");
        fake.add_installed("t-dkms");
        fake.add_installed("t-more-dkms");
        fake.pacman()
            .reinstall(&[package("t-dkms"), package("t-more-dkms")])
            .unwrap();
        assert_eq!(
            fake.calls("arg"),
            [args(&["-S", "--noconfirm", "--", "t-dkms", "t-more-dkms"])]
        );
        for mut env in fake.calls("env") {
            env.sort();
            assert_eq!(env, args(&["LC_ALL=C", "PATH=/usr/bin"]));
        }
        assert!(fake.calls("cwd").iter().all(|c| c == &args(&["/"])));
        assert!(fake
            .calls("stdin")
            .iter()
            .all(|c| c == &args(&["/dev/null"])));
        let installed = fake.installed();
        assert!(installed.contains("t-dkms") && installed.contains("t-more-dkms"));
        assert!(fake.pacman().reinstall(&[]).is_ok());
        assert_eq!(fake.calls("arg").len(), 1);
    }

    // A name that is not installed refuses the whole reinstall before
    // pacman starts: a reinstall never installs a new package. A database
    // that cannot be read refuses it too.
    #[test]
    fn test_reinstall_of_a_package_not_installed_is_refused_before_pacman() {
        let _serial = serial();
        let fake = Fake::new("pacman-reinst-no-", 0, 0, "");
        fake.add_installed("t-here");
        let error = fake
            .pacman()
            .reinstall(&[package("t-here"), package("t-gone")])
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "pacman -S failed (t-gone not installed): pacman was not started: a reinstall \
             never installs a new package"
        );
        assert!(fake.calls("arg").is_empty());
        assert!(!fake.installed().contains("t-gone"));

        fs::remove_dir_all(fake.db()).unwrap();
        let error = fake.pacman().reinstall(&[package("t-here")]).unwrap_err();
        assert!(
            matches!(error, DropletError::PackageDbUnreadable(_)),
            "{error}"
        );
        assert!(fake.calls("arg").is_empty());
    }

    // A failed reinstall says how pacman ended, removes nothing (nothing
    // was added), is not retried, and the packages stay installed.
    #[test]
    fn test_failed_reinstall_removes_nothing() {
        let _serial = serial();
        let fake = Fake::new("pacman-reinst-fa-", 1, 0, "");
        fake.add_installed("t-dkms");
        let error = fake.pacman().reinstall(&[package("t-dkms")]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "pacman -S failed (exit 1): nothing was added, so nothing is rolled back"
        );
        assert!(!is_interruption(&error));
        assert_eq!(fake.calls("arg").len(), 1);
        assert!(fake.installed().contains("t-dkms"));
    }

    // While pacman reinstalls, SIGINT to the engine is noted: the engine
    // waits for pacman, and once it ends, with an error or not, the step
    // fails with the interruption error an install gives. Same method as
    // the install's test: pacman blocks on a FIFO the test holds.
    #[test]
    fn test_signal_noted_while_reinstalling_is_an_interruption() {
        let _serial = serial();
        let hook = "printf 'pid %s\\n' \"$$\" > \"$top/ready\"\n\
                    read -r code < \"$top/hold\"\n\
                    exit \"$code\"";
        for code in ["1", "0"] {
            let fake = Fake::new("pacman-reinst-sig-", 0, 0, hook);
            fake.add_installed("t-dkms");
            make_fifo(&fake.path("ready"));
            make_fifo(&fake.path("hold"));
            let mut ready = OpenOptions::new()
                .read(true)
                .write(true)
                .open(fake.path("ready"))
                .unwrap();
            let (root, program) = (fake.root(), fake.path("bin/pacman"));
            let end = fake.path("ready");
            let run = std::thread::spawn(move || {
                let _end = EndOnDrop(end);
                let pacman = Pacman::with_program(&program, &root);
                pacman
                    .reinstall(&[package("t-dkms")])
                    .map_err(|e| (is_interruption(&e), e.to_string()))
            });

            let line = read_line(&mut ready);
            assert!(line.starts_with("pid "), "pacman did not start: {line}");
            // SAFETY: raise(3) signals this thread, and returns once the
            // handler has run: the signal is noted before pacman is let go.
            let rc = unsafe { libc::raise(libc::SIGINT) };
            assert_eq!(rc, 0, "{}", io::Error::last_os_error());
            assert!(!run.is_finished(), "the engine did not wait for pacman");
            OpenOptions::new()
                .write(true)
                .open(fake.path("hold"))
                .unwrap()
                .write_all(format!("{code}\n").as_bytes())
                .unwrap();

            let (interrupted, text) = run.join().unwrap().unwrap_err();
            assert!(interrupted, "{text}");
            assert_eq!(
                text,
                format!(
                    "pacman -S failed (exit {code}; signal {} noted while it ran): \
                     nothing was added, so nothing is rolled back",
                    libc::SIGINT
                )
            );
            assert!(fake.installed().contains("t-dkms"));
            assert_eq!(fake.calls("arg").len(), 1);
        }
    }

    // While pacman removes, SIGINT to the engine is noted: the engine
    // waits for pacman, and once it ends, with an error or not, the step
    // fails with the interruption error an install gives. Same method as
    // the reinstall's test: pacman blocks on a FIFO the test holds.
    #[test]
    fn test_signal_noted_while_removing_is_an_interruption() {
        let _serial = serial();
        // The fake pacman only runs its hook for `-S`, so the removal is
        // given a script of its own that blocks the same way.
        let hook = "top=\"$(dirname \"$(dirname \"$0\")\")\"\n\
                    printf 'pid %s\\n' \"$$\" > \"$top/ready\"\n\
                    read -r code < \"$top/hold\"\n\
                    exit \"$code\"";
        for code in ["1", "0"] {
            let fake = Fake::new("pacman-rem-sig-", 0, 0, "");
            fake.add_installed("t-old");
            make_fifo(&fake.path("ready"));
            make_fifo(&fake.path("hold"));
            let mut ready = OpenOptions::new()
                .read(true)
                .write(true)
                .open(fake.path("ready"))
                .unwrap();
            let pacman = pacman_script(&fake, hook);
            let end = fake.path("ready");
            let run = std::thread::spawn(move || {
                let _end = EndOnDrop(end);
                pacman
                    .remove(&[package("t-old")])
                    .map_err(|e| (is_interruption(&e), e.to_string()))
            });

            let line = read_line(&mut ready);
            assert!(line.starts_with("pid "), "pacman did not start: {line}");
            // SAFETY: raise(3) signals this thread, and returns once the
            // handler has run: the signal is noted before pacman is let go.
            let rc = unsafe { libc::raise(libc::SIGINT) };
            assert_eq!(rc, 0, "{}", io::Error::last_os_error());
            assert!(!run.is_finished(), "the engine did not wait for pacman");
            OpenOptions::new()
                .write(true)
                .open(fake.path("hold"))
                .unwrap()
                .write_all(format!("{code}\n").as_bytes())
                .unwrap();

            let (interrupted, text) = run.join().unwrap().unwrap_err();
            assert!(interrupted, "{text}");
            assert_eq!(
                text,
                format!(
                    "pacman -R failed (exit {code}; signal {} noted while it ran): \
                     nothing is retried",
                    libc::SIGINT
                )
            );
            assert!(fake.installed().contains("t-old"));
        }
    }

    // Pacman, started by a run that holds the lock and journals,
    // holds no descriptor to the lock folder, the journal or the staging
    // folder; the journal names the packages while it runs.
    #[test]
    fn test_pacman_inherits_no_engine_descriptor() {
        let _serial = serial();
        let hook = format!("test -f \"$root{JOURNAL_FILE}\" && echo yes > \"$top/journal-seen\"");
        let fake = Fake::new("pacman-hook-", 0, 0, &hook);
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let applied =
            apply_droplet(&w, &lock, &mut state, &writes(&["t-new"]), &fake.pacman()).unwrap();
        assert_eq!(applied.packages_added, vec![package("t-new")]);
        assert_eq!(applied.status, DropletStatus::Applied);
        assert_eq!(
            fs::read_to_string(fake.path("journal-seen")).unwrap(),
            "yes\n"
        );

        let engine = fake.root().join("etc/hyprnux");
        let fds = &fake.calls("fd")[0];
        assert!(fds.iter().any(|t| t == "/dev/null"), "{fds:?}");
        for target in fds {
            assert!(!Path::new(target).starts_with(&engine), "{target}");
        }
        drop(lock);
    }

    fn make_fifo(path: &Path) {
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: path is NUL-terminated and only read by mkfifo.
        let rc = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo: {}", io::Error::last_os_error());
    }

    fn read_line(file: &mut File) -> String {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while file.read(&mut byte).unwrap() == 1 && byte[0] != b'\n' {
            line.push(byte[0]);
        }
        String::from_utf8(line).unwrap()
    }

    /// Writes `end` to the test's FIFO when the run ends, even by a panic,
    /// so the test never waits for a pacman that did not start.
    struct EndOnDrop(PathBuf);

    impl Drop for EndOnDrop {
        fn drop(&mut self) {
            if let Ok(mut fifo) = OpenOptions::new().write(true).open(&self.0) {
                let _ = fifo.write_all(b"end\n");
            }
        }
    }

    // While pacman runs, SIGINT to the engine is noted: the
    // engine is not stopped and waits for pacman. Once pacman ends, with
    // an error or not, the step fails, the packages it added are removed,
    // and the run is rolled back. The test raises SIGINT in its own thread
    // only; pacman blocks on a FIFO the test holds, with no timer.
    #[test]
    fn test_signal_noted_engine_waits_then_rolls_back() {
        let _serial = serial();
        let hook = "printf 'pid %s\\n' \"$$\" > \"$top/ready\"\n\
                    read -r code < \"$top/hold\"\n\
                    exit \"$code\"";
        for code in ["1", "0"] {
            let fake = Fake::new("pacman-sig-", 0, 0, hook);
            make_fifo(&fake.path("ready"));
            make_fifo(&fake.path("hold"));
            // Read and write: neither this open nor pacman's blocks.
            let mut ready = OpenOptions::new()
                .read(true)
                .write(true)
                .open(fake.path("ready"))
                .unwrap();
            let (root, program, uid) = (fake.root(), fake.path("bin/pacman"), fake.uid);
            let end = fake.path("ready");
            let run = std::thread::spawn(move || {
                let _end = EndOnDrop(end);
                let w = Writer::with_root(&root, OwnerPolicy::with_uid(uid));
                let lock = w.lock().unwrap();
                let pacman = Pacman::with_program(&program, &root);
                apply_droplet(&w, &lock, &mut State::new(), &writes(&["t-new"]), &pacman)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            });

            let line = read_line(&mut ready);
            assert!(line.starts_with("pid "), "pacman did not start: {line}");
            // SAFETY: raise(3) signals this thread, and returns once the
            // handler has run: the signal is noted before pacman is let go.
            let rc = unsafe { libc::raise(libc::SIGINT) };
            assert_eq!(rc, 0, "{}", io::Error::last_os_error());
            assert!(!run.is_finished(), "the engine did not wait for pacman");
            OpenOptions::new()
                .write(true)
                .open(fake.path("hold"))
                .unwrap()
                .write_all(format!("{code}\n").as_bytes())
                .unwrap();

            let error = run.join().unwrap().unwrap_err();
            let failed = format!(
                "pacman -S failed (exit {code}; signal {} noted while it ran): \
                 added packages are removed, nothing is applied; rolled back",
                libc::SIGINT
            );
            assert!(error.starts_with(&failed), "{error}");
            assert!(!fake.installed().contains("t-new"));
            assert_eq!(
                fake.calls("arg")[1],
                args(&["-R", "--noconfirm", "--", "t-new"])
            );
            assert!(!fake
                .root()
                .join(JOURNAL_FILE.trim_start_matches('/'))
                .exists());
            let state = State::load_under(&fake.root(), &[fake.uid]).unwrap();
            assert!(state.applied_droplets.is_empty());
        }
    }

    // A package installed by `pacman -U` and absent from every
    // repository is never asked of pacman; the fake fails « target not
    // found » for it, as pacman does, and the install still succeeds.
    #[test]
    fn test_installed_package_not_asked_of_pacman() {
        let _serial = serial();
        let hook = "for p in \"$@\"; do [ \"$p\" = t-local ] && { echo 'error: target not found: t-local' >&2; exit 1; }; done";
        let fake = Fake::new("pacman-installed-", 0, 0, hook);
        fake.add_installed("t-local");
        let added = fake
            .pacman()
            .install(&[package("t-local"), package("t-new")])
            .unwrap();
        assert_eq!(added, vec![package("t-new")]);
        let calls = fake.calls("arg");
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(
            calls[0],
            args(&["-S", "--needed", "--noconfirm", "--", "t-new"])
        );
    }

    // Every package already installed: pacman is not started, the
    // droplet applies, its packages recorded as listed, none as added; a
    // disable then removes nothing.
    #[test]
    fn test_all_installed_pacman_never_started() {
        let _serial = serial();
        let fake = Fake::new("pacman-all-instal-", 1, 1, "");
        fake.add_installed("t-a");
        fake.add_installed("t-b");
        assert!(fake
            .pacman()
            .install(&[package("t-a"), package("t-b")])
            .unwrap()
            .is_empty());
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let applied = apply_droplet(
            &w,
            &lock,
            &mut state,
            &writes(&["t-a", "t-b"]),
            &fake.pacman(),
        )
        .unwrap();
        assert_eq!(applied.status, DropletStatus::Applied);
        assert!(applied.packages_added.is_empty());
        assert_eq!(
            applied.packages_listed,
            vec![package("t-a"), package("t-b")]
        );
        let done = disable_droplet(&w, &lock, &mut state, &droplet_t(), &fake.pacman()).unwrap();
        assert!(done.packages_removed.is_empty());
        assert!(fake.calls("arg").is_empty(), "{:?}", fake.calls("arg"));
        assert!(fake.installed().contains("t-a") && fake.installed().contains("t-b"));
        drop(lock);
    }

    fn droplet_t() -> DropletName {
        DropletName::new("t".to_string()).unwrap()
    }

    // A package of the droplet already removed by hand is not an
    // error. It never reaches pacman -R; the others are removed and the
    // droplet leaves the state.
    #[test]
    fn test_disable_with_a_package_already_absent() {
        let _serial = serial();
        let fake = Fake::new("pacman-disable-wi-", 0, 0, "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        let both = writes(&["t-gone", "t-here"]);
        apply_droplet(&w, &lock, &mut state, &both, &fake.pacman()).unwrap();
        fs::remove_dir(fake.db().join("t-gone-1.0-1")).unwrap();

        let done = disable_droplet(&w, &lock, &mut state, &droplet_t(), &fake.pacman()).unwrap();
        assert_eq!(done.packages_removed, vec![package("t-here")]);
        assert_eq!(done.packages_absent, vec![package("t-gone")]);
        let calls = fake.calls("arg");
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[1], args(&["-R", "--noconfirm", "--", "t-here"]));
        assert!(fake.installed().is_empty());
        let saved = State::load_under(&fake.root(), &[fake.uid]).unwrap();
        assert!(saved.applied_droplets.is_empty());
        assert_eq!(saved.history.last().unwrap().operation, "disable");
        drop(lock);
    }

    // A disable cut after its pacman -R, before the state is
    // written, leaves the droplet recorded with its package gone. disable
    // again finishes, pacman not started again.
    #[test]
    fn test_disable_again_after_a_cut() {
        let _serial = serial();
        let fake = Fake::new("pacman-disable-ag-", 0, 0, "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let one = writes(&["t-new"]);
        apply_droplet(&w, &lock, &mut State::new(), &one, &fake.pacman()).unwrap();
        // The cut: pacman -R ran, the state was not written.
        fake.pacman().remove(&[package("t-new")]).unwrap();

        let mut state = State::load_under(&fake.root(), &[fake.uid]).unwrap();
        assert!(state.is_applied(&droplet_t()));
        disable_droplet(&w, &lock, &mut state, &droplet_t(), &fake.pacman()).unwrap();
        assert_eq!(fake.calls("arg").len(), 2);
        let saved = State::load_under(&fake.root(), &[fake.uid]).unwrap();
        assert!(saved.applied_droplets.is_empty());
        drop(lock);
    }

    // A database that cannot be read at disable time keeps the
    // packages, recorded partial; pacman -R is never started.
    #[test]
    fn test_unreadable_database_keeps_the_packages() {
        let _serial = serial();
        let fake = Fake::new("pacman-unreadable-", 0, 0, "");
        let w = fake.writer();
        let lock = w.lock().unwrap();
        let mut state = State::new();
        apply_droplet(&w, &lock, &mut state, &writes(&["t-new"]), &fake.pacman()).unwrap();
        fs::rename(fake.db(), fake.path("db-moved")).unwrap();

        let error =
            disable_droplet(&w, &lock, &mut state, &droplet_t(), &fake.pacman()).unwrap_err();
        match &error {
            DropletError::PackagesKept { cause, kept, .. } => {
                assert!(
                    matches!(**cause, DropletError::PackageDbUnreadable(_)),
                    "{error}"
                );
                assert_eq!(kept, "t-new");
            }
            other => panic!("expected PackagesKept, got {other}"),
        }
        assert_eq!(fake.calls("arg").len(), 1);
        let kept = state.get_droplet(&droplet_t()).unwrap();
        assert_eq!(kept.status, DropletStatus::Partial);
        assert_eq!(kept.packages_added, vec![package("t-new")]);
        drop(lock);
    }

    const ONE: &str = "linux 6.1-1 -> 6.2-1\n";
    const HELD: &str = "linux 6.1-1 -> 6.2-1 [ignored]\n";

    /// What the fake says about pending updates when it prints `listing`
    /// and exits with `exit`.
    fn pending_with(fake: &Fake, listing: &str, exit: i32) -> SystemUpdates {
        fake.set_pending(listing, exit);
        fake.pacman().pending()
    }

    // pacman's own answer when nothing is waiting is exit 1 and no output.
    #[test]
    fn test_pending_none_pending_and_exit_1() {
        let _serial = serial();
        let fake = Fake::new("pacman-q-none-", 0, 0, "");
        assert_eq!(fake.pacman().pending(), SystemUpdates::UpToDate);
        assert_eq!(pending_with(&fake, "", 1), SystemUpdates::UpToDate);
    }

    #[test]
    fn test_pending_with_one_line_is_pending() {
        let _serial = serial();
        let fake = Fake::new("pacman-q-one-", 0, 0, "");
        assert_eq!(pending_with(&fake, ONE, 0), SystemUpdates::Pending);
    }

    // A package the person holds back (`IgnorePkg`) does not count.
    #[test]
    fn test_pending_with_only_ignored_lines_is_none() {
        let _serial = serial();
        let fake = Fake::new("pacman-q-held-", 0, 0, "");
        assert_eq!(pending_with(&fake, HELD, 0), SystemUpdates::UpToDate);
        assert_eq!(pending_with(&fake, HELD, 1), SystemUpdates::UpToDate);
    }

    #[test]
    fn test_pending_a_counted_line_among_ignored_ones_is_pending() {
        let _serial = serial();
        let fake = Fake::new("pacman-q-mixed-", 0, 0, "");
        let listing = format!("{HELD}{ONE}{HELD}");
        assert_eq!(pending_with(&fake, &listing, 0), SystemUpdates::Pending);
    }

    // pacman that fails, is killed or is not there says nothing: `Unknown`,
    // never an error and never a hang.
    #[test]
    fn test_pending_failed_killed_or_missing_pacman_is_unknown() {
        let _serial = serial();
        let fake = Fake::new("pacman-q-unknown-", 0, 0, "");
        assert_eq!(pending_with(&fake, "", 2), SystemUpdates::Unknown);
        assert_eq!(pending_with(&fake, ONE, 1), SystemUpdates::Unknown);

        let killed = fake.path("bin/pacman-killed");
        fs::write(&killed, "#!/bin/sh\nkill -9 $$\n").unwrap();
        fs::set_permissions(&killed, Permissions::from_mode(0o755)).unwrap();
        let pacman = Pacman::with_program(&killed, &fake.root());
        assert_eq!(pacman.pending(), SystemUpdates::Unknown);

        let missing = Pacman::with_program(&fake.path("bin/absent"), &fake.root());
        assert_eq!(missing.pending(), SystemUpdates::Unknown);
    }

    // One start with the fixed option, the cleared environment, the folder
    // `/` and no input; nothing is installed or removed.
    #[test]
    fn test_pending_is_asked_with_the_fixed_argument_and_cleared_environment() {
        let _serial = serial();
        let fake = Fake::new("pacman-q-env-", 0, 0, "");
        assert_eq!(fake.pacman().pending(), SystemUpdates::UpToDate);
        assert_eq!(PENDING_ARGS, ["-Qu"]);
        assert_eq!(fake.queries("arg"), vec![args(&["-Qu"])]);
        let mut env = fake.queries("env").remove(0);
        env.sort();
        assert_eq!(env, args(&["LC_ALL=C", "PATH=/usr/bin"]));
        assert_eq!(fake.queries("cwd"), vec![args(&["/"])]);
        assert_eq!(fake.queries("stdin"), vec![args(&["/dev/null"])]);
        assert!(fake.calls("arg").is_empty());
        assert!(fake.installed().is_empty());
    }

    // The same facts, kept apart so that a regression names its cause: the
    // query never reaches the install, reinstall or removal options.
    #[test]
    fn test_pending_never_starts_the_install_or_remove_options() {
        let _serial = serial();
        let fake = Fake::new("pacman-q-only-", 0, 0, "");
        assert_eq!(pending_with(&fake, ONE, 0), SystemUpdates::Pending);
        assert!(fake.calls("arg").is_empty());
        assert_eq!(fake.queries("arg").len(), 1);
    }

    // A listing over the bound is read in part, cut after its last whole
    // line, and the call returns: one counted line is enough.
    #[test]
    fn test_pending_listing_over_the_bound_is_read_in_part() {
        let _serial = serial();
        let fake = Fake::new("pacman-q-big-", 0, 0, "");
        let listing = "pkg 1-1 -> 2-1\n".repeat(150_000);
        assert!(listing.len() as u64 > 2 * PENDING_MAX_BYTES);
        assert_eq!(pending_with(&fake, &listing, 0), SystemUpdates::Pending);
    }

    // A listing cut at the bound that holds held-back lines only says
    // nothing: the part not read may hold a real update.
    #[test]
    fn test_pending_cut_listing_of_held_lines_only_is_unknown() {
        let _serial = serial();
        let fake = Fake::new("pacman-q-big-held-", 0, 0, "");
        let listing = HELD.repeat(40_000);
        assert!(listing.len() as u64 > PENDING_MAX_BYTES);
        assert_eq!(pending_with(&fake, &listing, 0), SystemUpdates::Unknown);
        // The same lines, read whole, are held back and nothing else.
        let whole = HELD.repeat(1_000);
        assert_eq!(pending_with(&fake, &whole, 0), SystemUpdates::UpToDate);
    }

    /// A pacman that is the script `body`, in the folder of `fake`.
    fn pacman_script(fake: &Fake, body: &str) -> Pacman {
        let script = fake.path("bin/pacman-slow");
        fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&script, Permissions::from_mode(0o755)).unwrap();
        Pacman::with_program(&script, &fake.root())
    }

    // A pacman that never ends is stopped at the limit: `Unknown`, and the
    // call returns long before the pacman would have.
    #[test]
    fn test_pending_pacman_that_hangs_is_unknown_at_the_limit() {
        let _serial = serial();
        let fake = Fake::new("pacman-q-hang-", 0, 0, "");
        let pacman = pacman_script(&fake, "exec sleep 60");
        let started = Instant::now();
        let answer = pacman.pending_within(Duration::from_millis(300));
        assert_eq!(answer, SystemUpdates::Unknown);
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    // The same when pacman closes its output and then does not exit: the
    // listing is read to its end, the wait for the exit is bound too.
    #[test]
    fn test_pending_pacman_that_closes_its_output_and_hangs_is_unknown() {
        let _serial = serial();
        let fake = Fake::new("pacman-q-hang-closed-", 0, 0, "");
        let pacman = pacman_script(&fake, "echo one\nexec >&-\nexec sleep 60");
        let started = Instant::now();
        let answer = pacman.pending_within(Duration::from_millis(300));
        assert_eq!(answer, SystemUpdates::Unknown);
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    // A pacman that answers in time is not affected by the limit.
    #[test]
    fn test_pending_answer_within_the_limit_is_kept() {
        let _serial = serial();
        let fake = Fake::new("pacman-q-in-time-", 0, 0, "");
        let pacman = pacman_script(&fake, "echo 'linux 6.1-1 -> 6.2-1'");
        let answer = pacman.pending_within(PENDING_LIMIT);
        assert_eq!(answer, SystemUpdates::Pending);
    }
}

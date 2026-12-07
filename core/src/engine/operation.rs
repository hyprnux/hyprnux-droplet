//! The operation file and the shutdown inhibitor of `hyprnux-droplet op`.
//!
//! `op` runs one change (an install, a removal, an undo) for the Settings
//! app, which cannot wait inside a polkit call for a package build that may
//! take minutes. While it runs, `op` keeps `/run/hyprnux-droplet/operation.json`
//! up to date, and Settings only reads that file: it never asks the engine
//! anything again. The keys and their closed values are described in
//! `SETTINGS-CONTRACT.md`; this file is the one place that writes them.
//!
//! The folder is root's (`0755`, made by `tmpfiles.d` at boot, and by `op`
//! when it is missing). Before every write the folder is checked again: a
//! real folder, owned by root, writable by nobody else. A folder that is not
//! clean means no write, and the error says why; the operation itself goes
//! on, since a file that cannot be written must not stop a change that can
//! be made. The file is written to a new name in that folder, synced,
//! renamed over `operation.json` and the folder synced, so a reader sees
//! the old file or the new one, never half of one. It never grows past
//! 4 KiB; a reader takes at most 64 KiB and follows no link.
//!
//! The inhibitor keeps the machine from shutting down during the run. `op`
//! holds it itself, as a child process connected by a pipe: when `op` ends
//! or dies the pipe closes, the child ends and the lock goes away, so no
//! cleanup can be forgotten.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::engine::atomic_write::random_name;
use crate::error::DropletError;

/// The schema this version writes: Settings reads no other.
pub const SCHEMA: u32 = 1;
/// The folder of the operation file, made by `tmpfiles.d`.
pub const OPERATION_DIR: &str = "/run/hyprnux-droplet";
/// The operation file, in [`OPERATION_DIR`].
pub const OPERATION_FILE: &str = "operation.json";
/// The largest file written.
pub const WRITE_MAX_BYTES: usize = 4 * 1024;
/// The most a reader takes of the file.
pub const READ_MAX_BYTES: u64 = 64 * 1024;
const FILE_MODE: u32 = 0o644;
const DIR_MODE: u32 = 0o755;
/// A temporary file is this, then the random part of [`random_name`].
const TEMP_PREFIX: &str = ".operation-";

/// What an operation does. `sync` only parses today: nothing writes it yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verb {
    Install,
    Remove,
    Undo,
    Sync,
}

/// Where the operation is: `running`, then `done` or `failed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Done,
    Failed,
}

/// What a running operation is busy with. The file says nothing finer than
/// this and the droplet count: an inventing percentage would be a lie, since
/// a package build has no known length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Queued,
    Planning,
    Applying,
    Removing,
    Fetching,
    Finishing,
}

/// How an operation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Everything asked was done.
    Ok,
    /// A droplet of the run is left `partial`: a new try may finish it.
    Partial,
    /// Another run holds the run lock.
    Busy,
    /// The droplet cannot work on this machine, whatever is tried again.
    NotApplicable,
    /// Refused before anything was written.
    Refused,
    /// Anything else.
    Failed,
    /// Stopped by a signal noted while pacman ran.
    Interrupted,
}

impl Verdict {
    /// The word the file spells it with.
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Ok => "ok",
            Verdict::Partial => "partial",
            Verdict::Busy => "busy",
            Verdict::NotApplicable => "not_applicable",
            Verdict::Refused => "refused",
            Verdict::Failed => "failed",
            Verdict::Interrupted => "interrupted",
        }
    }

    /// The state the file is closed in: `done` for a change made or one that
    /// has nothing to do here, `failed` for every other end.
    pub fn closes_as(self) -> RunState {
        match self {
            Verdict::Ok | Verdict::NotApplicable => RunState::Done,
            Verdict::Partial
            | Verdict::Busy
            | Verdict::Refused
            | Verdict::Failed
            | Verdict::Interrupted => RunState::Failed,
        }
    }
}

/// How many droplets of the run are handled, out of how many.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tally {
    pub done: usize,
    pub total: usize,
}

/// The operation file, schema 1. The keys are written in this order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationFile {
    pub schema: u32,
    /// 32 lower-case hex digits, new for each operation.
    pub id: String,
    pub verb: Verb,
    /// The droplet asked for; `null` for `undo` and `sync`.
    pub name: Option<String>,
    pub state: RunState,
    /// `null` once the operation has ended.
    pub step: Option<Step>,
    /// `null` until the run is planned.
    pub progress: Option<Tally>,
    /// The droplets the run handles, in order; empty until it is planned.
    pub droplets: Vec<String>,
    /// The process id of `op`, the main process of its unit.
    pub pid: u32,
    /// RFC 3339, UTC, whole seconds.
    pub started_at: String,
    pub finished_at: Option<String>,
    /// `null` while the operation runs.
    pub result: Option<Verdict>,
}

/// The time as the file spells it: RFC 3339, UTC, whole seconds, `Z`.
fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

impl OperationFile {
    /// The file of an operation that has just started: running, queued,
    /// nothing planned, with a new id and this process's id.
    pub fn start(verb: Verb, name: Option<String>) -> Result<Self, DropletError> {
        Ok(Self {
            schema: SCHEMA,
            id: random_name("")?,
            verb,
            name,
            state: RunState::Running,
            step: Some(Step::Queued),
            progress: None,
            droplets: Vec::new(),
            pid: std::process::id(),
            started_at: now(),
            finished_at: None,
            result: None,
        })
    }

    /// The run is planned: it handles `droplets`, none done yet, and its
    /// working step begins (installing, removing or fetching, by verb).
    pub fn planned(&mut self, droplets: Vec<String>) {
        self.progress = Some(Tally {
            done: 0,
            total: droplets.len(),
        });
        self.droplets = droplets;
        self.step = Some(match self.verb {
            Verb::Install => Step::Applying,
            Verb::Remove | Verb::Undo => Step::Removing,
            Verb::Sync => Step::Fetching,
        });
    }

    /// The operation ends with `verdict`: closed as `done` or `failed`, no
    /// step, the time noted.
    pub fn finish(&mut self, verdict: Verdict) {
        self.state = verdict.closes_as();
        self.step = None;
        self.finished_at = Some(now());
        self.result = Some(verdict);
    }
}

/// Writes and reads the operation file in one folder, which must be clean.
#[derive(Debug, Clone)]
pub struct OperationWriter {
    dir: PathBuf,
    owner_uid: u32,
}

fn refused(path: &str, reason: impl Into<String>) -> DropletError {
    DropletError::WriteRefused {
        path: path.to_string(),
        reason: reason.into(),
    }
}

fn failed(path: &str, step: &'static str, source: io::Error) -> DropletError {
    DropletError::WriteFailed {
        path: path.to_string(),
        step,
        source,
    }
}

impl OperationWriter {
    /// The real folder, which root must own.
    pub fn system() -> Self {
        Self::new(PathBuf::from(OPERATION_DIR), 0)
    }

    /// A writer for `dir`, which `owner_uid` must own. The tests give a
    /// folder of their own and their own user.
    pub fn new(dir: PathBuf, owner_uid: u32) -> Self {
        Self { dir, owner_uid }
    }

    /// The operation file.
    pub fn path(&self) -> PathBuf {
        self.dir.join(OPERATION_FILE)
    }

    /// The folder as found, or made `0755` when it is missing and `create`
    /// is set, then checked: a real folder (a link is not one), owned by the
    /// right user, with no write bit for the group or others. `false` when it
    /// is missing and not to be made.
    fn check_dir(&self, create: bool) -> Result<bool, DropletError> {
        let shown = self.dir.display().to_string();
        let meta = match fs::symlink_metadata(&self.dir) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
                self.make_dir(&shown)?;
                fs::symlink_metadata(&self.dir)
                    .map_err(|source| failed(&shown, "checking the folder", source))?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(source) => return Err(failed(&shown, "checking the folder", source)),
        };
        if !meta.file_type().is_dir() {
            return Err(refused(
                &shown,
                "it is not a real folder (a link, or another kind of file)",
            ));
        }
        if meta.uid() != self.owner_uid {
            return Err(refused(
                &shown,
                format!(
                    "it belongs to user {}, not to user {}",
                    meta.uid(),
                    self.owner_uid
                ),
            ));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(refused(
                &shown,
                format!(
                    "its group or others can write in it (mode {:04o})",
                    meta.mode() & 0o7777
                ),
            ));
        }
        Ok(true)
    }

    /// Makes the folder `0755`, whatever the umask: a mode the readers
    /// cannot enter would hide the file from Settings.
    fn make_dir(&self, shown: &str) -> Result<(), DropletError> {
        match DirBuilder::new().mode(DIR_MODE).create(&self.dir) {
            Ok(()) => {}
            // Made by someone else a moment ago: it is checked next.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
            Err(source) => return Err(failed(shown, "making the folder", source)),
        }
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.dir)
            .and_then(|dir| dir.set_permissions(Permissions::from_mode(DIR_MODE)))
            .map_err(|source| failed(shown, "setting the folder's mode", source))
    }

    /// Writes `file` as the operation file (see the module): a new name in
    /// the folder, opened with `create_new` and no link followed, mode
    /// `0644` whatever the umask, synced, renamed over the old one, the
    /// folder synced. The folder is checked first; one that is not clean is
    /// an error and nothing is written.
    pub fn write(&self, file: &OperationFile) -> Result<(), DropletError> {
        let shown = self.path().display().to_string();
        let mut bytes = serde_json::to_vec(file)?;
        bytes.push(b'\n');
        if bytes.len() > WRITE_MAX_BYTES {
            return Err(refused(
                &shown,
                format!("the file would be {} bytes, over 4 KiB", bytes.len()),
            ));
        }
        self.check_dir(true)?;
        let temp_name = random_name(TEMP_PREFIX)
            .map_err(|source| failed(&shown, "naming the temporary file", source))?;
        let temp = self.dir.join(temp_name);
        let renamed = write_new(&temp, &bytes)
            .map_err(|source| failed(&shown, "writing the temporary file", source))
            .and_then(|()| {
                fs::rename(&temp, self.path())
                    .map_err(|source| failed(&shown, "renaming the file", source))
            });
        if let Err(error) = renamed {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        File::open(&self.dir)
            .and_then(|dir| dir.sync_all())
            .map_err(|source| failed(&shown, "syncing the folder", source))
    }

    /// The operation file, if there is one: from a clean folder, a regular
    /// file of the right owner that no link led to, at most 64 KiB. `None`
    /// when there is no folder or no file.
    pub fn read(&self) -> Result<Option<OperationFile>, DropletError> {
        if !self.check_dir(false)? {
            return Ok(None);
        }
        let shown = self.path().display().to_string();
        // Never blocks on a pipe someone put there.
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.path());
        let file = match opened {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(failed(&shown, "opening the file", source)),
        };
        let refuse = |reason: &str| DropletError::EngineFileRefused {
            label: "operation file",
            path: shown.clone(),
            reason: reason.to_string(),
        };
        let meta = file
            .metadata()
            .map_err(|source| failed(&shown, "reading the file's properties", source))?;
        if !meta.is_file() {
            return Err(refuse("is not a regular file"));
        }
        if meta.uid() != self.owner_uid {
            return Err(refuse("belongs to another user"));
        }
        let mut bytes = Vec::new();
        file.take(READ_MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|source| failed(&shown, "reading the file", source))?;
        if bytes.len() as u64 > READ_MAX_BYTES {
            return Err(refuse("is over 64 KiB"));
        }
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    /// For `op finish`: when the file still says `running`, its operation
    /// was cut (killed, or stopped past its time), so it is closed as failed
    /// with the result `interrupted`. Any other file is left alone. `true`
    /// when it was closed.
    pub fn close_if_running(&self) -> Result<bool, DropletError> {
        match self.read()? {
            Some(mut file) if file.state == RunState::Running => {
                file.finish(Verdict::Interrupted);
                self.write(&file)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

/// Writes `bytes` to a new file `path`: `create_new`, no link followed,
/// mode `0644` set on the descriptor so the umask does not matter, synced.
fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.set_permissions(Permissions::from_mode(FILE_MODE))?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// What a stopped pacman step says in its failure: the signal that was
/// noted while it ran (see the signals module).
const NOTED_MARK: &str = " noted while it ran";

/// Whether `error` is a run that stopped because a signal was noted while
/// pacman ran: the packages step says so in its status, and the rollback,
/// the kept packages and the incomplete undo carry that text along.
pub fn is_interruption(error: &DropletError) -> bool {
    match error {
        DropletError::PacmanFailed { status, .. } | DropletError::PackagesLeft { status, .. } => {
            status.contains(NOTED_MARK)
        }
        DropletError::RolledBack { cause, .. } | DropletError::PackagesKept { cause, .. } => {
            is_interruption(cause)
        }
        DropletError::UndoIncomplete { left, .. } => left.contains(NOTED_MARK),
        _ => false,
    }
}

/// The program that holds the shutdown inhibitor, by its fixed path.
pub const SYSTEMD_INHIBIT: &str = "/usr/bin/systemd-inhibit";
/// The program the inhibitor runs: it waits on its input until `op` ends.
pub const CAT: &str = "/usr/bin/cat";
/// Where the language of the machine is set.
pub const LOCALE_CONF: &str = "/etc/locale.conf";
/// The reason the inhibitor gives when the machine's language is French.
pub const REASON_FR: &str = "Modification des droplets en cours";
/// The reason the inhibitor gives otherwise.
pub const REASON_EN: &str = "Changing hardware droplets";
/// The most of the locale file that is read.
const LOCALE_MAX_BYTES: u64 = 4096;

/// The reason the inhibitor shows: French when the last `LANG=` line of
/// `locale_conf` starts with `fr` (quotes stripped), English in every other
/// case, an unreadable file included. At most 4 KiB are read.
pub fn inhibit_reason(locale_conf: &Path) -> &'static str {
    let lang = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(locale_conf)
        .ok()
        .and_then(|file| {
            let mut bytes = Vec::new();
            file.take(LOCALE_MAX_BYTES).read_to_end(&mut bytes).ok()?;
            Some(String::from_utf8_lossy(&bytes).into_owned())
        })
        .and_then(|text| {
            // As in a shell environment file, the last assignment wins.
            text.lines()
                .filter_map(|line| {
                    line.trim()
                        .strip_prefix("LANG=")
                        .map(|value| value.trim().trim_matches(['"', '\'']).to_string())
                })
                .next_back()
        });
    match lang {
        Some(lang) if lang.starts_with("fr") => REASON_FR,
        _ => REASON_EN,
    }
}

/// The inhibitor's command line, fixed: the program by its path, a cleared
/// environment with `PATH` and `LC_ALL` only, input from a pipe `op` keeps,
/// no output.
pub fn inhibitor_command(reason: &str) -> Command {
    let mut command = Command::new(SYSTEMD_INHIBIT);
    command
        .arg("--what=shutdown")
        .arg("--mode=block")
        .arg("--who=hyprnux-droplet")
        .arg(format!("--why={reason}"))
        .arg(CAT)
        .env_clear()
        .env("PATH", "/usr/bin")
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// A shutdown inhibitor held for as long as this value lives. Dropping it
/// closes the pipe, which ends the program the inhibitor runs and so
/// releases the lock, then waits for the child.
#[derive(Debug)]
pub struct Inhibitor {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl Inhibitor {
    /// Starts the inhibitor with `reason`. The caller says on stderr that
    /// it could not, and goes on without: a lock that cannot be taken must
    /// not stop a change.
    pub fn start(reason: &str) -> io::Result<Self> {
        Self::hold(inhibitor_command(reason))
    }

    /// Spawns `command`, whose input is a pipe, and keeps the pipe.
    fn hold(mut command: Command) -> io::Result<Self> {
        let mut child = command.spawn()?;
        let stdin = child.stdin.take();
        Ok(Self { child, stdin })
    }
}

impl Drop for Inhibitor {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::DropletName;
    use crate::engine::atomic_write::is_random_name;
    use crate::test_dirs::scratch;
    use tempfile::TempDir;

    fn bench() -> (TempDir, u32) {
        let dir = scratch("operation-");
        let uid = fs::metadata(dir.path()).unwrap().uid();
        (dir, uid)
    }

    fn writer_in(dir: &TempDir, uid: u32) -> OperationWriter {
        OperationWriter::new(dir.path().join("hyprnux-droplet"), uid)
    }

    /// The file of the plan: an install of two droplets, half done.
    fn sample() -> OperationFile {
        OperationFile {
            schema: 1,
            id: "3f0c9a5e7b1d4c2e8a6f0b9d1c3e5a77".to_string(),
            verb: Verb::Install,
            name: Some("camera-hm1092-ir".to_string()),
            state: RunState::Running,
            step: Some(Step::Applying),
            progress: Some(Tally { done: 0, total: 2 }),
            droplets: vec!["camera-ipu6".to_string(), "camera-hm1092-ir".to_string()],
            pid: 4242,
            started_at: "2026-12-07T09:30:00Z".to_string(),
            finished_at: None,
            result: None,
        }
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    // The file has exactly the keys of the contract, in its order.
    #[test]
    fn test_file_keys_and_order_are_the_contract() {
        assert_eq!(
            serde_json::to_string(&sample()).unwrap(),
            concat!(
                r#"{"schema":1,"id":"3f0c9a5e7b1d4c2e8a6f0b9d1c3e5a77","verb":"install","#,
                r#""name":"camera-hm1092-ir","state":"running","step":"applying","#,
                r#""progress":{"done":0,"total":2},"#,
                r#""droplets":["camera-ipu6","camera-hm1092-ir"],"pid":4242,"#,
                r#""started_at":"2026-12-07T09:30:00Z","finished_at":null,"result":null}"#
            )
        );
        let mut ended = sample();
        ended.verb = Verb::Undo;
        ended.name = None;
        ended.progress = None;
        ended.finish(Verdict::Busy);
        let json: serde_json::Value = serde_json::to_value(&ended).unwrap();
        assert_eq!(json["name"], serde_json::Value::Null);
        assert_eq!(json["step"], serde_json::Value::Null);
        assert_eq!(json["progress"], serde_json::Value::Null);
        assert_eq!(json["result"], "busy");
        assert_eq!(json["state"], "failed");
    }

    // The closed values are the contract's words, and `sync` parses.
    #[test]
    fn test_closed_values_use_the_contract_words() {
        let words = |value: serde_json::Result<String>| value.unwrap();
        for (verb, word) in [
            (Verb::Install, "install"),
            (Verb::Remove, "remove"),
            (Verb::Undo, "undo"),
            (Verb::Sync, "sync"),
        ] {
            assert_eq!(words(serde_json::to_string(&verb)), format!("\"{word}\""));
            assert_eq!(
                serde_json::from_str::<Verb>(&format!("\"{word}\"")).unwrap(),
                verb
            );
        }
        for (step, word) in [
            (Step::Queued, "queued"),
            (Step::Planning, "planning"),
            (Step::Applying, "applying"),
            (Step::Removing, "removing"),
            (Step::Fetching, "fetching"),
            (Step::Finishing, "finishing"),
        ] {
            assert_eq!(words(serde_json::to_string(&step)), format!("\"{word}\""));
        }
        for (verdict, word) in [
            (Verdict::Ok, "ok"),
            (Verdict::Partial, "partial"),
            (Verdict::Busy, "busy"),
            (Verdict::NotApplicable, "not_applicable"),
            (Verdict::Refused, "refused"),
            (Verdict::Failed, "failed"),
            (Verdict::Interrupted, "interrupted"),
        ] {
            assert_eq!(verdict.as_str(), word);
            assert_eq!(
                words(serde_json::to_string(&verdict)),
                format!("\"{word}\"")
            );
        }
        assert!(serde_json::from_str::<Verb>("\"upgrade\"").is_err());
        assert!(serde_json::from_str::<Verdict>("\"stopped\"").is_err());
    }

    // The keys the contract removed are refused, and so is any other.
    #[test]
    fn test_file_refuses_unknown_and_removed_keys() {
        let line = serde_json::to_string(&sample()).unwrap();
        assert!(serde_json::from_str::<OperationFile>(&line).is_ok());
        for key in ["message", "current", "exit_code", "updated_at", "other"] {
            let changed = line.replacen('{', &format!("{{\"{key}\":null,"), 1);
            assert!(
                serde_json::from_str::<OperationFile>(&changed).is_err(),
                "{key}"
            );
        }
        let progress = line.replace("\"total\":2", "\"total\":2,\"percent\":50");
        assert!(serde_json::from_str::<OperationFile>(&progress).is_err());
    }

    // A started operation is running and queued, with nothing planned, a new
    // 32-digit id, this process's id and a time in whole seconds, UTC.
    #[test]
    fn test_start_is_running_and_queued() {
        let first = OperationFile::start(Verb::Remove, Some("x".to_string())).unwrap();
        let second = OperationFile::start(Verb::Remove, Some("x".to_string())).unwrap();
        assert!(is_random_name("", &first.id), "{}", first.id);
        assert_ne!(first.id, second.id);
        assert_eq!(first.schema, 1);
        assert_eq!(first.pid, std::process::id());
        assert_eq!(first.state, RunState::Running);
        assert_eq!(first.step, Some(Step::Queued));
        assert_eq!(first.progress, None);
        assert!(first.droplets.is_empty());
        assert_eq!(first.finished_at, None);
        assert_eq!(first.result, None);
        assert!(first.started_at.ends_with('Z'), "{}", first.started_at);
        assert!(!first.started_at.contains('.'), "{}", first.started_at);
        let parsed = chrono::DateTime::parse_from_rfc3339(&first.started_at).unwrap();
        assert_eq!(parsed.offset().local_minus_utc(), 0);
    }

    // Planning names the droplets, starts the count at none done and picks
    // the working step of the verb.
    #[test]
    fn test_planned_sets_the_droplets_the_count_and_the_step() {
        for (verb, step) in [
            (Verb::Install, Step::Applying),
            (Verb::Remove, Step::Removing),
            (Verb::Undo, Step::Removing),
            (Verb::Sync, Step::Fetching),
        ] {
            let mut file = OperationFile::start(verb, None).unwrap();
            file.planned(vec!["a".to_string(), "b".to_string(), "c".to_string()]);
            assert_eq!(file.step, Some(step));
            assert_eq!(file.progress, Some(Tally { done: 0, total: 3 }));
            assert_eq!(file.droplets, ["a", "b", "c"]);
        }
    }

    // An end closes the file: ok and not applicable are `done`, every other
    // result is `failed`; no step, the time set, the result named.
    #[test]
    fn test_finish_closes_done_or_failed() {
        for verdict in [
            Verdict::Ok,
            Verdict::Partial,
            Verdict::Busy,
            Verdict::NotApplicable,
            Verdict::Refused,
            Verdict::Failed,
            Verdict::Interrupted,
        ] {
            let mut file = sample();
            file.finish(verdict);
            let closed = matches!(verdict, Verdict::Ok | Verdict::NotApplicable);
            assert_eq!(
                file.state,
                if closed {
                    RunState::Done
                } else {
                    RunState::Failed
                },
                "{verdict:?}"
            );
            assert_eq!(file.step, None);
            assert_eq!(file.result, Some(verdict));
            let at = file.finished_at.unwrap();
            assert!(at.ends_with('Z'), "{at}");
            assert!(chrono::DateTime::parse_from_rfc3339(&at).is_ok());
        }
    }

    // The folder is made `0755` when missing, the file is `0644` and readable
    // back, and no temporary file is left in the folder.
    #[test]
    fn test_write_makes_the_folder_and_a_0644_file() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        assert_eq!(writer.read().unwrap(), None);
        writer.write(&sample()).unwrap();
        let folder = dir.path().join("hyprnux-droplet");
        assert_eq!(
            fs::metadata(&folder).unwrap().mode() & 0o7777,
            0o755,
            "folder"
        );
        let meta = fs::metadata(writer.path()).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o644);
        assert_eq!(meta.uid(), uid);
        assert_eq!(names_in(&folder), ["operation.json"]);
        let text = fs::read_to_string(writer.path()).unwrap();
        assert!(text.ends_with('\n') && text.len() <= WRITE_MAX_BYTES);
        assert_eq!(writer.read().unwrap(), Some(sample()));
    }

    // A second write replaces the file whole; the reader sees the new one.
    #[test]
    fn test_write_replaces_the_file() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        writer.write(&sample()).unwrap();
        let mut next = sample();
        next.planned(vec!["only".to_string()]);
        next.finish(Verdict::Ok);
        writer.write(&next).unwrap();
        assert_eq!(writer.read().unwrap(), Some(next));
        assert_eq!(
            names_in(&dir.path().join("hyprnux-droplet")),
            ["operation.json"]
        );
    }

    // A folder that is not clean is never written to: a link to a real
    // folder, a file, another owner, group or other write. The error says
    // why, and nothing is left behind.
    #[test]
    fn test_unclean_folder_means_no_write() {
        let (dir, uid) = bench();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::set_permissions(&real, Permissions::from_mode(0o755)).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let file = dir.path().join("file");
        fs::write(&file, b"x").unwrap();

        let refusals = [
            (OperationWriter::new(link, uid), "not a real folder"),
            (OperationWriter::new(file, uid), "not a real folder"),
            (
                OperationWriter::new(real.clone(), uid + 1),
                "belongs to user",
            ),
        ];
        for (writer, why) in refusals {
            match writer.write(&sample()) {
                Err(DropletError::WriteRefused { reason, .. }) => {
                    assert!(reason.contains(why), "{reason}")
                }
                other => panic!("expected a refusal ({why}), got {other:?}"),
            }
        }
        for mode in [0o775, 0o757, 0o777] {
            fs::set_permissions(&real, Permissions::from_mode(mode)).unwrap();
            let writer = OperationWriter::new(real.clone(), uid);
            match writer.write(&sample()) {
                Err(DropletError::WriteRefused { reason, .. }) => {
                    assert!(reason.contains("can write"), "{mode:o}: {reason}")
                }
                other => panic!("expected a refusal for {mode:o}, got {other:?}"),
            }
            assert!(writer.read().is_err(), "{mode:o}");
        }
        assert!(names_in(&real).is_empty(), "{:?}", names_in(&real));
    }

    // A file over 4 KiB is refused whole: nothing is written.
    #[test]
    fn test_write_refuses_a_file_over_4_kib() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        let mut big = sample();
        big.droplets = (0..200).map(|n| format!("droplet-number-{n:04}")).collect();
        match writer.write(&big) {
            Err(DropletError::WriteRefused { reason, .. }) => {
                assert!(reason.contains("4 KiB"), "{reason}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(!writer.path().exists());
    }

    // The reader refuses a link, a folder, another owner, a file over
    // 64 KiB and text that is not the file; it says nothing for no file.
    #[test]
    fn test_read_refuses_what_is_not_the_file() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        writer.write(&sample()).unwrap();
        let folder = dir.path().join("hyprnux-droplet");
        let path = writer.path();

        let other_owner = OperationWriter::new(folder.clone(), uid + 1);
        assert!(other_owner.read().is_err());

        fs::remove_file(&path).unwrap();
        assert_eq!(writer.read().unwrap(), None);

        fs::write(folder.join("target.json"), b"{}").unwrap();
        std::os::unix::fs::symlink(folder.join("target.json"), &path).unwrap();
        assert!(writer.read().is_err(), "a link");
        fs::remove_file(&path).unwrap();

        fs::create_dir(&path).unwrap();
        assert!(matches!(
            writer.read(),
            Err(DropletError::EngineFileRefused { .. })
        ));
        fs::remove_dir(&path).unwrap();

        fs::write(&path, vec![b' '; READ_MAX_BYTES as usize + 1]).unwrap();
        assert!(matches!(
            writer.read(),
            Err(DropletError::EngineFileRefused { .. })
        ));

        fs::write(&path, b"not json").unwrap();
        assert!(matches!(
            writer.read(),
            Err(DropletError::JsonSerialization(_))
        ));
    }

    // `op finish` closes a file that still runs as failed, interrupted, with
    // the time; a file that is closed, or no file, is left untouched.
    #[test]
    fn test_close_if_running_closes_only_a_running_file() {
        let (dir, uid) = bench();
        let writer = writer_in(&dir, uid);
        assert!(!writer.close_if_running().unwrap());
        assert!(!writer.path().exists());

        writer.write(&sample()).unwrap();
        assert!(writer.close_if_running().unwrap());
        let closed = writer.read().unwrap().unwrap();
        assert_eq!(closed.state, RunState::Failed);
        assert_eq!(closed.result, Some(Verdict::Interrupted));
        assert_eq!(closed.step, None);
        assert!(closed.finished_at.is_some());
        assert_eq!(closed.id, sample().id);
        assert_eq!(closed.droplets, sample().droplets);

        let before = fs::read(writer.path()).unwrap();
        assert!(!writer.close_if_running().unwrap());
        assert_eq!(fs::read(writer.path()).unwrap(), before);

        let mut done = sample();
        done.finish(Verdict::Ok);
        writer.write(&done).unwrap();
        let before = fs::read(writer.path()).unwrap();
        assert!(!writer.close_if_running().unwrap());
        assert_eq!(fs::read(writer.path()).unwrap(), before);
    }

    // The reason is French only when the LANG= line starts with `fr`, with
    // or without quotes; any other case, a missing file included, is English.
    #[test]
    fn test_inhibit_reason_follows_the_language() {
        assert_eq!(REASON_FR, "Modification des droplets en cours");
        assert_eq!(REASON_EN, "Changing hardware droplets");
        let (dir, _) = bench();
        let at = |text: &str| {
            let path = dir.path().join("locale.conf");
            fs::write(&path, text).unwrap();
            inhibit_reason(&path)
        };
        assert_eq!(at("LANG=fr_FR.UTF-8\n"), REASON_FR);
        assert_eq!(at("LANG=\"fr_CA.UTF-8\"\n"), REASON_FR);
        assert_eq!(at("LC_TIME=en_GB\nLANG='fr_BE'\n"), REASON_FR);
        assert_eq!(at("  LANG=fr_FR.UTF-8  \n"), REASON_FR);
        assert_eq!(at("LANG=en_US.UTF-8\n"), REASON_EN);
        assert_eq!(at("LANG=en_US.UTF-8\nLANG=fr_FR.UTF-8\n"), REASON_FR);
        assert_eq!(at("LANG=fr_FR.UTF-8\nLANG=en_US.UTF-8\n"), REASON_EN);
        assert_eq!(at("LANG=C\n"), REASON_EN);
        assert_eq!(at("LC_MESSAGES=fr_FR.UTF-8\n"), REASON_EN);
        assert_eq!(at("#LANG=fr_FR.UTF-8\n"), REASON_EN);
        assert_eq!(at(""), REASON_EN);
        assert_eq!(inhibit_reason(&dir.path().join("absent")), REASON_EN);
        // Only 4 KiB are read: a LANG line after them is not seen.
        let late = format!("{}\nLANG=fr_FR\n", "#".repeat(5000));
        assert_eq!(at(&late), REASON_EN);
    }

    // The inhibitor's command line is exactly the contract's: the program by
    // its path, these arguments, a cleared environment with two variables.
    #[test]
    fn test_inhibitor_command_line_is_fixed() {
        assert_eq!(SYSTEMD_INHIBIT, "/usr/bin/systemd-inhibit");
        assert_eq!(CAT, "/usr/bin/cat");
        let command = inhibitor_command(REASON_EN);
        assert_eq!(command.get_program(), SYSTEMD_INHIBIT);
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(
            args,
            [
                "--what=shutdown",
                "--mode=block",
                "--who=hyprnux-droplet",
                "--why=Changing hardware droplets",
                "/usr/bin/cat"
            ]
        );
        let mut envs: Vec<_> = command
            .get_envs()
            .map(|(key, value)| (key.to_str().unwrap(), value.and_then(|v| v.to_str())))
            .collect();
        envs.sort();
        assert_eq!(envs, [("LC_ALL", Some("C")), ("PATH", Some("/usr/bin"))]);
    }

    // The guard keeps the program running while it lives, ends it when
    // dropped (the pipe closes, the program stops, it is waited for).
    #[test]
    fn test_inhibitor_ends_its_child_when_dropped() {
        let mut command = Command::new(CAT);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let held = Inhibitor::hold(command).unwrap();
        let proc = format!("/proc/{}", held.child.id());
        assert!(Path::new(&proc).exists());
        drop(held);
        assert!(!Path::new(&proc).exists(), "the child was not waited for");
    }

    // An inhibitor that cannot start is an error for the caller to report.
    #[test]
    fn test_inhibitor_that_cannot_start_is_an_error() {
        let command = Command::new("/nonexistent/inhibitor");
        assert!(Inhibitor::hold(command).is_err());
    }

    fn pacman_noted(status: &str) -> DropletError {
        DropletError::PacmanFailed {
            action: "-S",
            status: status.to_string(),
            outcome: "added packages are removed, nothing is applied".to_string(),
        }
    }

    // The words a stopped pacman step says are still the ones read here.
    #[test]
    fn test_interruption_text_is_the_one_packages_writes() {
        let source = include_str!("packages.rs");
        assert!(
            source.contains(&format!("{{ended}}; signal {{signal}}{NOTED_MARK}\"")),
            "packages.rs no longer says `{NOTED_MARK}`"
        );
    }

    // A run is an interruption when pacman's status says a signal was noted,
    // whether it surfaces bare, rolled back, with the packages kept or as the
    // text of an incomplete undo; no other failure is one.
    #[test]
    fn test_is_interruption_reads_the_noted_signal() {
        let noted = "exit 1; signal 2 noted while it ran";
        assert!(is_interruption(&pacman_noted(noted)));
        assert!(!is_interruption(&pacman_noted("exit 1")));
        let left = DropletError::PackagesLeft {
            status: noted.to_string(),
            removal: "exit 1".to_string(),
            kept: Vec::new(),
        };
        assert!(is_interruption(&left));
        let rolled = DropletError::RolledBack {
            cause: Box::new(pacman_noted(noted)),
            outcome: "rolled back".to_string(),
            partial: true,
        };
        assert!(is_interruption(&rolled));
        let kept = DropletError::PackagesKept {
            droplet: "x".to_string(),
            cause: Box::new(pacman_noted(noted)),
            kept: "pkg".to_string(),
        };
        assert!(is_interruption(&kept));
        let undo = |left: &str| DropletError::UndoIncomplete {
            reverted: 1,
            total: 2,
            left: left.to_string(),
        };
        assert!(is_interruption(&undo(&kept.to_string())));
        assert!(!is_interruption(&undo("droplet 'x' stays applied")));
        assert!(!is_interruption(&DropletError::LockBusy));
        assert!(!is_interruption(&DropletError::InstallRefused("x".into())));
        let name = DropletName::new("x".to_string()).unwrap();
        assert!(!is_interruption(&DropletError::DropletNotFound(
            name.to_string()
        )));
    }
}

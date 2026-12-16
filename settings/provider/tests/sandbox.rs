//! The built provider, run as Settings runs it: the real binary in the
//! bubblewrap sandbox of the settings standard (`docs/standard/live-source.md`,
//! "The provider sandbox"), with one line written and its answer read before
//! the next. What breaks a provider only once it is shut in (its path, the
//! access to its folder, a library, what it writes to standard error, its exit
//! code) shows here and nowhere in the unit tests, which run it unshut.
//!
//! Where bubblewrap cannot make a sandbox (a Docker container refuses the user
//! namespace), each test says so on standard error with a line that starts
//! with `SKIP:` and passes without checking anything: run it on a machine that
//! can.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

/// The longest wait for an answer, and for the end of the program.
const LIMIT: Duration = Duration::from_secs(10);

/// The program as the build made it.
const PROGRAM: &str = env!("CARGO_BIN_EXE_settings-provider");

/// The first arguments of bubblewrap: the namespaces, the capabilities and
/// the environment, up to the variables that hold a value of the run.
const LEAD: &[&str] = &[
    "--unshare-all",
    "--unshare-user",
    "--disable-userns",
    "--die-with-parent",
    "--new-session",
    "--cap-drop",
    "ALL",
    "--clearenv",
    "--setenv",
    "PATH",
    "/usr/bin",
    "--setenv",
    "LANG",
    "C.UTF-8",
    "--setenv",
    "HYPRNUX_PROVIDER_PROTOCOL",
    "1",
    "--setenv",
    "XDG_RUNTIME_DIR",
];

/// The arguments between the runtime folder and the folder the provider reads.
const MOUNTS: &[&str] = &[
    "--setenv",
    "XDG_CACHE_HOME",
    "/cache",
    "--ro-bind",
    "/usr",
    "/usr",
    "--symlink",
    "usr/lib",
    "/lib",
    "--symlink",
    "usr/lib",
    "/lib64",
    "--symlink",
    "usr/bin",
    "/bin",
    "--dev",
    "/dev",
    "--proc",
    "/proc",
    "--tmpfs",
    "/cache",
    "--perms",
    "0700",
    "--dir",
];

/// The sandbox of the probe: the least that needs the user namespace.
const PROBE: &[&str] = &[
    "--unshare-all",
    "--unshare-user",
    "--ro-bind",
    "/usr",
    "/usr",
    "--symlink",
    "usr/lib",
    "/lib64",
    "--symlink",
    "usr/lib",
    "/lib",
    "--",
    "/usr/bin/true",
];

/// Why no sandbox can be made here, `None` when one can. Any failure but a
/// missing bubblewrap or a refused probe is not a reason to skip.
fn sandbox_refusal() -> Option<String> {
    let probe = Command::new("bwrap")
        .args(PROBE)
        .stdin(Stdio::null())
        .output();
    match probe {
        Ok(done) if done.status.success() => None,
        Ok(done) => Some(format!(
            "{}: {}",
            done.status,
            String::from_utf8_lossy(&done.stderr).trim()
        )),
        Err(fault) if fault.kind() == ErrorKind::NotFound => Some("bwrap is missing".to_string()),
        Err(fault) => panic!("bwrap cannot be started: {fault}"),
    }
}

/// Whether the test goes on: when it does not, the line that says why is
/// written to standard error itself, past the capture of the test harness.
fn sandbox_available() -> bool {
    let Some(reason) = sandbox_refusal() else {
        return true;
    };
    let line = format!("SKIP: bubblewrap can't make a sandbox here: {reason}\n");
    let _ = std::io::stderr().write_all(line.as_bytes());
    false
}

/// The user id of this process.
fn current_uid() -> u32 {
    let status = std::fs::read_to_string("/proc/self/status")
        .expect("the status of the process can be read");
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|ids| ids.split_whitespace().next())
        .and_then(|id| id.parse().ok())
        .expect("the status of the process names its user id")
}

/// The arguments of bubblewrap, the folder `dir` bound as the folder root
/// writes.
fn bwrap_args(dir: &Path) -> Vec<String> {
    let uid = current_uid();
    let mut args: Vec<String> = LEAD.iter().map(|word| word.to_string()).collect();
    args.push(format!("/run/user/{uid}"));
    args.extend(MOUNTS.iter().map(|word| word.to_string()));
    args.push(format!("/run/user/{uid}"));
    args.push("--ro-bind".to_string());
    args.push(dir.to_string_lossy().into_owned());
    args.push("/run/org.hyprnux.droplet".to_string());
    args.extend(["--ro-bind", PROGRAM, "/app/program"].map(String::from));
    args.extend(["--remount-ro", "/", "--chdir", "/"].map(String::from));
    args.extend(["--", "/app/program"].map(String::from));
    args
}

/// A folder of its own to this test, empty, under the target folder.
fn fresh_folder(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("sandbox-{test}"));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).expect("the folder of an earlier run can be removed");
    }
    std::fs::create_dir_all(&dir).expect("the folder of the test can be made");
    dir
}

/// What root would have written: one device and one droplet that fits it,
/// and an operation that ended well (schema 1 of `docs/SETTINGS-CONTRACT.md`).
fn write_state(dir: &Path) {
    let inventory = json!({
        "schema": 1, "edition": "community", "resolution_error": false,
        "machine": {"vendor": "Example Vendor", "model": "21XX0000"},
        "devices": [{
            "id": "usb:3-4", "family": "fingerprint", "name": "Example Reader",
            "bus": "usb", "hw_id": "27c6:5110", "driver": "libfprint",
            "state": "available", "droplet": "fingerprint-reader",
            "droplet_state": "available"
        }],
        "droplets": [{
            "name": "fingerprint-reader", "state": "available", "family": "fingerprint",
            "source": "system", "shipped": true, "withdrawn": null,
            "catalog_unavailable": false,
            "description": "Fingerprint reader: fprintd", "blocked": [],
            "editions": ["community", "pro", "enterprise"],
            "targets": [], "device_ids": ["usb:3-4"], "requires": [], "required_by": [],
            "changes": {"packages": ["fprintd"], "files": [], "patches": []}
        }],
        "last_run": null
    });
    let operation = json!({
        "schema": 1, "id": "0123456789abcdef0123456789abcdef", "verb": "install",
        "name": "fingerprint-reader", "state": "done", "step": null,
        "progress": {"done": 1, "total": 1}, "droplets": ["fingerprint-reader"],
        "pid": 4242, "started_at": "2026-12-07T09:30:00Z",
        "finished_at": "2026-12-07T09:31:00Z", "result": "ok"
    });
    for (name, value) in [("inventory.json", inventory), ("operation.json", operation)] {
        std::fs::write(dir.join(name), format!("{value}\n"))
            .expect("the state file of the test can be written");
    }
}

/// The provider running in the sandbox, spoken to a line at a time.
struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    answers: Receiver<String>,
    errors: Receiver<String>,
}

impl Session {
    /// Starts the program in the sandbox over the folder `dir`.
    fn start(dir: &Path) -> Self {
        let mut child = Command::new("bwrap")
            .args(bwrap_args(dir))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("bwrap can be started");
        let stdin = child
            .stdin
            .take()
            .expect("the input of the program is piped");
        let stdout = child
            .stdout
            .take()
            .expect("the output of the program is piped");
        let mut stderr = child
            .stderr
            .take()
            .expect("the errors of the program are piped");
        // Both are read in threads of their own, so that a wait for an
        // answer ends when the time does, not when the program does.
        let (send_answer, answers) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if send_answer.send(line).is_err() {
                    break;
                }
            }
        });
        let (send_errors, errors) = mpsc::channel();
        thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            let _ = send_errors.send(text);
        });
        Self {
            child,
            stdin: Some(stdin),
            answers,
            errors,
        }
    }

    /// What the program wrote to standard error, for a failure message.
    fn complaint(&self) -> String {
        self.errors
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|_| "(not read)".to_string())
    }

    /// Stops the program and fails the test with `why` and what it said.
    fn fail(&mut self, why: &str) -> ! {
        let _ = self.child.kill();
        let _ = self.child.wait();
        panic!("{why}; standard error: {:?}", self.complaint());
    }

    /// Writes `request` as one line and reads one line back: the answer.
    fn ask(&mut self, request: &Value) -> Value {
        let line = format!("{request}\n");
        let written = match self.stdin.as_mut() {
            Some(stdin) => stdin
                .write_all(line.as_bytes())
                .and_then(|()| stdin.flush()),
            None => Err(ErrorKind::BrokenPipe.into()),
        };
        if let Err(fault) = written {
            self.fail(&format!("the request cannot be written: {fault}"));
        }
        let answer = match self.answers.recv_timeout(LIMIT) {
            Ok(answer) => answer,
            Err(RecvTimeoutError::Timeout) => self.fail("no answer in time"),
            Err(RecvTimeoutError::Disconnected) => self.fail("the output closed with no answer"),
        };
        match serde_json::from_str(&answer) {
            Ok(value) => value,
            Err(fault) => self.fail(&format!("{answer:?} is not JSON: {fault}")),
        }
    }

    /// Closes the input and waits for the end of the program: its status and
    /// what it wrote to standard error.
    fn finish(mut self) -> (ExitStatus, String) {
        self.stdin = None;
        // Standard error closes when the program ends: no polling, the wait
        // is on that end, bounded by the limit.
        let Ok(errors) = self.errors.recv_timeout(LIMIT) else {
            self.fail("the program did not end once its input closed");
        };
        match self.child.wait() {
            Ok(status) => (status, errors),
            Err(fault) => self.fail(&format!("the program cannot be waited for: {fault}")),
        }
    }
}

/// Whether `list` is an array that holds the text `word`.
fn names(list: &Value, word: &str) -> bool {
    list.as_array()
        .is_some_and(|items| items.iter().any(|item| item == word))
}

/// One batch as Settings makes it, for `page`, then the end of the program.
/// `list` is the list of rows the page shows.
fn serve_page(test: &str, page: &str, list: &str) {
    if !sandbox_available() {
        return;
    }
    let dir = fresh_folder(test);
    write_state(&dir);
    let mut session = Session::start(&dir);

    let hello = session.ask(&json!({
        "hyprnuxProvider": 1, "id": 0, "op": "hello",
        "params": {"capabilities": ["live@1"], "engine": "test", "protocols": [1]}
    }));
    assert_eq!(
        hello["id"],
        json!(0),
        "the answer is not the hello's: {hello}"
    );
    let result = &hello["result"];
    assert_eq!(result["protocol"], json!(1), "hello: {hello}");
    assert!(names(&result["capabilities"], "live@1"), "hello: {hello}");
    assert!(names(&result["ops"], "snapshot"), "hello: {hello}");

    let answer = session.ask(&json!({
        "hyprnuxProvider": 1, "id": 1, "op": "snapshot",
        "params": {"language": "fr", "page": page}
    }));
    assert_eq!(
        answer["id"],
        json!(1),
        "the answer is not the snapshot's: {answer}"
    );
    let result = &answer["result"];
    assert!(result.is_object(), "the snapshot has no result: {answer}");
    assert_eq!(
        result["values"]["available"],
        json!(true),
        "the inventory was not read in the sandbox: {answer}"
    );
    let rows = result["lists"][list]["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("the snapshot has no list {list:?}: {answer}"));
    assert!(!rows.is_empty(), "the list {list:?} is empty: {answer}");

    let (status, errors) = session.finish();
    assert!(status.success(), "the program ended with {status}");
    assert_eq!(errors, "", "the program wrote to standard error");
}

#[test]
fn the_detected_page_is_served_inside_the_sandbox() {
    serve_page("detected", "droplets-detected", "devices");
}

#[test]
fn the_compatible_page_is_served_inside_the_sandbox() {
    serve_page("compatible", "droplets-compatible", "droplets");
}

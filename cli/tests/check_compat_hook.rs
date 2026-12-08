//! pacman's hook runs `check-compat --quiet` while a run
//! holds the lock. check-compat never takes the lock (the source test
//! `test_lock_taken_by_writing_runs_never_by_check_compat`); here the
//! built binary, started as the hook starts it (pacman's environment,
//! folder `/`, no input), ends with rc 0 and prints nothing when no droplet
//! is applied. Run as root, it also writes the compatibility report, an empty
//! one, which is what the hook does on every machine.

use std::process::{Command, Stdio};

#[test]
fn test_check_compat_as_the_hook_runs_it() {
    let output = Command::new(env!("CARGO_BIN_EXE_hyprnux-droplet"))
        .args(["check-compat", "--quiet"])
        .env_clear()
        .env("PATH", "/usr/bin")
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.status);
    assert!(output.stdout.is_empty(), "{:?}", output.stdout);
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
}

//! Scratch folders for the unit tests of this crate.
//!
//! They live in `<target>/test-tmp`: never in /tmp, never in the source
//! tree, which is read-only when the package is built for release.

use std::path::{Path, PathBuf};
use tempfile::TempDir;

const HINT: &str = "set CARGO_TARGET_DIR to an absolute writable folder";

/// The build's target folder: `CARGO_TARGET_DIR` when it is set to an
/// absolute path, else the folder that holds `<profile>/deps/<test binary>`.
fn target_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from) {
        if dir.is_absolute() {
            return dir;
        }
    }
    let exe = std::env::current_exe()
        .unwrap_or_else(|e| panic!("test-tmp: no path for the test binary ({e}); {HINT}"));
    exe.parent()
        .filter(|deps| deps.file_name().is_some_and(|name| name == "deps"))
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| {
            panic!(
                "test-tmp: {} is not in <target>/<profile>/deps/; {HINT}",
                exe.display()
            )
        })
}

/// A new folder of its own for one test, removed when dropped.
pub(crate) fn scratch(prefix: &str) -> TempDir {
    let base = target_dir().join("test-tmp");
    std::fs::create_dir_all(&base)
        .unwrap_or_else(|e| panic!("test-tmp: cannot create {}: {e}; {HINT}", base.display()));
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(&base)
        .unwrap_or_else(|e| panic!("test-tmp: no folder in {}: {e}; {HINT}", base.display()))
}

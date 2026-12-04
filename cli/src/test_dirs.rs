//! Scratch folders for the unit tests of this binary.
//!
//! They live in `<target>/test-tmp`: never in /tmp, never in the source
//! tree, which is read-only when the package is built for release. Same
//! rule as `core/src/test_dirs.rs`; this crate has no `tempfile`, so the
//! folder is made and removed here.

use std::fs::DirBuilder;
use std::ops::Deref;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const HINT: &str = "set CARGO_TARGET_DIR to an absolute writable folder";

/// Folders made by this test binary so far: part of each new name.
static MADE: AtomicU64 = AtomicU64::new(0);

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

/// A folder of its own for one test, removed when dropped.
pub(crate) struct Scratch(PathBuf);

impl Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Links inside are removed, never followed.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A new folder of its own for one test, mode 0700, removed when dropped.
/// It is made with `create`, not `create_all`: a name already taken fails.
pub(crate) fn scratch(prefix: &str) -> Scratch {
    let base = target_dir().join("test-tmp");
    std::fs::create_dir_all(&base)
        .unwrap_or_else(|e| panic!("test-tmp: cannot create {}: {e}; {HINT}", base.display()));
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let made = MADE.fetch_add(1, Ordering::Relaxed);
    let dir = base.join(format!("{prefix}{}-{made}-{nanos}", std::process::id()));
    DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .unwrap_or_else(|e| panic!("test-tmp: no folder in {}: {e}; {HINT}", base.display()));
    Scratch(dir)
}

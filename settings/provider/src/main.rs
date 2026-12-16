//! The live provider (`live@1`, the settings standard's
//! `docs/standard/live-source.md`) of the Droplets pages of Settings:
//! `/usr/lib/hyprnux-droplet/settings-provider`.
//!
//! Settings starts it as the person, in its sandbox, for one batch
//! (`hello`, then `snapshot`), when a page is shown and when the folder it
//! follows changes. It reads two files of `/run/org.hyprnux.droplet`, which
//! root writes (`docs/SETTINGS-CONTRACT.md` of the package): the inventory
//! (`inventory.json`: the machine, its devices and its droplets) and the
//! operation file (`operation.json`: the change in progress, or the last
//! one). It shows their words as the pages' keys and names that folder in
//! `watch`. It reads no `/sys`, no `/etc`, no `/var`, no bus, and the one
//! action it answers, `copy-report`, only reads and hands Settings a line to
//! copy.
//!
//! It runs nothing and is never root. Installing, removing and undoing are
//! declared actions of the page: Settings runs them, once the person
//! confirmed, through the privileged helper of the package
//! (`pkexec /usr/lib/hyprnux-droplet/settings-helper`). This program only
//! says which of them each row offers.
//!
//! Nothing here needs Settings: the package works with no Settings
//! installed, and this program is not run without it.

mod inventory;
mod operation;
mod read;
mod report;
mod text;
mod view;

#[cfg(test)]
mod pages_tests;
#[cfg(test)]
mod tests;

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use hyprnux_settings_provider::{
    serve_live, Done, Invoke, LiveCode, LiveError, LiveHandler, Snapshot,
};

/// The one action the provider answers: the report of the detected
/// hardware, for the clipboard.
pub const ACTION_COPY_REPORT: &str = "copy-report";

/// The provider: the folder it reads, a parameter so that the tests read
/// their own.
struct Provider {
    dir: PathBuf,
}

impl Provider {
    /// The report of the hardware as a copy, and the notice that shows it.
    fn copy_report(&self) -> Result<Done, LiveError> {
        let Some(inventory) = inventory::read(&self.dir) else {
            return Err(
                LiveError::new(LiveCode::Internal, "the inventory cannot be read")
                    .with_key(text::UNREADABLE.0),
            );
        };
        let line = report::build(&inventory);
        let notice = text::say_with(
            text::COPIED_KEY,
            text::COPIED_EN,
            &[("report", line.as_str())],
        );
        Ok(Done {
            notice: Some(notice),
            copy: Some(line),
            ..Done::default()
        })
    }
}

impl LiveHandler for Provider {
    fn snapshot(&mut self, page: &str, _language: &str) -> Result<Snapshot, LiveError> {
        let inventory = inventory::read(&self.dir);
        let operation = operation::read(&self.dir);
        let mut snapshot = Snapshot {
            watch: vec![self.dir.to_string_lossy().into_owned()],
            ..Snapshot::default()
        };
        view::fill(&mut snapshot, page, inventory.as_ref(), operation.as_ref());
        Ok(snapshot)
    }

    fn invoke(&mut self, call: &Invoke) -> Result<Done, LiveError> {
        match call.action.as_str() {
            ACTION_COPY_REPORT => self.copy_report(),
            other => Err(LiveError::new(
                LiveCode::ActionUnknown,
                format!("no live action {other:?}: the changes are declared page actions"),
            )),
        }
    }
}

fn main() -> ExitCode {
    let mut provider = Provider {
        dir: PathBuf::from(read::DIR),
    };
    let served = serve_live(
        io::stdin().lock(),
        io::stdout().lock(),
        "hyprnux-droplet",
        env!("CARGO_PKG_VERSION"),
        &mut provider,
    );
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(fault) => {
            eprintln!("hyprnux-droplet-settings-provider: {fault}");
            ExitCode::FAILURE
        }
    }
}

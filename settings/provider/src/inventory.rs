//! What root wrote in `inventory.json` (schema 1 of
//! `docs/SETTINGS-CONTRACT.md`, sections 3 and 6) and what the pages read
//! of it.
//!
//! Only the keys the pages use are read; the others are ignored, as the
//! contract allows the engine to add keys without a new schema. Every
//! closed list has a catch-all variant that applies the contract's fallback
//! (section 2), so an unknown word never makes the whole file fail. A file
//! that is missing, too large, a link, not JSON, of another `schema` or of
//! another shape is "the hardware could not be read", never a crash and
//! never a guess.

use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use crate::read::{read_file, INVENTORY_FILE, INVENTORY_MAX};

/// The family of a device or a droplet. Unknown reads as no family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Family {
    Camera,
    Infrared,
    Fingerprint,
    Graphics,
    Wifi,
    Audio,
    #[serde(other)]
    Unknown,
}

impl Family {
    /// The word of the contract, `None` for a family not in the list.
    pub fn word(self) -> Option<&'static str> {
        match self {
            Self::Camera => Some("camera"),
            Self::Infrared => Some("infrared"),
            Self::Fingerprint => Some("fingerprint"),
            Self::Graphics => Some("graphics"),
            Self::Wifi => Some("wifi"),
            Self::Audio => Some("audio"),
            Self::Unknown => None,
        }
    }
}

/// `devices[].state`. Unknown reads as `unsupported`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceState {
    Applied,
    Available,
    KernelDriver,
    #[serde(other)]
    Unsupported,
}

impl DeviceState {
    /// The word of the contract.
    pub fn word(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Available => "available",
            Self::KernelDriver => "kernel_driver",
            Self::Unsupported => "unsupported",
        }
    }
}

/// `droplets[].state`. Unknown reads as unavailable, with no action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropletState {
    Partial,
    Applied,
    Available,
    Blocked,
    OtherEdition,
    #[serde(other)]
    Unknown,
}

/// `droplets[].source`. Unknown reads as `local`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    System,
    Catalog,
    #[default]
    #[serde(other)]
    Local,
}

/// `droplets[].blocked[]`. Unknown reads as "blocked for another reason".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Blocked {
    KernelTooOld,
    NoBootKernel,
    KernelsUnreadable,
    ModuleIndexUnreadable,
    ModuleMasked,
    ModuleMissing,
    ExternalModule,
    PackagePresent,
    PackagesUnreadable,
    SystemUpdateNeeded,
    Withdrawn,
    RequiresWithdrawn,
    CatalogUnresolvable,
    NeedsNewerEngine,
    #[serde(other)]
    Unknown,
}

/// `droplets[].compat[]`. Unknown is not repairable, with a generic text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Compat {
    ModuleNotBuilt,
    KernelSeriesNotCovered,
    KernelTooOld,
    NoBootKernel,
    KernelsUnreadable,
    ModuleIndexUnreadable,
    ModuleMasked,
    ModuleMissing,
    ExternalModule,
    #[serde(other)]
    Unknown,
}

/// `last_run.reason`. Unknown reads as `other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LastReason {
    Nothing,
    LastWasRemove,
    LastWasResume,
    LegacyEntry,
    #[serde(other)]
    Other,
}

/// The model of the computer, each text as the firmware gave it.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Machine {
    #[serde(default)]
    pub vendor: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub family: Option<String>,
}

/// One device of `devices[]`.
#[derive(Debug, Clone, Deserialize)]
pub struct Device {
    pub id: String,
    #[serde(default)]
    pub family: Option<Family>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub hw_id: String,
    pub state: DeviceState,
}

/// One droplet of `droplets[]`.
#[derive(Debug, Clone, Deserialize)]
pub struct Droplet {
    pub name: String,
    pub state: DropletState,
    #[serde(default)]
    pub source: Source,
    #[serde(default = "shipped_by_default")]
    pub shipped: bool,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub blocked: Vec<Blocked>,
    #[serde(default)]
    pub compat: Vec<Compat>,
    #[serde(default)]
    pub required_by: Vec<String>,
}

fn shipped_by_default() -> bool {
    true
}

/// `last_run`: the run `undo` would revert.
#[derive(Debug, Clone, Deserialize)]
pub struct LastRun {
    #[serde(default)]
    pub at: String,
    #[serde(default)]
    pub droplets: Vec<String>,
    #[serde(default)]
    pub undoable: bool,
    #[serde(default)]
    pub reason: Option<LastReason>,
}

/// The inventory.
#[derive(Debug, Clone, Deserialize)]
pub struct Inventory {
    #[serde(default)]
    pub edition: String,
    #[serde(default)]
    pub resolution_error: bool,
    #[serde(default)]
    pub machine: Machine,
    #[serde(default)]
    pub devices: Vec<Device>,
    #[serde(default)]
    pub droplets: Vec<Droplet>,
    #[serde(default)]
    pub last_run: Option<LastRun>,
}

/// The inventory `bytes` hold, or `None` when they are not schema 1 of
/// this shape.
pub fn parse(bytes: &[u8]) -> Option<Inventory> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    if value.get("schema").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    serde_json::from_value(value).ok()
}

/// The inventory in `dir`, or `None` when it cannot be read.
pub fn read(dir: &Path) -> Option<Inventory> {
    let bytes = read_file(dir, INVENTORY_FILE, INVENTORY_MAX).ok()?;
    parse(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse_json(value: &Value) -> Option<Inventory> {
        parse(value.to_string().as_bytes())
    }

    #[test]
    fn a_minimal_inventory_reads() {
        let inventory = parse_json(&json!({"schema": 1})).unwrap();
        assert!(inventory.devices.is_empty() && inventory.droplets.is_empty());
        assert!(inventory.last_run.is_none());
    }

    #[test]
    fn another_schema_or_shape_is_not_read() {
        assert!(parse_json(&json!({"schema": 2})).is_none());
        assert!(parse_json(&json!({"schema": "1"})).is_none());
        assert!(parse_json(&json!({})).is_none());
        assert!(parse_json(&json!([])).is_none());
        assert!(parse_json(&json!({"schema": 1, "devices": "none"})).is_none());
        assert!(parse(b"not json").is_none());
        assert!(parse(b"").is_none());
    }

    #[test]
    fn every_closed_list_has_its_fallback() {
        let inventory = parse_json(&json!({
            "schema": 1,
            "devices": [
                {"id": "pci:1", "family": "teleporter", "state": "haunted"},
                {"id": "pci:2", "family": null, "state": "applied"}
            ],
            "droplets": [{
                "name": "x", "state": "exploded", "source": "cloud",
                "family": "teleporter",
                "blocked": ["no_such_code", "kernel_too_old"],
                "compat": ["no_such_code", "module_not_built"]
            }],
            "last_run": {"at": "", "droplets": [], "undoable": false, "reason": "new_reason"}
        }))
        .unwrap();
        assert_eq!(inventory.devices[0].family, Some(Family::Unknown));
        assert_eq!(inventory.devices[0].family.and_then(Family::word), None);
        assert_eq!(inventory.devices[0].state, DeviceState::Unsupported);
        assert_eq!(inventory.devices[1].family, None);
        let droplet = &inventory.droplets[0];
        assert_eq!(droplet.state, DropletState::Unknown);
        assert_eq!(droplet.source, Source::Local);
        assert_eq!(droplet.blocked, [Blocked::Unknown, Blocked::KernelTooOld]);
        assert_eq!(droplet.compat, [Compat::Unknown, Compat::ModuleNotBuilt]);
        let run = inventory.last_run.unwrap();
        assert_eq!(run.reason, Some(LastReason::Other));
    }

    #[test]
    fn a_missing_source_reads_as_local_and_a_missing_compat_as_none() {
        let inventory = parse_json(&json!({
            "schema": 1,
            "droplets": [{"name": "x", "state": "available"}]
        }))
        .unwrap();
        let droplet = &inventory.droplets[0];
        assert_eq!(droplet.source, Source::Local);
        assert!(droplet.compat.is_empty() && droplet.blocked.is_empty());
        assert!(droplet.shipped);
    }

    #[test]
    fn keys_the_pages_do_not_use_are_ignored() {
        let inventory = parse_json(&json!({
            "schema": 1, "added_later": [1, 2],
            "catalog": {"state": "verified"},
            "devices": [{"id": "usb:1", "state": "applied", "bus": "usb", "extra": true}]
        }))
        .unwrap();
        assert_eq!(inventory.devices.len(), 1);
    }

    #[test]
    fn the_known_words_read_as_themselves() {
        for (word, state) in [
            ("applied", DeviceState::Applied),
            ("available", DeviceState::Available),
            ("kernel_driver", DeviceState::KernelDriver),
            ("unsupported", DeviceState::Unsupported),
        ] {
            let inventory = parse_json(&json!({
                "schema": 1, "devices": [{"id": "a", "state": word}]
            }))
            .unwrap();
            assert_eq!(inventory.devices[0].state, state);
            assert_eq!(state.word(), word);
        }
    }
}

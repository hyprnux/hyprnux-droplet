//! What the two pages show of the inventory and of the operation file: the
//! scalar values and the lists of a snapshot.
//!
//! - `droplets-detected` binds `machine.*` and the `devices` list, and
//!   asks for the report through the action `copy-report`;
//! - `droplets-compatible` binds the `droplets` list (rows in four groups:
//!   `repair`, `applied`, `available`, `unavailable`), the `lastRun` list
//!   (the row that offers undo) and the `operation.*` values.
//!
//! Every word of a closed list of the contract is read with its fallback
//! (see `inventory.rs`). Every text is a key of the pages' catalogs with its
//! English fallback; a text the engine gives (a name, a description) is
//! cleaned and bounded before it is shown. The rows name the declared
//! actions of the page with an `@`: `@install`, `@retry`, `@remove` and
//! `@undo`. The provider runs none of them: Settings runs them, through the
//! privileged helper, once the person confirmed.

use std::collections::BTreeSet;

use hyprnux_settings_provider::live::MAX_ROWS;
use hyprnux_settings_provider::{Offer, Row, RowState, Snapshot, Text};
use serde_json::json;

use crate::inventory::{
    Blocked, Compat, Droplet, DropletState, Family, Inventory, LastReason, LastRun, Source,
};
use crate::operation::{OpResult, Operation, Verb};
use crate::text::{self, clean, say, say_with, valid_name, Say};

/// The page of the detected hardware.
pub const PAGE_DETECTED: &str = "droplets-detected";
/// The page of the compatible droplets.
pub const PAGE_COMPATIBLE: &str = "droplets-compatible";

/// The group of the droplets to repair, at the head of the page.
const GROUP_REPAIR: &str = "repair";
/// The group of the droplets that are applied.
const GROUP_APPLIED: &str = "applied";
/// The group of the droplets that can be installed.
const GROUP_AVAILABLE: &str = "available";
/// The group of the droplets that cannot, with their reason.
const GROUP_UNAVAILABLE: &str = "unavailable";

/// The action that installs, and that finishes a `partial` one.
pub const ACTION_INSTALL: &str = "@install";
/// The same program as `@install`, under the label "Try again".
pub const ACTION_RETRY: &str = "@retry";
/// The action that removes.
pub const ACTION_REMOVE: &str = "@remove";
/// The action that reverts the last run.
pub const ACTION_UNDO: &str = "@undo";

/// The longest name or title kept, in bytes.
const TITLE_MAX: usize = 120;
/// The longest description kept as a fallback, in bytes (a text holds 512).
const ABOUT_MAX: usize = 400;

/// What the rows need to know of the world beyond their own droplet.
struct Context {
    /// An operation runs: no other can start.
    running: bool,
    /// The droplets the running operation handles.
    handled: BTreeSet<String>,
}

impl Context {
    fn new(operation: Option<&Operation>) -> Self {
        let running = operation.is_some_and(Operation::running);
        let handled: BTreeSet<String> = match operation {
            Some(op) if running => op.droplets.iter().cloned().collect(),
            _ => BTreeSet::new(),
        };
        Self { running, handled }
    }

    /// The offer of an action: pressable, unless an operation runs.
    fn offer(&self) -> Offer {
        if self.running {
            Offer::Disabled(say(text::BUSY))
        } else {
            Offer::Enabled
        }
    }
}

/// Fills `snapshot` for `page`: the values every page reads, and the lists
/// of the page asked for (both, for a page this program does not know).
pub fn fill(
    snapshot: &mut Snapshot,
    page: &str,
    inventory: Option<&Inventory>,
    operation: Option<&Operation>,
) {
    snapshot
        .values
        .insert("available".to_string(), json!(inventory.is_some()));
    operation_values(snapshot, operation);
    let model = inventory.and_then(machine_model);
    snapshot
        .values
        .insert("machine.known".to_string(), json!(model.is_some()));
    snapshot
        .values
        .insert("machine.model".to_string(), json!(model));
    let Some(inventory) = inventory else {
        return;
    };
    if page != PAGE_COMPATIBLE {
        snapshot
            .lists
            .insert("devices".to_string(), device_rows(inventory));
    }
    if page != PAGE_DETECTED {
        let context = Context::new(operation);
        snapshot
            .lists
            .insert("droplets".to_string(), droplet_rows(inventory, &context));
        snapshot.lists.insert(
            "lastRun".to_string(),
            last_run_rows(inventory.last_run.as_ref(), &context),
        );
    }
}

/// The name of the computer the page shows: its product line, else its
/// version (the name printed on the box), else its model.
fn machine_model(inventory: &Inventory) -> Option<String> {
    let machine = &inventory.machine;
    [&machine.family, &machine.version, &machine.model]
        .into_iter()
        .flatten()
        .map(|text| clean(text, TITLE_MAX))
        .find(|text| !text.is_empty())
}

/// The `operation.*` values: whether an operation runs, whether one ended
/// in a way worth saying, and what the ring and its sentence show.
fn operation_values(snapshot: &mut Snapshot, operation: Option<&Operation>) {
    let running = operation.is_some_and(Operation::running);
    let failure = operation.and_then(Operation::failure);
    let progress = operation.and_then(|op| op.progress).unwrap_or_default();
    let tone = match failure {
        _ if running => "active",
        Some(OpResult::Partial) => "retry",
        Some(_) => "error",
        None => "active",
    };
    // A verb this program does not know has no step sentence: the page
    // says only that an operation is in progress.
    let step = operation
        .filter(|op| running && op.verb != Verb::Unknown)
        .and_then(|op| op.step)
        .and_then(|step| step.code());
    let result = failure.map(|result| match result {
        OpResult::Partial => "partial",
        OpResult::Interrupted => "interrupted",
        OpResult::Refused => "refused",
        OpResult::Busy => "busy",
        OpResult::Ok | OpResult::NotApplicable | OpResult::Failed => "failed",
    });
    let values = &mut snapshot.values;
    values.insert("operation.running".to_string(), json!(running));
    values.insert(
        "operation.finished".to_string(),
        json!(!running && failure.is_some()),
    );
    values.insert("operation.done".to_string(), json!(progress.done));
    values.insert("operation.total".to_string(), json!(progress.total));
    values.insert("operation.tone".to_string(), json!(tone));
    values.insert("operation.step".to_string(), json!(step));
    values.insert("operation.result".to_string(), json!(result));
}

// -- the detected hardware ---------------------------------------------

/// The text of a family, under the name of a device.
fn family_text(family: Family) -> Option<Text> {
    let (word, english) = match family {
        Family::Camera => ("camera", "Camera"),
        Family::Infrared => ("infrared", "Infrared sensor"),
        Family::Fingerprint => ("fingerprint", "Fingerprint reader"),
        Family::Graphics => ("graphics", "Graphics card"),
        Family::Wifi => ("wifi", "Wi-Fi"),
        Family::Audio => ("audio", "Sound"),
        Family::Unknown => return None,
    };
    Some(Text::key(format!("droplet.family.{word}"), english))
}

/// A row id that is unique in its list: `wanted` cleaned, or a numbered
/// one when it is empty or taken.
fn unique_id(wanted: &str, number: usize, seen: &mut BTreeSet<String>) -> String {
    let mut id = clean(wanted, 100);
    if id.is_empty() {
        id = format!("row-{number}");
    }
    while !seen.insert(id.clone()) {
        id = format!("{id}-{number}");
    }
    id
}

/// One row for each device, in the engine's order: its name, its family
/// under it, and its state as the facet `state` (the page draws the label).
fn device_rows(inventory: &Inventory) -> Vec<Row> {
    let mut seen = BTreeSet::new();
    let mut rows = Vec::new();
    for (number, device) in inventory.devices.iter().enumerate().take(MAX_ROWS) {
        let id = unique_id(&device.id, number, &mut seen);
        let name = clean(&device.name, TITLE_MAX);
        let title = if !name.is_empty() {
            name
        } else {
            let hw_id = clean(&device.hw_id, TITLE_MAX);
            if hw_id.is_empty() {
                id.clone()
            } else {
                hw_id
            }
        };
        let mut row = Row::new(id, Text::literal(title));
        row.subtitle = device.family.and_then(family_text);
        row.fields
            .insert("state".to_string(), json!(device.state.word()));
        if let Some(word) = device.family.and_then(Family::word) {
            row.fields.insert("family".to_string(), json!(word));
        }
        rows.push(row);
    }
    rows
}

// -- the droplets -------------------------------------------------------

/// What a droplet's row shows and offers.
struct Plan {
    group: &'static str,
    /// The facet `state` the page turns into a label; the group's own name
    /// when the group says it all.
    tag: Option<&'static str>,
    subtitle: Option<Text>,
    offers: Vec<(&'static str, Offer)>,
    /// Why the row is dimmed, with no action.
    disabled: Option<Text>,
}

/// What the compat codes of an applied droplet make of it.
enum Verdict {
    /// No code: it works.
    Works,
    /// Every code can be repaired by installing again.
    Repairable,
    /// Not working, with no button: the sentence that says why.
    NotWorking(Say),
}

/// The most serious code wins: one that cannot be repaired comes before
/// the ones that can, and a code this program does not know cannot.
fn verdict(codes: &[Compat]) -> Verdict {
    if codes.is_empty() {
        return Verdict::Works;
    }
    match codes.iter().find(|code| **code != Compat::ModuleNotBuilt) {
        None => Verdict::Repairable,
        Some(Compat::KernelTooOld) => Verdict::NotWorking(text::COMPAT_TOO_OLD),
        Some(Compat::KernelSeriesNotCovered) => Verdict::NotWorking(text::COMPAT_NOT_COVERED),
        Some(_) => Verdict::NotWorking(text::COMPAT_OTHER),
    }
}

/// Why a blocked droplet is dimmed: the first code the checks found, in
/// the words of its family; a code this program does not know is "blocked
/// for another reason".
fn blocked_reason(codes: &[Blocked]) -> Say {
    match codes.first() {
        Some(Blocked::KernelTooOld) => text::COMPAT_TOO_OLD,
        Some(
            Blocked::NoBootKernel
            | Blocked::KernelsUnreadable
            | Blocked::ModuleIndexUnreadable
            | Blocked::ModuleMasked
            | Blocked::ModuleMissing
            | Blocked::ExternalModule,
        ) => text::BLOCKED_KERNEL,
        Some(Blocked::PackagePresent) => text::BLOCKED_PACKAGE,
        Some(Blocked::SystemUpdateNeeded) => text::UPDATE_NEEDED,
        _ => text::BLOCKED_OTHER,
    }
}

/// What a droplet does, under its name: the translated sentence of a
/// droplet the package ships, with the English description as its
/// fallback; the English description alone for any other source.
fn about(droplet: &Droplet) -> Option<Text> {
    let english = clean(&droplet.description, ABOUT_MAX);
    if droplet.source == Source::System && droplet.shipped {
        let fallback = if english.is_empty() {
            droplet.name.clone()
        } else {
            english
        };
        let key = format!("{}{}", text::ABOUT_PREFIX, droplet.name);
        return Some(Text::key(key, fallback));
    }
    if english.is_empty() {
        None
    } else {
        Some(Text::literal(english))
    }
}

/// "Required by {{name}}.", for the first droplet that needs this one.
fn required_by(by: &str) -> Text {
    let by = clean(by, 64);
    let by = if by.is_empty() { "?".to_string() } else { by };
    say_with(
        text::REQUIRED_BY_KEY,
        text::REQUIRED_BY_EN,
        &[("name", by.as_str())],
    )
}

/// The row's plan for a droplet the state records as applied.
fn applied_plan(droplet: &Droplet, about: Option<Text>, context: &Context) -> Plan {
    let repair = |tag: &'static str, subtitle: Option<Text>, action: &'static str| Plan {
        group: GROUP_REPAIR,
        tag: Some(tag),
        subtitle,
        offers: if action.is_empty() {
            Vec::new()
        } else {
            vec![(action, context.offer())]
        },
        disabled: None,
    };
    match verdict(&droplet.compat) {
        Verdict::Works => Plan {
            group: GROUP_APPLIED,
            tag: None,
            subtitle: about,
            offers: vec![(ACTION_REMOVE, remove_offer(droplet, context))],
            disabled: None,
        },
        // Installing again is for a droplet the package still ships.
        Verdict::Repairable if droplet.shipped => {
            repair("partial", Some(say(text::COMPAT_NOT_BUILT)), ACTION_RETRY)
        }
        Verdict::Repairable => repair("partial", about, ACTION_REMOVE),
        Verdict::NotWorking(sentence) => repair("broken", Some(say(sentence)), ""),
    }
}

/// Remove is refused, with its reason, while another droplet needs this one.
fn remove_offer(droplet: &Droplet, context: &Context) -> Offer {
    match droplet.required_by.first() {
        Some(by) => Offer::Disabled(required_by(by)),
        None => context.offer(),
    }
}

/// The row's plan for a droplet.
fn plan(droplet: &Droplet, inventory: &Inventory, context: &Context) -> Plan {
    let about = about(droplet);
    let unavailable = |reason: Say| Plan {
        group: GROUP_UNAVAILABLE,
        tag: None,
        subtitle: None,
        offers: Vec::new(),
        disabled: Some(say(reason)),
    };
    match droplet.state {
        DropletState::Partial => {
            // A droplet only the state knows is removed, never repaired.
            let action = if droplet.shipped {
                ACTION_RETRY
            } else {
                ACTION_REMOVE
            };
            Plan {
                group: GROUP_REPAIR,
                tag: Some("partial"),
                subtitle: about,
                offers: vec![(action, context.offer())],
                disabled: None,
            }
        }
        DropletState::Applied => applied_plan(droplet, about, context),
        DropletState::Available => {
            let offer = if inventory.resolution_error {
                Offer::Disabled(say(text::CONFLICT))
            } else {
                context.offer()
            };
            Plan {
                group: GROUP_AVAILABLE,
                tag: None,
                subtitle: about,
                offers: vec![(ACTION_INSTALL, offer)],
                disabled: None,
            }
        }
        DropletState::Blocked => unavailable(blocked_reason(&droplet.blocked)),
        DropletState::OtherEdition => unavailable(text::OTHER_EDITION),
        DropletState::Unknown => unavailable(text::BLOCKED_OTHER),
    }
}

/// The row of one droplet.
fn droplet_row(droplet: &Droplet, inventory: &Inventory, context: &Context) -> Row {
    let plan = plan(droplet, inventory, context);
    let mut row = Row::new(droplet.name.clone(), Text::literal(droplet.name.clone()));
    row.group = Some(plan.group.to_string());
    row.fields
        .insert("name".to_string(), json!(droplet.name.clone()));
    row.fields
        .insert("state".to_string(), json!(plan.tag.unwrap_or(plan.group)));
    row.subtitle = plan.subtitle;
    if context.handled.contains(&droplet.name) {
        // The operation in progress is on this droplet: a spinner, no button.
        row.state = RowState::Busy;
        return row;
    }
    if let Some(reason) = plan.disabled {
        row.state = RowState::Disabled(reason);
    }
    for (action, offer) in plan.offers {
        row.actions.insert(action.to_string(), offer);
    }
    row
}

/// One row for each droplet the engine reports, in its order. A name the
/// engine would refuse, or one given twice, has no row.
fn droplet_rows(inventory: &Inventory, context: &Context) -> Vec<Row> {
    let mut seen = BTreeSet::new();
    let mut rows = Vec::new();
    for droplet in &inventory.droplets {
        if !valid_name(&droplet.name) || !seen.insert(droplet.name.clone()) {
            continue;
        }
        rows.push(droplet_row(droplet, inventory, context));
        if rows.len() == MAX_ROWS {
            break;
        }
    }
    rows
}

// -- the last run -------------------------------------------------------

/// `(date, time)` of an RFC 3339 UTC time of whole seconds, as the page
/// says them; `None` for any other shape.
fn when(at: &str) -> Option<(String, String)> {
    let bytes = at.as_bytes();
    let shaped = bytes.len() == 20
        && bytes.iter().enumerate().all(|(place, byte)| match place {
            4 | 7 => *byte == b'-',
            10 => *byte == b'T',
            13 | 16 => *byte == b':',
            19 => *byte == b'Z',
            _ => byte.is_ascii_digit(),
        });
    // Only ASCII passed, so the cuts are on characters.
    shaped.then(|| (at[..10].to_string(), format!("{} UTC", &at[11..16])))
}

/// The row that offers undo: the droplets the run applied and when. When
/// there is nothing to undo, no row at all for an empty history, else one
/// dimmed row with the reason.
fn last_run_rows(run: Option<&LastRun>, context: &Context) -> Vec<Row> {
    let Some(run) = run else {
        return Vec::new();
    };
    let names = run
        .droplets
        .iter()
        .filter(|name| valid_name(name))
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if !run.undoable || names.is_empty() {
        let reason = match run.reason {
            Some(LastReason::LastWasRemove) => text::UNDO_AFTER_REMOVE,
            _ => text::UNDO_NOTHING,
        };
        let mut row = Row::new("last-run", say(text::UNDO_NONE));
        row.state = RowState::Disabled(say(reason));
        return vec![row];
    }
    let mut row = Row::new("last-run", Text::literal(clean(&names, 300)));
    if let Some((date, time)) = when(&run.at) {
        row.subtitle = Some(say_with(
            text::LAST_RUN_KEY,
            text::LAST_RUN_EN,
            &[("date", date.as_str()), ("time", time.as_str())],
        ));
    }
    row.actions.insert(ACTION_UNDO.to_string(), context.offer());
    vec![row]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::parse;
    use serde_json::{json, Value};

    fn inventory(value: Value) -> Inventory {
        parse(value.to_string().as_bytes()).unwrap()
    }

    fn operation(value: Value) -> Operation {
        crate::operation::parse(value.to_string().as_bytes()).unwrap()
    }

    fn droplets_of(inventory: &Inventory, operation: Option<&Operation>) -> Vec<Row> {
        droplet_rows(inventory, &Context::new(operation))
    }

    fn one(state: &str, extra: Value) -> Inventory {
        let mut droplet = json!({"name": "camera-ipu6", "state": state, "source": "system",
            "description": "Built-in camera"});
        for (key, value) in extra.as_object().unwrap() {
            droplet[key] = value.clone();
        }
        inventory(json!({"schema": 1, "droplets": [droplet]}))
    }

    fn row_of(inventory: &Inventory) -> Row {
        droplets_of(inventory, None).remove(0)
    }

    fn offered(row: &Row) -> Vec<&str> {
        row.actions.keys().map(String::as_str).collect()
    }

    #[test]
    fn a_droplet_row_for_each_state() {
        // available: Install, in its group
        let row = row_of(&one("available", json!({})));
        assert_eq!(row.group.as_deref(), Some("available"));
        assert_eq!(offered(&row), ["@install"]);
        assert_eq!(row.actions["@install"], Offer::Enabled);
        assert_eq!(row.fields["state"], json!("available"));
        // applied, working: Remove
        let row = row_of(&one("applied", json!({})));
        assert_eq!(row.group.as_deref(), Some("applied"));
        assert_eq!(offered(&row), ["@remove"]);
        // partial: Try again, at the head
        let row = row_of(&one("partial", json!({})));
        assert_eq!(row.group.as_deref(), Some("repair"));
        assert_eq!(offered(&row), ["@retry"]);
        assert_eq!(row.fields["state"], json!("partial"));
        // blocked: dimmed with its reason, no action
        let row = row_of(&one("blocked", json!({"blocked": ["package_present"]})));
        assert_eq!(row.group.as_deref(), Some("unavailable"));
        assert!(row.actions.is_empty());
        assert_eq!(row.state, RowState::Disabled(say(text::BLOCKED_PACKAGE)));
        // another edition
        let row = row_of(&one("other_edition", json!({})));
        assert_eq!(row.group.as_deref(), Some("unavailable"));
        assert_eq!(row.state, RowState::Disabled(say(text::OTHER_EDITION)));
        // a state this program does not know: unavailable, no action
        let row = row_of(&one("exploded", json!({})));
        assert_eq!(row.group.as_deref(), Some("unavailable"));
        assert!(row.actions.is_empty());
        assert_eq!(row.state, RowState::Disabled(say(text::BLOCKED_OTHER)));
    }

    #[test]
    fn a_blocked_droplet_says_why_in_the_words_of_its_code() {
        for (code, reason) in [
            ("kernel_too_old", text::COMPAT_TOO_OLD),
            ("no_boot_kernel", text::BLOCKED_KERNEL),
            ("kernels_unreadable", text::BLOCKED_KERNEL),
            ("module_index_unreadable", text::BLOCKED_KERNEL),
            ("module_masked", text::BLOCKED_KERNEL),
            ("module_missing", text::BLOCKED_KERNEL),
            ("external_module", text::BLOCKED_KERNEL),
            ("package_present", text::BLOCKED_PACKAGE),
            ("system_update_needed", text::UPDATE_NEEDED),
            ("packages_unreadable", text::BLOCKED_OTHER),
            ("withdrawn", text::BLOCKED_OTHER),
            ("requires_withdrawn", text::BLOCKED_OTHER),
            ("catalog_unresolvable", text::BLOCKED_OTHER),
            ("needs_newer_engine", text::BLOCKED_OTHER),
            ("a_code_from_the_future", text::BLOCKED_OTHER),
        ] {
            let row = row_of(&one("blocked", json!({"blocked": [code]})));
            assert_eq!(row.state, RowState::Disabled(say(reason)), "{code}");
        }
        // Blocked with no code: still dimmed.
        let row = row_of(&one("blocked", json!({})));
        assert_eq!(row.state, RowState::Disabled(say(text::BLOCKED_OTHER)));
    }

    #[test]
    fn a_resolution_error_greys_install_with_its_reason() {
        let inventory = inventory(json!({
            "schema": 1, "resolution_error": true,
            "droplets": [{"name": "a", "state": "available"}]
        }));
        let row = row_of(&inventory);
        assert_eq!(
            row.actions["@install"],
            Offer::Disabled(say(text::CONFLICT))
        );
    }

    #[test]
    fn a_droplet_another_needs_is_not_removed_and_says_which() {
        let row = row_of(&one(
            "applied",
            json!({"required_by": ["face-ipu6-hm1092", "x"]}),
        ));
        assert_eq!(
            row.actions["@remove"],
            Offer::Disabled(required_by("face-ipu6-hm1092"))
        );
        let value = match &row.actions["@remove"] {
            Offer::Disabled(reason) => reason.to_value().unwrap(),
            Offer::Enabled => panic!("pressable"),
        };
        assert_eq!(value["args"]["name"], "face-ipu6-hm1092");
    }

    #[test]
    fn compat_decides_where_an_applied_droplet_goes() {
        // Every code repairable: at the head, "needs repair", Try again.
        let row = row_of(&one("applied", json!({"compat": ["module_not_built"]})));
        assert_eq!(row.group.as_deref(), Some("repair"));
        assert_eq!(row.fields["state"], json!("partial"));
        assert_eq!(offered(&row), ["@retry"]);
        assert_eq!(row.subtitle, Some(say(text::COMPAT_NOT_BUILT)));
        // Any other code: "not working", no button, the most serious said.
        for (codes, sentence) in [
            (json!(["kernel_too_old"]), text::COMPAT_TOO_OLD),
            (
                json!(["kernel_series_not_covered"]),
                text::COMPAT_NOT_COVERED,
            ),
            (json!(["module_missing"]), text::COMPAT_OTHER),
            (json!(["no_boot_kernel"]), text::COMPAT_OTHER),
            (json!(["a_code_from_the_future"]), text::COMPAT_OTHER),
            // Not repairable before repairable.
            (
                json!(["module_not_built", "kernel_too_old"]),
                text::COMPAT_TOO_OLD,
            ),
        ] {
            let row = row_of(&one("applied", json!({"compat": codes.clone()})));
            assert_eq!(row.group.as_deref(), Some("repair"), "{codes}");
            assert_eq!(row.fields["state"], json!("broken"), "{codes}");
            assert!(row.actions.is_empty(), "{codes}");
            assert_eq!(row.subtitle, Some(say(sentence)), "{codes}");
        }
    }

    #[test]
    fn a_droplet_only_the_state_knows_offers_remove_only() {
        let row = row_of(&one(
            "partial",
            json!({"shipped": false, "description": ""}),
        ));
        assert_eq!(offered(&row), ["@remove"]);
        assert_eq!(row.subtitle, None);
        let row = row_of(&one(
            "applied",
            json!({"shipped": false, "compat": ["module_not_built"]}),
        ));
        assert_eq!(offered(&row), ["@remove"]);
    }

    #[test]
    fn the_description_of_a_shipped_droplet_is_a_key_and_any_other_is_literal() {
        let row = row_of(&one("available", json!({})));
        let value = row.subtitle.unwrap().to_value().unwrap();
        assert_eq!(value["key"], "droplet.about.camera-ipu6");
        assert_eq!(value["fallback"], "Built-in camera");
        for source in ["local", "catalog", "somewhere_new"] {
            let row = row_of(&one("available", json!({"source": source})));
            assert_eq!(
                row.subtitle,
                Some(Text::literal("Built-in camera")),
                "{source}"
            );
        }
        // The text of a droplet is cleaned and bounded.
        let long = format!("A\u{0}B\u{202e}{}", "x".repeat(900));
        let row = row_of(&one(
            "available",
            json!({"source": "local", "description": long}),
        ));
        let Some(Text::Literal(text)) = row.subtitle else {
            panic!("literal")
        };
        assert!(text.starts_with("A B") || text.starts_with("AB"), "{text}");
        assert!(text.len() <= ABOUT_MAX && !text.contains('\u{0}'));
    }

    #[test]
    fn rows_are_unique_valid_and_in_the_engines_order() {
        let inventory = inventory(json!({"schema": 1, "droplets": [
            {"name": "b", "state": "available"},
            {"name": "Bad Name", "state": "available"},
            {"name": "b", "state": "applied"},
            {"name": "a", "state": "partial"}
        ]}));
        let rows = droplets_of(&inventory, None);
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, ["b", "a"]);
    }

    #[test]
    fn an_operation_in_progress_busies_its_rows_and_greys_the_others() {
        let inventory = inventory(json!({"schema": 1, "droplets": [
            {"name": "camera-ipu6", "state": "partial"},
            {"name": "camera-hm1092-ir", "state": "available"},
            {"name": "fingerprint-reader", "state": "applied"}
        ]}));
        let op = operation(json!({
            "schema": 1, "verb": "install", "step": "applying", "result": null,
            "droplets": ["camera-ipu6", "camera-hm1092-ir"]
        }));
        let rows = droplets_of(&inventory, Some(&op));
        assert_eq!(rows[0].state, RowState::Busy);
        assert_eq!(rows[1].state, RowState::Busy);
        assert!(rows[0].actions.is_empty() && rows[1].actions.is_empty());
        assert_eq!(rows[2].actions["@remove"], Offer::Disabled(say(text::BUSY)));
        // Once it ended, nothing is busy and every action is pressable.
        let ended = operation(json!({
            "schema": 1, "verb": "install", "result": "failed",
            "droplets": ["camera-ipu6"]
        }));
        let rows = droplets_of(&inventory, Some(&ended));
        assert_eq!(rows[0].state, RowState::Idle);
        assert_eq!(rows[2].actions["@remove"], Offer::Enabled);
    }

    fn values_of(op: Option<&Operation>) -> std::collections::BTreeMap<String, Value> {
        let mut snapshot = Snapshot::default();
        operation_values(&mut snapshot, op);
        snapshot.values
    }

    #[test]
    fn the_operation_values_for_a_run_in_progress() {
        let op = operation(json!({
            "schema": 1, "verb": "install", "step": "applying", "result": null,
            "progress": {"done": 1, "total": 3}, "droplets": ["a"]
        }));
        let values = values_of(Some(&op));
        assert_eq!(values["operation.running"], json!(true));
        assert_eq!(values["operation.finished"], json!(false));
        assert_eq!(values["operation.done"], json!(1));
        assert_eq!(values["operation.total"], json!(3));
        assert_eq!(values["operation.tone"], json!("active"));
        assert_eq!(values["operation.step"], json!("applying"));
        assert_eq!(values["operation.result"], Value::Null);
        // Not planned yet: the ring has no total.
        let queued = operation(json!({
            "schema": 1, "verb": "remove", "step": "queued", "result": null, "progress": null
        }));
        let values = values_of(Some(&queued));
        assert_eq!(values["operation.total"], json!(0));
        assert_eq!(values["operation.step"], json!("queued"));
    }

    #[test]
    fn the_operation_values_for_a_finished_run_read_the_result() {
        for (result, code, tone) in [
            ("partial", "partial", "retry"),
            ("interrupted", "interrupted", "error"),
            ("refused", "refused", "error"),
            ("busy", "busy", "error"),
            ("failed", "failed", "error"),
            ("not_applicable", "failed", "error"),
            ("from_the_future", "failed", "error"),
        ] {
            let op = operation(json!({
                "schema": 1, "verb": "install", "state": "done", "step": null, "result": result
            }));
            let values = values_of(Some(&op));
            assert_eq!(values["operation.running"], json!(false), "{result}");
            assert_eq!(values["operation.finished"], json!(true), "{result}");
            assert_eq!(values["operation.result"], json!(code), "{result}");
            assert_eq!(values["operation.tone"], json!(tone), "{result}");
            assert_eq!(values["operation.step"], Value::Null, "{result}");
        }
        // An operation that went well shows nothing: the rows say it.
        let ok =
            operation(json!({"schema": 1, "verb": "install", "state": "failed", "result": "ok"}));
        let values = values_of(Some(&ok));
        assert_eq!(values["operation.running"], json!(false));
        assert_eq!(values["operation.finished"], json!(false));
        // No file, no operation.
        let values = values_of(None);
        assert_eq!(values["operation.running"], json!(false));
        assert_eq!(values["operation.finished"], json!(false));
    }

    #[test]
    fn a_verb_or_a_step_this_program_does_not_know_has_no_sentence() {
        let op = operation(json!({
            "schema": 1, "verb": "teleport", "step": "applying", "result": null
        }));
        assert_eq!(values_of(Some(&op))["operation.step"], Value::Null);
        assert_eq!(values_of(Some(&op))["operation.running"], json!(true));
        let sync = operation(json!({
            "schema": 1, "verb": "sync", "step": "fetching", "result": null
        }));
        assert_eq!(values_of(Some(&sync))["operation.step"], Value::Null);
        assert_eq!(values_of(Some(&sync))["operation.running"], json!(true));
        let step = operation(json!({
            "schema": 1, "verb": "install", "step": "dancing", "result": null
        }));
        assert_eq!(values_of(Some(&step))["operation.step"], Value::Null);
    }

    fn last_run(run: Value) -> Vec<Row> {
        let inventory = inventory(json!({"schema": 1, "last_run": run}));
        last_run_rows(inventory.last_run.as_ref(), &Context::new(None))
    }

    #[test]
    fn the_last_run_offers_undo_when_it_can_be_undone() {
        let rows = last_run(json!({
            "at": "2026-12-07T09:30:00Z", "droplets": ["camera-ipu6", "camera-hm1092-ir"],
            "undoable": true, "reason": null
        }));
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].title,
            Text::literal("camera-ipu6, camera-hm1092-ir")
        );
        assert_eq!(rows[0].actions["@undo"], Offer::Enabled);
        let subtitle = rows[0].subtitle.as_ref().unwrap().to_value().unwrap();
        assert_eq!(subtitle["args"]["date"], "2026-12-07");
        assert_eq!(subtitle["args"]["time"], "09:30 UTC");
        assert_eq!(subtitle["fallback"], "Done on 2026-12-07 at 09:30 UTC");
    }

    #[test]
    fn the_last_run_says_why_nothing_can_be_undone() {
        for (reason, sentence) in [
            ("last_was_remove", text::UNDO_AFTER_REMOVE),
            ("nothing", text::UNDO_NOTHING),
            ("last_was_resume", text::UNDO_NOTHING),
            ("legacy_entry", text::UNDO_NOTHING),
            ("other", text::UNDO_NOTHING),
            ("from_the_future", text::UNDO_NOTHING),
        ] {
            let rows = last_run(json!({
                "at": "2026-12-07T09:30:00Z", "droplets": [], "undoable": false,
                "reason": reason
            }));
            assert_eq!(rows.len(), 1, "{reason}");
            assert_eq!(rows[0].title, say(text::UNDO_NONE));
            assert!(rows[0].actions.is_empty());
            assert_eq!(rows[0].state, RowState::Disabled(say(sentence)), "{reason}");
        }
        // An empty history has no row: the list says "nothing to undo".
        let inventory = inventory(json!({"schema": 1, "last_run": null}));
        let rows = last_run_rows(inventory.last_run.as_ref(), &Context::new(None));
        assert!(rows.is_empty());
    }

    #[test]
    fn undo_waits_while_an_operation_runs() {
        let inventory = inventory(json!({"schema": 1, "last_run": {
            "at": "bad", "droplets": ["a"], "undoable": true, "reason": null
        }}));
        let op = operation(json!({"schema": 1, "verb": "install", "result": null}));
        let rows = last_run_rows(inventory.last_run.as_ref(), &Context::new(Some(&op)));
        assert_eq!(rows[0].actions["@undo"], Offer::Disabled(say(text::BUSY)));
        // A time that is not RFC 3339 is left out, not guessed.
        assert_eq!(rows[0].subtitle, None);
    }

    #[test]
    fn a_device_row_for_each_state_with_its_family_under_the_name() {
        let inventory = inventory(json!({"schema": 1, "devices": [
            {"id": "pci:1", "family": "camera", "name": "Camera chip", "hw_id": "8086:7d19", "state": "applied"},
            {"id": "pci:2", "family": "wifi", "name": "Wi-Fi chip", "hw_id": "8086:2725", "state": "available"},
            {"id": "usb:3", "family": "fingerprint", "name": "Reader", "hw_id": "27c6:5110", "state": "kernel_driver"},
            {"id": "pci:4", "family": null, "name": "", "hw_id": "10de:2684", "state": "unsupported"},
            {"id": "pci:5", "family": "teleporter", "name": "Odd", "hw_id": "1:1", "state": "haunted"}
        ]}));
        let rows = device_rows(&inventory);
        let states: Vec<&Value> = rows.iter().map(|row| &row.fields["state"]).collect();
        assert_eq!(
            states,
            [
                &json!("applied"),
                &json!("available"),
                &json!("kernel_driver"),
                &json!("unsupported"),
                &json!("unsupported")
            ]
        );
        assert_eq!(rows[0].title, Text::literal("Camera chip"));
        let family = rows[0].subtitle.as_ref().unwrap().to_value().unwrap();
        assert_eq!(family["key"], "droplet.family.camera");
        assert_eq!(family["fallback"], "Camera");
        // A device with no name is titled by its hardware id; one with no
        // family, or a family this program does not know, has no subtitle.
        assert_eq!(rows[3].title, Text::literal("10de:2684"));
        assert!(rows[3].subtitle.is_none() && rows[4].subtitle.is_none());
        assert!(!rows[3].fields.contains_key("family"));
        assert!(rows[0].actions.is_empty());
    }

    #[test]
    fn device_ids_are_unique_even_when_the_engine_repeats_one() {
        let inventory = inventory(json!({"schema": 1, "devices": [
            {"id": "pci:1", "name": "A", "state": "applied"},
            {"id": "pci:1", "name": "B", "state": "applied"},
            {"id": "", "name": "C", "state": "applied"}
        ]}));
        let rows = device_rows(&inventory);
        let ids: BTreeSet<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids.len(), 3);
        // The snapshot must pass the bounds of the standard whole.
        let mut snapshot = Snapshot::default();
        snapshot.lists.insert("devices".to_string(), rows);
        assert!(snapshot.to_result().is_ok());
    }

    #[test]
    fn the_machine_is_named_by_its_line_then_its_version_then_its_model() {
        let named =
            |machine: Value| machine_model(&inventory(json!({"schema": 1, "machine": machine})));
        assert_eq!(
            named(json!({"family": "ThinkPad X1", "version": "Gen 12", "model": "21KC"})),
            Some("ThinkPad X1".to_string())
        );
        assert_eq!(
            named(json!({"family": null, "version": "Gen 12", "model": "21KC"})),
            Some("Gen 12".to_string())
        );
        assert_eq!(
            named(json!({"version": " \u{200b} ", "model": "21KC"})),
            Some("21KC".to_string())
        );
        assert_eq!(named(json!({})), None);
    }

    #[test]
    fn each_page_gets_its_lists() {
        let inventory = inventory(json!({"schema": 1,
            "machine": {"model": "21KC"},
            "devices": [{"id": "a", "name": "A", "state": "applied"}],
            "droplets": [{"name": "a", "state": "available"}],
            "last_run": null}));
        let mut detected = Snapshot::default();
        fill(&mut detected, PAGE_DETECTED, Some(&inventory), None);
        assert!(detected.lists.contains_key("devices"));
        assert!(!detected.lists.contains_key("droplets"));
        assert_eq!(detected.values["available"], json!(true));
        assert_eq!(detected.values["machine.known"], json!(true));
        assert_eq!(detected.values["machine.model"], json!("21KC"));
        let mut compatible = Snapshot::default();
        fill(&mut compatible, PAGE_COMPATIBLE, Some(&inventory), None);
        assert!(compatible.lists.contains_key("droplets"));
        assert!(compatible.lists.contains_key("lastRun"));
        assert!(!compatible.lists.contains_key("devices"));
        // Both snapshots are inside the standard's bounds.
        assert!(detected.to_result().is_ok());
        assert!(compatible.to_result().is_ok());
    }

    #[test]
    fn an_unreadable_inventory_gives_no_list_and_says_so() {
        let mut snapshot = Snapshot::default();
        fill(&mut snapshot, PAGE_COMPATIBLE, None, None);
        assert_eq!(snapshot.values["available"], json!(false));
        assert_eq!(snapshot.values["machine.known"], json!(false));
        assert!(snapshot.lists.is_empty());
        assert!(snapshot.to_result().is_ok());
    }
}

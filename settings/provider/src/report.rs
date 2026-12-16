//! The report the page copies: the machine and its hardware, as data.
//!
//! The standard puts three rules on a copy: one line, no control or format
//! character, and no more than the notice shows in full (Settings refuses
//! more than 256 characters; this program keeps to 256 bytes, which is
//! never more). This report adds its own: it is data only, never a command
//! and never the name of a program: it starts with the word `Hardware:`, so
//! that no firmware text is ever its first word. It holds the maker and the model of the
//! computer, its edition, then one `hw_id family state` for each device,
//! the ones that are not supported or that a droplet could take first. A
//! last `+N` says how many devices did not fit.
//!
//! The maker and the model are firmware text. They are cut to a short
//! plain alphabet (letters, digits, space and `. _ + - / : ( )`), so that
//! nothing in them can chain, substitute or quote anything.

use crate::inventory::{DeviceState, Inventory};

/// The most bytes of the report.
pub const MAX_BYTES: usize = 256;

/// The longest maker, model or hardware id kept, in characters.
const MAX_FIELD: usize = 40;

/// `text` cut to the plain alphabet and to `max` characters; `None` when
/// nothing is left.
fn plain(text: &str, max: usize) -> Option<String> {
    let kept: String = text
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || " ._+-/:()".contains(c) {
                c
            } else if c.is_whitespace() || c.is_control() {
                ' '
            } else {
                '\u{0}'
            }
        })
        .filter(|c| *c != '\u{0}')
        .collect();
    let words = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = words.chars().take(max).collect();
    let cut = cut.trim_end().to_string();
    if cut.is_empty() {
        None
    } else {
        Some(cut)
    }
}

/// `text` cut to at most `max` bytes, on a character boundary.
fn cut_bytes(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].trim_end().to_string()
}

/// The devices the report lists first: the ones nothing handles yet, and
/// the ones a droplet could take.
fn first(state: DeviceState) -> bool {
    matches!(state, DeviceState::Unsupported | DeviceState::Available)
}

/// The report of `inventory`.
pub fn build(inventory: &Inventory) -> String {
    let unknown = || "unknown".to_string();
    let vendor = inventory
        .machine
        .vendor
        .as_deref()
        .and_then(|text| plain(text, MAX_FIELD))
        .unwrap_or_else(unknown);
    let model = inventory
        .machine
        .model
        .as_deref()
        .and_then(|text| plain(text, MAX_FIELD))
        .unwrap_or_else(unknown);
    let edition = match inventory.edition.as_str() {
        word @ ("community" | "pro" | "enterprise") => word,
        _ => "unknown",
    };
    // The whole line holds in MAX_BYTES, whatever the firmware says: the
    // maker and the model share what the fixed words leave.
    let head = "Hardware: ";
    let room = MAX_BYTES - head.len() - " ".len() - " ".len() - edition.len();
    let vendor = cut_bytes(&vendor, room / 2);
    let model = cut_bytes(&model, room - vendor.len());
    let mut line = format!("{head}{vendor} {model} {edition}");

    let mut items: Vec<String> = Vec::new();
    for want_first in [true, false] {
        for device in &inventory.devices {
            if first(device.state) != want_first {
                continue;
            }
            let hw_id = plain(&device.hw_id, 24)
                .map(|id| id.replace(' ', "_"))
                .unwrap_or_else(|| "?".to_string());
            let family = device.family.and_then(|f| f.word()).unwrap_or("none");
            items.push(format!("{hw_id} {family} {}", device.state.word()));
        }
    }

    let total = items.len();
    // The room kept for the closing `, +N`, whatever N turns out to be.
    let tail = ", +".len() + total.to_string().len();
    let mut shown = 0;
    for (at, item) in items.iter().enumerate() {
        let last = at + 1 == total;
        let reserve = if last { 0 } else { tail };
        if line.len() + ", ".len() + item.len() + reserve > MAX_BYTES {
            break;
        }
        line.push_str(", ");
        line.push_str(item);
        shown += 1;
    }
    if shown < total && line.len() + tail <= MAX_BYTES {
        line.push_str(&format!(", +{}", total - shown));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::parse;
    use serde_json::{json, Value};

    fn inventory(value: &Value) -> Inventory {
        parse(value.to_string().as_bytes()).unwrap()
    }

    fn machine() -> Value {
        json!({"vendor": "Example Vendor", "model": "21XX0000", "version": "Laptop 1"})
    }

    #[test]
    fn the_report_is_the_machine_then_one_item_a_device() {
        let report = build(&inventory(&json!({
            "schema": 1, "edition": "community", "machine": machine(),
            "devices": [
                {"id": "pci:1", "family": "camera", "hw_id": "8086:7d19", "state": "applied"},
                {"id": "acpi:1", "family": "infrared", "hw_id": "HIMX1092", "state": "available"},
                {"id": "pci:2", "family": null, "hw_id": "10de:2684", "state": "unsupported"},
                {"id": "pci:3", "family": "wifi", "hw_id": "8086:2725", "state": "kernel_driver"}
            ]
        })));
        // The devices nothing handles, and the ones a droplet could take,
        // come first.
        assert_eq!(
            report,
            "Hardware: Example Vendor 21XX0000 community, HIMX1092 infrared available, \
             10de:2684 none unsupported, 8086:7d19 camera applied, 8086:2725 wifi kernel_driver"
        );
    }

    #[test]
    fn a_machine_that_says_nothing_reads_unknown() {
        let report = build(&inventory(&json!({"schema": 1})));
        assert_eq!(report, "Hardware: unknown unknown unknown");
    }

    #[test]
    fn the_report_is_one_line_within_the_bound() {
        let devices: Vec<Value> = (0..60)
            .map(|n| {
                json!({"id": format!("pci:{n}"), "family": "camera",
                       "hw_id": format!("8086:{n:04x}"), "state": "available"})
            })
            .collect();
        let report = build(&inventory(&json!({
            "schema": 1, "edition": "pro", "machine": machine(), "devices": devices
        })));
        assert!(report.len() <= MAX_BYTES, "{}", report.len());
        assert!(report.chars().count() <= 256);
        assert!(!report.contains('\n'));
        // What did not fit is counted, and the count is right.
        let plus = report.rsplit(", +").next().unwrap();
        let hidden: usize = plus.parse().unwrap();
        let shown = report.matches("camera available").count();
        assert_eq!(shown + hidden, 60, "{report}");
    }

    #[test]
    fn a_long_maker_and_model_still_leave_the_line_within_the_bound() {
        let wide = "\u{1d400}".repeat(200);
        let report = build(&inventory(&json!({
            "schema": 1, "edition": "enterprise",
            "machine": {"vendor": wide, "model": wide},
            "devices": [{"id": "a", "family": "audio", "hw_id": "8086:0001", "state": "applied"}]
        })));
        assert!(report.len() <= MAX_BYTES, "{}", report.len());
        assert!(report.starts_with("Hardware: "));
        assert!(std::str::from_utf8(report.as_bytes()).is_ok());
    }

    #[test]
    fn everything_that_fits_ends_without_a_count() {
        let report = build(&inventory(&json!({
            "schema": 1, "edition": "pro", "machine": machine(),
            "devices": [{"id": "a", "family": "audio", "hw_id": "8086:0001", "state": "applied"}]
        })));
        assert!(!report.contains('+'));
    }

    #[test]
    fn firmware_text_is_cut_to_a_plain_alphabet_and_runs_nothing() {
        let hostile = "Evil $(reboot); rm -rf / | `x` > y & \"q\" 'z' \\ #c\n\u{202e}done";
        let report = build(&inventory(&json!({
            "schema": 1, "edition": "community",
            "machine": {"vendor": hostile, "model": "a\u{0}b\tc"},
            "devices": [{"id": "a", "hw_id": "8086:\n$1", "state": "unsupported"}]
        })));
        assert!(!report.contains('\n') && !report.contains('\t'));
        for c in report.chars() {
            assert!(
                c.is_alphanumeric() || " ._+-/:(),".contains(c),
                "{c:?} in {report:?}"
            );
        }
        for bad in ["$", ";", "|", "&", "`", "\"", "'", "\\", ">", "<", "#"] {
            assert!(!report.contains(bad), "{bad} in {report:?}");
        }
    }

    #[test]
    fn the_report_names_no_program_and_gives_no_command() {
        let report = build(&inventory(&json!({
            "schema": 1, "edition": "enterprise", "machine": machine(),
            "devices": [
                {"id": "a", "family": "fingerprint", "hw_id": "27c6:5110", "state": "available"},
                {"id": "b", "family": "graphics", "hw_id": "10de:2684", "state": "applied"}
            ]
        })));
        let lower = report.to_lowercase();
        for word in [
            "hyprnux",
            "droplet",
            "sudo",
            "pkexec",
            "pacman",
            "systemctl",
            "install",
            "terminal",
            "command",
        ] {
            assert!(!lower.contains(word), "{word} in {report:?}");
        }
        assert!(!report.starts_with('#') && !report.starts_with('$'));
    }

    #[test]
    fn an_unknown_state_family_or_edition_reads_with_the_fallbacks() {
        let report = build(&inventory(&json!({
            "schema": 1, "edition": "gold", "machine": machine(),
            "devices": [{"id": "a", "family": "teleporter", "hw_id": "1:2", "state": "haunted"}]
        })));
        assert_eq!(
            report,
            "Hardware: Example Vendor 21XX0000 unknown, 1:2 none unsupported"
        );
    }
}

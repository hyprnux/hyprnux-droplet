//! The texts the provider says, and the cleaning of the texts it only
//! passes on.
//!
//! Every text of a snapshot is a key of the pages' catalogs
//! (`settings/settings.d/locales`) with its English words as the fallback,
//! so that a program newer than the catalogs stays readable. The tests
//! check each key and each fallback against `en.json`.

use hyprnux_settings_provider::Text;

/// A catalog key and its English text.
pub type Say = (&'static str, &'static str);

/// The hardware could not be read.
pub const UNREADABLE: Say = (
    "droplet.error.unreadable",
    "The hardware could not be read.",
);
/// Another operation runs.
pub const BUSY: Say = (
    "droplet.result.busy",
    "An operation is already running. Wait, then try again.",
);
/// The droplet is for another edition.
pub const OTHER_EDITION: Say = (
    "droplet.reason.otherEdition",
    "Not offered in your edition.",
);
/// A kernel check refuses the droplet.
pub const BLOCKED_KERNEL: Say = (
    "droplet.reason.blockedKernel",
    "The installed kernel does not fit.",
);
/// An installed package prevents the droplet.
pub const BLOCKED_PACKAGE: Say = (
    "droplet.reason.blockedPackage",
    "An installed package prevents it.",
);
/// Anything else that blocks, or a code this program does not know.
pub const BLOCKED_OTHER: Say = (
    "droplet.reason.blockedOther",
    "It cannot be checked on this computer.",
);
/// Two droplets conflict.
pub const CONFLICT: Say = (
    "droplet.reason.conflict",
    "Two droplets conflict on this computer.",
);
/// System updates wait.
pub const UPDATE_NEEDED: Say = (
    "droplet.reason.systemUpdateNeeded",
    "Update the system first, then try again.",
);
/// `module_not_built`.
pub const COMPAT_NOT_BUILT: Say = (
    "droplet.compat.notBuilt",
    "A driver must be rebuilt for this kernel. Use Try again.",
);
/// `kernel_series_not_covered`.
pub const COMPAT_NOT_COVERED: Say = (
    "droplet.compat.kernelNotCovered",
    "This droplet does not support the installed kernel yet.",
);
/// `kernel_too_old`.
pub const COMPAT_TOO_OLD: Say = (
    "droplet.compat.kernelTooOld",
    "Kernel too old. Update the system.",
);
/// Any other code of `compat`, and any code this program does not know.
pub const COMPAT_OTHER: Say = (
    "droplet.compat.other",
    "This droplet has a problem with the installed kernel.",
);
/// The title of the undo row when there is nothing to undo.
pub const UNDO_NONE: Say = ("droplet.undo.none", "Nothing to undo");
/// The last run changed nothing that can be undone.
pub const UNDO_NOTHING: Say = ("droplet.undo.nothing", "No recent change to undo.");
/// The last change was a removal.
pub const UNDO_AFTER_REMOVE: Say = ("droplet.undo.afterRemove", "The last change was a removal.");

/// The key of the notice of a copy, with the copied text as `{{report}}`.
pub const COPIED_KEY: &str = "droplet.copied";
/// Its English text.
pub const COPIED_EN: &str = "Report copied: {{report}}";
/// The key of "Required by {{name}}."
pub const REQUIRED_BY_KEY: &str = "droplet.reason.requiredBy";
/// Its English text.
pub const REQUIRED_BY_EN: &str = "Required by {{name}}.";
/// The key of "Done on {{date}} at {{time}}".
pub const LAST_RUN_KEY: &str = "droplet.lastRun.subtitle";
/// Its English text.
pub const LAST_RUN_EN: &str = "Done on {{date}} at {{time}}";
/// The prefix of the key that describes a shipped droplet.
pub const ABOUT_PREFIX: &str = "droplet.about.";

/// The text `say` names.
pub fn say(text: Say) -> Text {
    Text::key(text.0, text.1)
}

/// A key's English text with each `{{name}}` replaced: the fallback of a
/// text that takes arguments.
pub fn filled(english: &str, args: &[(&str, &str)]) -> String {
    let mut text = english.to_string();
    for (name, value) in args {
        text = text.replace(&format!("{{{{{name}}}}}"), value);
    }
    text
}

/// A text of the catalogs with arguments and its filled English fallback.
pub fn say_with(key: &str, english: &str, args: &[(&str, &str)]) -> Text {
    let mut text = Text::key(key, filled(english, args));
    for (name, value) in args {
        text = text.with_arg(*name, *value);
    }
    text
}

/// The characters Settings refuses in a copy and drops from a text: format
/// characters (category Cf), as the standard lists them.
fn is_format(c: char) -> bool {
    matches!(
        u32::from(c),
        0x00AD
            | 0x061C
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x2069
            | 0xFEFF
            | 0xE0000..=0xE007F
    )
}

/// `text` for display: control characters and line separators read as a
/// space, format characters are dropped, runs of spaces become one, the
/// ends are trimmed, and it is cut to `max_bytes` at a character.
pub fn clean(text: &str, max_bytes: usize) -> String {
    let spaced: String = text
        .chars()
        .filter(|c| !is_format(*c))
        .map(|c| {
            if c.is_control() || c == '\u{2028}' || c == '\u{2029}' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let joined = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for c in joined.chars() {
        if out.len() + c.len_utf8() > max_bytes {
            break;
        }
        out.push(c);
    }
    out.trim_end().to_string()
}

/// `^[a-z0-9][a-z0-9_-]{0,63}$`: what the engine calls a droplet name.
pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let first = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    first
        && name.len() <= 64
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_drops_controls_and_format_characters() {
        assert_eq!(clean("a\u{0}b\nc\u{200b}d\u{202e}e", 64), "a b cde");
        assert_eq!(clean("  two   words\t", 64), "two words");
        assert_eq!(clean("x\u{2028}y\u{2029}z", 64), "x y z");
    }

    #[test]
    fn clean_cuts_at_a_character() {
        assert_eq!(clean("ééé", 5), "éé");
        assert_eq!(clean("abcdef", 3), "abc");
        assert_eq!(clean("ab  cd", 3), "ab");
    }

    #[test]
    fn a_droplet_name_is_the_engines_pattern() {
        assert!(valid_name("camera-ipu6"));
        assert!(valid_name("a"));
        assert!(valid_name(&"a".repeat(64)));
        assert!(!valid_name(&"a".repeat(65)));
        for bad in ["", "-a", "_a", "A", "a b", "a/b", "a\n", "é", "a.b"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn arguments_fill_the_fallback_and_ride_with_the_key() {
        let text = say_with(REQUIRED_BY_KEY, REQUIRED_BY_EN, &[("name", "camera-ipu6")]);
        let value = text.to_value().unwrap();
        assert_eq!(value["key"], "droplet.reason.requiredBy");
        assert_eq!(value["args"]["name"], "camera-ipu6");
        assert_eq!(value["fallback"], "Required by camera-ipu6.");
    }
}

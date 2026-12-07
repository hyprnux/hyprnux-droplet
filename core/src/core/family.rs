//! The family of a droplet: one closed list of six words.
//!
//! The inventory groups devices and droplets by family, and Settings shows
//! the family as a subtitle. The list is closed on purpose, like
//! `conditions.edition`: a droplet that spells a family wrongly is refused
//! when it loads, so a typo never lands a droplet in a group nobody sees.
//! The key is optional for the engine; the droplets this package ships all
//! set it.

use serde::{Deserialize, Serialize};

/// What kind of hardware a droplet or a device is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    /// A built-in or external color camera.
    Camera,
    /// An infrared sensor, such as the one face authentication reads.
    Infrared,
    /// A fingerprint reader.
    Fingerprint,
    /// A graphics card or integrated graphics.
    Graphics,
    /// A Wi-Fi adapter.
    Wifi,
    /// A sound card or audio codec.
    Audio,
}

impl Family {
    /// The word used in YAML and in the inventory JSON.
    pub const fn as_str(self) -> &'static str {
        match self {
            Family::Camera => "camera",
            Family::Infrared => "infrared",
            Family::Fingerprint => "fingerprint",
            Family::Graphics => "graphics",
            Family::Wifi => "wifi",
            Family::Audio => "audio",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Family; 6] = [
        Family::Camera,
        Family::Infrared,
        Family::Fingerprint,
        Family::Graphics,
        Family::Wifi,
        Family::Audio,
    ];

    // `as_str` and serde must agree: the same word in YAML and in JSON.
    #[test]
    fn test_as_str_matches_serde_word() {
        for family in ALL {
            let json = serde_json::to_string(&family).unwrap();
            assert_eq!(json, format!("\"{}\"", family.as_str()));
            let back: Family = serde_json::from_str(&json).unwrap();
            assert_eq!(back, family);
        }
    }

    #[test]
    fn test_unknown_word_refused() {
        for word in ["\"scanner\"", "\"Camera\"", "\"\""] {
            assert!(serde_json::from_str::<Family>(word).is_err(), "{word}");
        }
    }
}

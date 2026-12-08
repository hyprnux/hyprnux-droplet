//! Where the window sends a person for the changes it does not make
//! itself: the texts that say so, in the person's language, and the start
//! of the Settings application.
//!
//! A change is made from Settings, and when Settings is not installed the
//! text says to install it.

use std::path::Path;
use std::process::{Command, Stdio};

/// The Settings application, started by this fixed path: no shell, no
/// `PATH` lookup.
pub const SETTINGS_PATH: &str = "/usr/bin/hyprnux-settings";

/// The Settings page of the droplets. An unknown page id makes Settings
/// open its grid, which is fine.
pub const DROPLETS_PAGE: &str = "droplets-compatible";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    French,
    English,
}

/// The language of the window: French when the first set and non-empty of
/// `LC_ALL`, `LC_MESSAGES` and `LANG` starts with `fr`, English otherwise.
/// Pure: the caller reads the environment.
pub fn language_from_env(
    lc_all: Option<&str>,
    lc_messages: Option<&str>,
    lang: Option<&str>,
) -> Language {
    let first = [lc_all, lc_messages, lang]
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty());
    match first {
        Some(value) if value.starts_with("fr") => Language::French,
        _ => Language::English,
    }
}

/// The language and whether Settings is installed, both read once at
/// startup; every text of the window that sends a person to Settings comes
/// from here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access {
    language: Language,
    settings: bool,
}

impl Access {
    pub fn new(language: Language, settings: bool) -> Self {
        Self { language, settings }
    }

    /// Reads the environment and the Settings path, once.
    pub fn detect() -> Self {
        let all = std::env::var("LC_ALL").ok();
        let messages = std::env::var("LC_MESSAGES").ok();
        let lang = std::env::var("LANG").ok();
        let language = language_from_env(all.as_deref(), messages.as_deref(), lang.as_deref());
        Self::new(language, Path::new(SETTINGS_PATH).is_file())
    }

    /// The installation of droplets.
    pub fn install_text(self) -> &'static str {
        match (self.language, self.settings) {
            (Language::French, true) => "Les droplets s'installent depuis Réglages.",
            (Language::English, true) => "Droplets are installed from Settings.",
            (_, false) => self.missing_text(),
        }
    }

    /// Enabling, disabling and every change of a repository.
    pub fn change_text(self) -> &'static str {
        match (self.language, self.settings) {
            (Language::French, true) => "Les changements se font depuis Réglages.",
            (Language::English, true) => "Changes are made from Settings.",
            (_, false) => self.missing_text(),
        }
    }

    /// The note of the repositories page; none when Settings is absent.
    pub fn sources_note(self) -> Option<&'static str> {
        if !self.settings {
            return None;
        }
        Some(match self.language {
            Language::French => "Les sources se gèrent dans Réglages.",
            Language::English => "Sources are managed in Settings.",
        })
    }

    /// What every one of those texts says when Settings is absent, and
    /// what a failed start of Settings says.
    pub fn missing_text(self) -> &'static str {
        match self.language {
            Language::French => "Installez Réglages pour faire ces changements.",
            Language::English => "Install Settings to make these changes.",
        }
    }

    /// The label of the button that opens Settings; none when Settings is
    /// absent.
    pub fn open_button(self) -> Option<&'static str> {
        if !self.settings {
            return None;
        }
        Some(match self.language {
            Language::French => "Ouvrir Réglages",
            Language::English => "Open Settings",
        })
    }
}

/// The arguments Settings is started with: the page to open, or none.
fn settings_args(page: Option<&str>) -> Vec<&str> {
    match page {
        Some(page) => vec!["--page", page],
        None => Vec::new(),
    }
}

/// Starts Settings, without a shell, with its input and outputs closed and
/// the window's environment, except the Wayland app id of this window:
/// Settings takes any other id for a test run under its own id. The child
/// is waited for on its own thread, so the window never blocks and no
/// zombie stays.
pub fn launch(page: Option<&str>) -> std::io::Result<()> {
    let mut child = Command::new(SETTINGS_PATH)
        .args(settings_args(page))
        .env_remove("WAYLAND_APP_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENGLISH_ABSENT: &str = "Install Settings to make these changes.";
    const FRENCH_ABSENT: &str = "Installez Réglages pour faire ces changements.";

    fn access(language: Language, settings: bool) -> Access {
        Access::new(language, settings)
    }

    #[test]
    fn lc_all_wins_over_lc_messages_over_lang() {
        assert_eq!(
            language_from_env(Some("fr_FR.UTF-8"), Some("en_US"), Some("en_US")),
            Language::French
        );
        assert_eq!(
            language_from_env(Some("en_US"), Some("fr_FR"), Some("fr_FR")),
            Language::English
        );
        assert_eq!(
            language_from_env(None, Some("fr_FR"), Some("en_US")),
            Language::French
        );
        assert_eq!(
            language_from_env(None, Some("en_US"), Some("fr_FR")),
            Language::English
        );
        assert_eq!(
            language_from_env(None, None, Some("fr_FR")),
            Language::French
        );
    }

    #[test]
    fn empty_values_are_skipped() {
        assert_eq!(
            language_from_env(Some(""), Some(""), Some("fr_FR.UTF-8")),
            Language::French
        );
        assert_eq!(
            language_from_env(Some(""), Some("fr"), Some("en_US")),
            Language::French
        );
        assert_eq!(
            language_from_env(Some(""), Some(""), Some("")),
            Language::English
        );
    }

    #[test]
    fn french_and_english_codes() {
        assert_eq!(
            language_from_env(Some("fr_FR.UTF-8"), None, None),
            Language::French
        );
        assert_eq!(language_from_env(Some("fr"), None, None), Language::French);
        assert_eq!(
            language_from_env(Some("en_US"), None, None),
            Language::English
        );
        assert_eq!(language_from_env(Some("C"), None, None), Language::English);
        assert_eq!(language_from_env(None, None, None), Language::English);
    }

    #[test]
    fn install_text_in_both_languages() {
        assert_eq!(
            access(Language::French, true).install_text(),
            "Les droplets s'installent depuis Réglages."
        );
        assert_eq!(
            access(Language::English, true).install_text(),
            "Droplets are installed from Settings."
        );
        assert_eq!(
            access(Language::French, false).install_text(),
            FRENCH_ABSENT
        );
        assert_eq!(
            access(Language::English, false).install_text(),
            ENGLISH_ABSENT
        );
    }

    #[test]
    fn change_text_in_both_languages() {
        assert_eq!(
            access(Language::French, true).change_text(),
            "Les changements se font depuis Réglages."
        );
        assert_eq!(
            access(Language::English, true).change_text(),
            "Changes are made from Settings."
        );
        assert_eq!(access(Language::French, false).change_text(), FRENCH_ABSENT);
        assert_eq!(
            access(Language::English, false).change_text(),
            ENGLISH_ABSENT
        );
    }

    #[test]
    fn sources_note_in_both_languages() {
        assert_eq!(
            access(Language::French, true).sources_note(),
            Some("Les sources se gèrent dans Réglages.")
        );
        assert_eq!(
            access(Language::English, true).sources_note(),
            Some("Sources are managed in Settings.")
        );
        assert_eq!(access(Language::French, false).sources_note(), None);
        assert_eq!(access(Language::English, false).sources_note(), None);
    }

    #[test]
    fn missing_text_in_both_languages() {
        assert_eq!(
            access(Language::French, false).missing_text(),
            FRENCH_ABSENT
        );
        assert_eq!(
            access(Language::English, false).missing_text(),
            ENGLISH_ABSENT
        );
    }

    #[test]
    fn open_button_only_when_settings_is_present() {
        assert_eq!(
            access(Language::French, true).open_button(),
            Some("Ouvrir Réglages")
        );
        assert_eq!(
            access(Language::English, true).open_button(),
            Some("Open Settings")
        );
        assert_eq!(access(Language::French, false).open_button(), None);
        assert_eq!(access(Language::English, false).open_button(), None);
    }

    #[test]
    fn settings_path_is_the_absolute_installed_one() {
        assert_eq!(SETTINGS_PATH, "/usr/bin/hyprnux-settings");
        assert!(Path::new(SETTINGS_PATH).is_absolute());
    }

    #[test]
    fn settings_args_name_the_page_or_none() {
        assert!(settings_args(None).is_empty());
        assert_eq!(
            settings_args(Some(DROPLETS_PAGE)),
            ["--page", "droplets-compatible"]
        );
    }

    /// No string of the window shows a command or speaks of a terminal.
    /// Only the code before each file's test module is read.
    #[test]
    fn no_text_of_the_window_shows_a_command() {
        let sources = [
            ("main.rs", include_str!("main.rs")),
            ("app.rs", include_str!("app.rs")),
            ("types.rs", include_str!("types.rs")),
            ("settings_link.rs", include_str!("settings_link.rs")),
            ("views/dashboard.rs", include_str!("views/dashboard.rs")),
            ("views/droplets.rs", include_str!("views/droplets.rs")),
            ("views/hardware.rs", include_str!("views/hardware.rs")),
            ("views/install.rs", include_str!("views/install.rs")),
            (
                "views/repositories.rs",
                include_str!("views/repositories.rs"),
            ),
            ("views/settings.rs", include_str!("views/settings.rs")),
        ];
        let mut forbidden: Vec<String> = ["sudo ", "use CLI", "CLI:"]
            .into_iter()
            .map(String::from)
            .collect();
        for verb in ["install", "repo", "enable", "disable", "sync"] {
            forbidden.push(format!("hyprnux-droplet {verb}"));
        }
        for (name, source) in sources {
            let code = source.split("#[cfg(test)]").next().unwrap_or_default();
            for pattern in &forbidden {
                assert!(!code.contains(pattern.as_str()), "{name} has {pattern}");
            }
            assert!(
                !code.to_lowercase().contains("terminal"),
                "{name} speaks of a terminal"
            );
        }
    }
}

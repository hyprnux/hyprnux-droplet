//! The configuration of the catalogue: `/etc/hyprnux/droplets/catalog.toml`.
//!
//! It holds what an administrator may choose, and nothing that decides what
//! is trusted: the keys that sign the index come from the anchors, never from
//! here. Changing the source changes where the bytes come from, and only the
//! signature decides whether they count.
//!
//! - `auto` (default `true`): whether the catalogue is searched for after a
//!   system update;
//! - `source` (default [`DEFAULT_SOURCE`]): the base URL of the publication,
//!   `https://host/path/`, with no credentials, query or fragment, at most
//!   512 characters, ending with a slash;
//! - `developer` (default `false`): the administrator chose a developer's
//!   catalogue as the source, and `"local:NAME"` names the one local anchor
//!   that signs it. It is the only way an index signed by a local anchor is
//!   admitted, and only the anchor of that exact name counts: an index
//!   signed by another local anchor is not admitted. The old form `true`
//!   names no anchor, so it admits none; it is still read, and the status
//!   says so, so that nothing an earlier version wrote stops working, and
//!   nothing is admitted by guess;
//! - `proxy` (optional): an `http://` or `https://` proxy, under the same
//!   bounds, without the final slash being needed.
//!
//! A missing file is the defaults. A file that cannot be read or parsed is an
//! error that names the file and what is wrong: the fetch then does nothing
//! and says `off`, because a source the administrator may have changed must
//! never be fetched from by guess, and the other commands say the same line
//! and go on with the defaults.
//!
//! The file is read and written through the engine's own writer (see
//! [`EngineFile::CatalogConfig`]): every folder on the way belongs to root,
//! nobody else may write the file, and it is replaced whole, never edited in
//! place. Only root writes it.

use std::fmt;
use std::str::FromStr;

use hyprnux_settings_attest::documents::LocalAnchorName;
use serde::Deserialize;
use thiserror::Error;

use crate::engine::atomic_write::{EngineFile, Writer};

/// The configuration of the catalogue.
pub const CONFIG_FILE: &str = "/etc/hyprnux/droplets/catalog.toml";
/// Where the catalogue is fetched from when the file says nothing.
pub const DEFAULT_SOURCE: &str = "https://raw.githubusercontent.com/hyprnux/droplets/catalog/v1/";
/// The longest URL of the file, in characters.
pub const MAX_URL_CHARS: usize = 512;
/// The longest `port` a URL may name.
const MAX_PORT_DIGITS: usize = 5;

/// An URL that was refused, and why, in words for a person.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct UrlError(String);

/// The URL up to its path, once the part before the path is checked: the
/// scheme is one of `schemes`, there are no credentials, query or fragment,
/// and the host and the port are well formed. It returns the path, which is
/// empty or starts with a slash.
fn split_url<'a>(text: &'a str, schemes: &[&str]) -> Result<&'a str, &'static str> {
    if text.chars().count() > MAX_URL_CHARS {
        return Err("is longer than 512 characters");
    }
    if !text.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        return Err("has a space, a control character or a character that is not ASCII");
    }
    if text.contains('?') || text.contains('#') {
        return Err("has a query or a fragment");
    }
    let rest = schemes
        .iter()
        .find_map(|scheme| {
            text.strip_prefix(*scheme)
                .and_then(|after| after.strip_prefix("://"))
        })
        .ok_or("does not start with a scheme it accepts")?;
    let (authority, path) = match rest.find('/') {
        Some(at) => rest.split_at(at),
        None => (rest, ""),
    };
    if authority.contains('@') {
        return Err("has credentials");
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if port.is_some_and(|port| !is_port(port)) {
        return Err("has a port that is not a number from 1 to 65535");
    }
    if !is_host(host) {
        return Err("has a host that is not a name or an IPv4 address");
    }
    Ok(path)
}

/// One to five digits, a number from 1 to 65535. A sign is not a digit.
fn is_port(port: &str) -> bool {
    !port.is_empty()
        && port.len() <= MAX_PORT_DIGITS
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|number| number != 0)
}

/// Dot separated labels of letters, digits and inner hyphens: a name or an
/// IPv4 address. An IPv6 literal is not accepted.
fn is_host(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

/// A byte a path segment may hold: no percent escape, no backslash, no
/// quote, so that the URL can be written in the file and in a proxy line
/// without any escaping.
fn is_path_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

/// A source path is a slash, or segments between slashes, none of them empty,
/// `.` or `..`, and it ends with a slash.
fn check_source_path(path: &str) -> Result<(), &'static str> {
    if path == "/" {
        return Ok(());
    }
    let inner = path
        .strip_prefix('/')
        .and_then(|rest| rest.strip_suffix('/'))
        .ok_or("has no path, or a path that does not end with a slash")?;
    let clean = inner.split('/').all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment.bytes().all(is_path_byte)
    });
    if clean {
        Ok(())
    } else {
        Err("has a path with an empty, dot or odd segment")
    }
}

/// The base URL of a publication: `https://host[:port]/path/`. The parts of
/// a publication are added to it (see `curl`), never anything the server
/// said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceUrl(String);

impl SourceUrl {
    /// The source `text` names, when it is of the shape above.
    pub fn parse(text: &str) -> Result<Self, UrlError> {
        let refuse = |why: &str| UrlError(format!("the source {why}"));
        let path = split_url(text, &["https"]).map_err(refuse)?;
        check_source_path(path).map_err(refuse)?;
        Ok(Self(text.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The URL of `relative` under the source. The caller builds `relative`
    /// from validated values only.
    pub fn join(&self, relative: &str) -> String {
        format!("{}{relative}", self.0)
    }
}

impl Default for SourceUrl {
    fn default() -> Self {
        Self(DEFAULT_SOURCE.to_string())
    }
}

impl fmt::Display for SourceUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for SourceUrl {
    type Err = UrlError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

/// An `http://` or `https://` proxy: no credentials, query or fragment, and
/// no path but a final slash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyUrl(String);

impl ProxyUrl {
    /// The proxy `text` names, when it is of the shape above.
    pub fn parse(text: &str) -> Result<Self, UrlError> {
        let refuse = |why: &str| UrlError(format!("the proxy {why}"));
        let path = split_url(text, &["http", "https"]).map_err(refuse)?;
        if !matches!(path, "" | "/") {
            return Err(refuse("has a path"));
        }
        Ok(Self(text.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProxyUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ProxyUrl {
    type Err = UrlError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

/// Why the configuration could not be read or written. Every text names the
/// file and fits on one line, because it is printed as one.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConfigError {
    /// The file is there but cannot be read: a link, another owner, a write
    /// bit for group or others, too long, not UTF-8.
    #[error("{file}: cannot be read: {reason}")]
    Unreadable { file: &'static str, reason: String },
    /// The file is read but is not a configuration of the catalogue.
    #[error("{file}: {reason}")]
    Malformed { file: &'static str, reason: String },
    /// The file could not be written.
    #[error("{file}: cannot be written: {reason}")]
    Write { file: &'static str, reason: String },
}

/// The text on one line: any run of white space, new lines included, is one
/// space.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What the `developer` key says: whether the source is a developer's
/// catalogue, and which local anchor signs it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DeveloperMode {
    /// The source is not a developer's catalogue: `false`, or no key.
    #[default]
    Off,
    /// The old form `developer = true`: it says a developer's catalogue was
    /// chosen but names no signer, so no local signature is admitted until
    /// the administrator chooses the source again with a name.
    Unnamed,
    /// `developer = "local:NAME"`: the only local anchor whose index is
    /// admitted.
    Signer(LocalAnchorName),
}

impl DeveloperMode {
    /// The mode for the local anchor called `name`, a name of the grammar of
    /// the local anchors (the one `catalog source --developer` is given).
    pub fn named(name: &str) -> Result<Self, String> {
        LocalAnchorName::parse(name)
            .map(Self::Signer)
            .map_err(|error| error.to_string())
    }

    /// Whether a developer's catalogue was chosen, with a name or not.
    pub fn is_on(&self) -> bool {
        !matches!(self, Self::Off)
    }

    /// The one local anchor whose index may be admitted, when one is named.
    pub fn signer(&self) -> Option<&LocalAnchorName> {
        match self {
            Self::Signer(name) => Some(name),
            Self::Off | Self::Unnamed => None,
        }
    }

    /// What the file says, as a value of the file: `false`, `true` or
    /// `"local:NAME"`. A name holds no quote, so it needs no escaping.
    pub fn toml_value(&self) -> String {
        match self {
            Self::Off => "false".to_string(),
            Self::Unnamed => "true".to_string(),
            Self::Signer(name) => format!("\"local:{name}\""),
        }
    }

    fn from_raw(raw: Option<RawDeveloper>) -> Result<Self, String> {
        match raw {
            None | Some(RawDeveloper::Flag(false)) => Ok(Self::Off),
            Some(RawDeveloper::Flag(true)) => Ok(Self::Unnamed),
            Some(RawDeveloper::Signer(text)) => {
                let Some(name) = text.strip_prefix("local:") else {
                    return Err("developer must be false, true or \"local:NAME\"".to_string());
                };
                Self::named(name).map_err(|error| format!("developer: {error}"))
            }
        }
    }
}

/// What `catalog.toml` holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogConfig {
    /// Search for the catalogue after a system update.
    pub auto: bool,
    /// Where the publication is fetched from.
    pub source: SourceUrl,
    /// The administrator chose a developer's catalogue as the source, and
    /// which local anchor signs it.
    pub developer: DeveloperMode,
    /// The proxy the transfer goes through, when there is one.
    pub proxy: Option<ProxyUrl>,
}

impl Default for CatalogConfig {
    fn default() -> Self {
        Self {
            auto: true,
            source: SourceUrl::default(),
            developer: DeveloperMode::Off,
            proxy: None,
        }
    }
}

fn default_auto() -> bool {
    true
}

/// The value of `developer` as written: the old boolean or a signer word.
#[derive(Deserialize)]
#[serde(untagged)]
enum RawDeveloper {
    Flag(bool),
    Signer(String),
}

/// The file as written, before its URLs are checked.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    #[serde(default = "default_auto")]
    auto: bool,
    source: Option<String>,
    developer: Option<RawDeveloper>,
    proxy: Option<String>,
}

impl CatalogConfig {
    /// The configuration `text` holds, or why it is not one, on one line.
    pub fn parse(text: &str) -> Result<Self, String> {
        let raw: Raw = toml::from_str(text).map_err(|error| one_line(error.message()))?;
        let source = match raw.source {
            Some(text) => SourceUrl::parse(&text).map_err(|error| error.to_string())?,
            None => SourceUrl::default(),
        };
        let proxy = raw
            .proxy
            .map(|text| ProxyUrl::parse(&text))
            .transpose()
            .map_err(|error| error.to_string())?;
        let developer = DeveloperMode::from_raw(raw.developer)?;
        Ok(Self {
            auto: raw.auto,
            source,
            developer,
            proxy,
        })
    }

    /// The file for this configuration. Every key is written, so that the
    /// file says what is in force. The URLs hold no quote and no backslash
    /// (see [`SourceUrl`] and [`ProxyUrl`]), so they need no escaping.
    pub fn to_toml(&self) -> String {
        let mut text =
            String::from("# The catalogue of droplets. Changed with `hyprnux-droplet catalog`.\n");
        text.push_str(&format!("auto = {}\n", self.auto));
        text.push_str(&format!("source = \"{}\"\n", self.source));
        text.push_str(&format!("developer = {}\n", self.developer.toml_value()));
        if let Some(proxy) = &self.proxy {
            text.push_str(&format!("proxy = \"{proxy}\"\n"));
        }
        text
    }
}

/// The file `catalog.toml`, read and written under one root.
pub struct ConfigStore {
    writer: Writer,
}

impl ConfigStore {
    /// The file of the running system.
    pub fn system() -> Self {
        Self {
            writer: Writer::system(),
        }
    }

    /// Tests only: the file under another root and owner.
    #[cfg(test)]
    pub(crate) fn with_writer(writer: Writer) -> Self {
        Self { writer }
    }

    /// The configuration: the defaults when there is no file, the error that
    /// names the file when it cannot be read or parsed.
    pub fn load(&self) -> Result<CatalogConfig, ConfigError> {
        let unreadable = |reason: String| ConfigError::Unreadable {
            file: CONFIG_FILE,
            reason: one_line(&reason),
        };
        let bytes = match self.writer.read(EngineFile::CatalogConfig) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(CatalogConfig::default()),
            Err(error) => return Err(unreadable(error.to_string())),
        };
        let text = String::from_utf8(bytes).map_err(|_| unreadable("not UTF-8".to_string()))?;
        CatalogConfig::parse(&text).map_err(|reason| ConfigError::Malformed {
            file: CONFIG_FILE,
            reason,
        })
    }

    /// Writes `config` whole, replacing the file. Root only.
    pub fn save(&self, config: &CatalogConfig) -> Result<(), ConfigError> {
        self.writer
            .replace(EngineFile::CatalogConfig, config.to_toml().as_bytes())
            .map(|_| ())
            .map_err(|error| ConfigError::Write {
                file: CONFIG_FILE,
                reason: one_line(&error.to_string()),
            })
    }

    /// Turns the automatic search on or off, and keeps the rest. A file that
    /// cannot be read is not replaced: the error is returned and the
    /// administrator fixes the file.
    pub fn set_auto(&self, auto: bool) -> Result<CatalogConfig, ConfigError> {
        let mut config = self.load()?;
        config.auto = auto;
        self.save(&config)?;
        Ok(config)
    }

    /// Chooses the source, and says whether it is a developer's catalogue
    /// and which local anchor signs it. A source chosen with
    /// [`DeveloperMode::Off`] sets the key to `false`, so that an earlier
    /// choice of a developer's catalogue never outlives the source it was
    /// made for. Nothing here changes what is trusted: the signature of the
    /// index is the only rule, and the name only narrows which local anchor
    /// may be believed.
    pub fn set_source(
        &self,
        source: SourceUrl,
        developer: DeveloperMode,
    ) -> Result<CatalogConfig, ConfigError> {
        let mut config = self.load()?;
        config.source = source;
        config.developer = developer;
        self.save(&config)?;
        Ok(config)
    }
}

/// A bench for the tests of the configuration and of what reads it: a root
/// with the folders of a system, and a store that reads and writes under it.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::engine::atomic_write::OwnerPolicy;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    /// The place of the file under `root`.
    pub fn config_path(root: &Path) -> PathBuf {
        root.join(CONFIG_FILE.trim_start_matches('/'))
    }

    /// A store for `root`, which must belong to the user of the test, with
    /// `etc/hyprnux/droplets` made under it, every folder `0755`.
    pub fn config_store(root: &Path) -> ConfigStore {
        let uid = fs::metadata(root).unwrap().uid();
        let mut dir = root.to_path_buf();
        for part in ["etc", "hyprnux", "droplets"] {
            dir.push(part);
            if !dir.exists() {
                fs::create_dir(&dir).unwrap();
            }
            fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        }
        ConfigStore::with_writer(Writer::with_root(root, OwnerPolicy::with_uid(uid)))
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{config_path, config_store};
    use super::*;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    const SOURCE: &str = "https://example.test/catalog/v1/";

    fn write(root: &std::path::Path, text: &str, mode: u32) {
        let path = config_path(root);
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn test_defaults() {
        let config = CatalogConfig::default();
        assert!(config.auto && !config.developer.is_on());
        assert_eq!(config.developer, DeveloperMode::Off);
        assert_eq!(config.proxy, None);
        assert_eq!(
            config.source.as_str(),
            "https://raw.githubusercontent.com/hyprnux/droplets/catalog/v1/"
        );
        assert_eq!(SourceUrl::parse(DEFAULT_SOURCE), Ok(SourceUrl::default()));
        assert_eq!(CatalogConfig::parse(""), Ok(config.clone()));
        let tmp = crate::test_dirs::scratch("catalog-config-");
        let store = config_store(tmp.path());
        assert_eq!(store.load(), Ok(config));
    }

    #[test]
    fn test_a_file_gives_its_keys_and_the_defaults_for_the_rest() {
        let config = CatalogConfig::parse("auto = false\n").unwrap();
        assert!(!config.auto && !config.developer.is_on());
        assert_eq!(config.source, SourceUrl::default());
        let text = format!(
            "# a comment\nauto = true\nsource = \"{SOURCE}\"\ndeveloper = \"local:dev-1\"\n\
             proxy = \"http://proxy.example.test:3128\"\n"
        );
        let config = CatalogConfig::parse(&text).unwrap();
        assert!(config.auto && config.developer.is_on());
        assert_eq!(config.developer, DeveloperMode::named("dev-1").unwrap());
        assert_eq!(config.source.as_str(), SOURCE);
        assert_eq!(
            config.proxy.as_ref().map(ProxyUrl::as_str),
            Some("http://proxy.example.test:3128")
        );
    }

    // `developer` is the old boolean or the name of one local anchor. The old
    // `true` names nobody, so it is on but admits no signer, and a file that
    // holds it is written back as it was read.
    #[test]
    fn test_developer_is_false_true_or_the_name_of_a_local_anchor() {
        let read = |value: &str| CatalogConfig::parse(&format!("developer = {value}\n"));
        assert_eq!(read("false").unwrap().developer, DeveloperMode::Off);
        assert_eq!(
            CatalogConfig::parse("").unwrap().developer,
            DeveloperMode::Off
        );
        let old = read("true").unwrap().developer;
        assert_eq!(old, DeveloperMode::Unnamed);
        assert!(old.is_on() && old.signer().is_none());
        let named = read("\"local:dev\"").unwrap().developer;
        assert!(named.is_on());
        assert_eq!(named.signer().map(LocalAnchorName::as_str), Some("dev"));
        assert_eq!(DeveloperMode::Off.signer(), None);
        for bad in [
            "\"no\"",
            "\"\"",
            "\"dev\"",
            "\"local:\"",
            "\"local:Dev\"",
            "\"local:-dev\"",
            "\"local:a b\"",
            "\"hyprnux\"",
            "\"local:dev\\n\"",
            "3",
            "[\"local:dev\"]",
        ] {
            let reason = read(bad).unwrap_err();
            assert!(
                !reason.is_empty() && !reason.contains('\n'),
                "{bad}: {reason:?}"
            );
        }
        let long = format!("\"local:{}\"", "a".repeat(33));
        assert!(read(&long).is_err());
        let longest = format!("\"local:{}\"", "a".repeat(32));
        assert!(read(&longest).is_ok());
        // What is written is what is read, for the three forms.
        for mode in [
            DeveloperMode::Off,
            DeveloperMode::Unnamed,
            DeveloperMode::named("dev").unwrap(),
        ] {
            let config = CatalogConfig {
                developer: mode.clone(),
                ..CatalogConfig::default()
            };
            assert_eq!(CatalogConfig::parse(&config.to_toml()), Ok(config));
        }
        assert_eq!(DeveloperMode::Unnamed.toml_value(), "true");
        assert_eq!(
            DeveloperMode::named("dev").unwrap().toml_value(),
            "\"local:dev\""
        );
        assert!(DeveloperMode::named("Dev").is_err());
    }

    #[test]
    fn test_a_source_is_https_host_path_and_ends_with_a_slash() {
        let long_path = format!("https://example.test/{}/", "a".repeat(480));
        assert!(long_path.chars().count() <= MAX_URL_CHARS);
        for good in [
            SOURCE,
            "https://example.test/",
            "https://example.test:8443/a/",
            "https://203.0.113.7/a.b/c_d-e~f/",
            "https://a-b.example.test/v1/",
            long_path.as_str(),
        ] {
            assert_eq!(SourceUrl::parse(good).unwrap().as_str(), good, "{good}");
        }
        let too_long = format!("https://example.test/{}/", "a".repeat(500));
        assert!(too_long.chars().count() > MAX_URL_CHARS);
        let exactly = format!("https://example.test/{}/", "a".repeat(512 - 21 - 1));
        assert_eq!(exactly.chars().count(), 512);
        assert!(SourceUrl::parse(&exactly).is_ok());
        for bad in [
            "",
            "https://",
            "https:///v1/",
            "https://example.test",
            "https://example.test/v1",
            "http://example.test/v1/",
            "ftp://example.test/v1/",
            "HTTPS://example.test/v1/",
            "example.test/v1/",
            "https://user@example.test/v1/",
            "https://user:pass@example.test/v1/",
            "https://example.test/v1/?x=1",
            "https://example.test/v1/#top",
            "https://example.test/v1/ x/",
            "https://example.test/v1//",
            "https://example.test//",
            "https://example.test/./",
            "https://example.test/../",
            "https://example.test/a/../b/",
            "https://example.test/a%2fb/",
            "https://example.test/a\\b/",
            "https://example.test/a\"b/",
            "https://example.test/caf\u{e9}/",
            "https://exam ple.test/",
            "https://example.test:/v1/",
            "https://example.test:0/v1/",
            "https://example.test:65536/v1/",
            "https://example.test:+80/v1/",
            "https://example.test:80:80/v1/",
            "https://[::1]/v1/",
            "https://-example.test/v1/",
            "https://example..test/v1/",
            "https://example.test./v1/",
            "https://exa_mple.test/v1/",
            too_long.as_str(),
        ] {
            assert!(SourceUrl::parse(bad).is_err(), "{bad:?} accepted");
        }
        let error = SourceUrl::parse("https://u@example.test/v1/").unwrap_err();
        assert_eq!(error.to_string(), "the source has credentials");
    }

    #[test]
    fn test_a_proxy_is_http_or_https_and_has_no_path() {
        for good in [
            "http://proxy.example.test:3128",
            "http://proxy.example.test:3128/",
            "https://proxy.example.test",
            "http://192.0.2.1:8080",
        ] {
            assert_eq!(ProxyUrl::parse(good).unwrap().as_str(), good, "{good}");
        }
        for bad in [
            "",
            "proxy.example.test:3128",
            "socks5://proxy.example.test:1080",
            "ftp://proxy.example.test",
            "http://",
            "http://user:pass@proxy.example.test:3128",
            "http://proxy.example.test:3128/a",
            "http://proxy.example.test:3128/?x=1",
            "http://proxy.example.test#x",
            "http://proxy.example.test:99999",
            "http://proxy example.test",
        ] {
            assert!(ProxyUrl::parse(bad).is_err(), "{bad:?} accepted");
        }
        let too_long = format!("http://{}.example.test", "a".repeat(512));
        assert!(ProxyUrl::parse(&too_long).is_err());
    }

    #[test]
    fn test_a_file_with_an_unknown_key_or_a_bad_value_is_refused() {
        for bad in [
            "autoo = true\n",
            "auto = \"yes\"\n",
            "auto = 1\n",
            "developer = \"no\"\n",
            "developer = \"local:Dev\"\n",
            "developer = 1\n",
            "developer = true\ndeveloper = false\n",
            "source = 3\n",
            "source = \"http://example.test/v1/\"\n",
            "source = \"https://example.test/v1\"\n",
            "proxy = \"socks5://p.example.test\"\n",
            "[source]\nurl = \"x\"\n",
            "auto = true\nauto = false\n",
            "this is not toml\n",
        ] {
            let reason = CatalogConfig::parse(bad).unwrap_err();
            assert!(
                !reason.is_empty() && !reason.contains('\n'),
                "{bad:?}: {reason:?}"
            );
        }
    }

    #[test]
    fn test_a_file_that_cannot_be_read_is_an_error_naming_the_file_on_one_line() {
        let tmp = crate::test_dirs::scratch("catalog-config-");
        let root = tmp.path();
        let store = config_store(root);
        // A mode that lets the group write it.
        write(root, "auto = false\n", 0o664);
        let error = store.load().unwrap_err();
        assert!(matches!(error, ConfigError::Unreadable { .. }), "{error:?}");
        assert!(error.to_string().starts_with(CONFIG_FILE), "{error}");
        assert!(!error.to_string().contains('\n'), "{error:?}");
        // A link.
        fs::remove_file(config_path(root)).unwrap();
        fs::write(root.join("elsewhere"), "auto = false\n").unwrap();
        symlink(root.join("elsewhere"), config_path(root)).unwrap();
        assert!(matches!(store.load(), Err(ConfigError::Unreadable { .. })));
        fs::remove_file(config_path(root)).unwrap();
        // Not UTF-8.
        let path = config_path(root);
        fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(store.load(), Err(ConfigError::Unreadable { .. })));
        // Not a configuration: parsed, refused, named.
        write(root, "autoo = true\nsource = \"x\"\n", 0o644);
        let error = store.load().unwrap_err();
        assert!(matches!(error, ConfigError::Malformed { .. }), "{error:?}");
        assert!(error.to_string().starts_with(CONFIG_FILE), "{error}");
        assert!(!error.to_string().contains('\n'), "{error:?}");
        // A source that is not allowed.
        write(root, "source = \"https://u@example.test/v1/\"\n", 0o644);
        let error = store.load().unwrap_err().to_string();
        assert!(error.contains("credentials"), "{error}");
    }

    #[test]
    fn test_save_writes_the_whole_file_and_load_reads_it_back() {
        let tmp = crate::test_dirs::scratch("catalog-config-");
        let root = tmp.path();
        let store = config_store(root);
        let config = CatalogConfig {
            auto: false,
            source: SourceUrl::parse(SOURCE).unwrap(),
            developer: DeveloperMode::named("dev").unwrap(),
            proxy: Some(ProxyUrl::parse("https://proxy.example.test:8443/").unwrap()),
        };
        store.save(&config).unwrap();
        assert_eq!(store.load(), Ok(config.clone()));
        let path = config_path(root);
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o644);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with('#'), "{text}");
        assert!(text.contains("auto = false\n"), "{text}");
        assert!(text.contains(&format!("source = \"{SOURCE}\"\n")), "{text}");
        assert!(text.contains("developer = \"local:dev\"\n"), "{text}");
        assert!(text.contains("proxy = \"https://proxy.example.test:8443/\"\n"));
        // A second save replaces the first, and a configuration without a
        // proxy writes no `proxy` line.
        let other = CatalogConfig::default();
        store.save(&other).unwrap();
        assert_eq!(store.load(), Ok(other));
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("proxy"), "{text}");
    }

    #[test]
    fn test_save_is_refused_over_a_file_that_is_not_the_owners() {
        let tmp = crate::test_dirs::scratch("catalog-config-");
        let root = tmp.path();
        let store = config_store(root);
        write(root, "auto = false\n", 0o666);
        let error = store.save(&CatalogConfig::default()).unwrap_err();
        assert!(matches!(error, ConfigError::Write { .. }), "{error:?}");
        assert!(error.to_string().starts_with(CONFIG_FILE), "{error}");
        assert!(!error.to_string().contains('\n'), "{error:?}");
        assert_eq!(
            fs::read_to_string(config_path(root)).unwrap(),
            "auto = false\n"
        );
    }

    #[test]
    fn test_the_verbs_only_write_the_file_and_keep_the_other_keys() {
        let tmp = crate::test_dirs::scratch("catalog-config-");
        let root = tmp.path();
        let store = config_store(root);
        let config = store.set_auto(false).unwrap();
        assert!(!config.auto);
        assert_eq!(store.load(), Ok(config));
        let source = SourceUrl::parse(SOURCE).unwrap();
        let dev = DeveloperMode::named("dev").unwrap();
        let config = store.set_source(source.clone(), dev.clone()).unwrap();
        assert!(!config.auto && config.developer == dev);
        assert_eq!(config.source, source);
        assert_eq!(store.load(), Ok(config));
        // A source chosen without `--developer` sets it to false again.
        let config = store
            .set_source(SourceUrl::default(), DeveloperMode::Off)
            .unwrap();
        assert!(!config.developer.is_on() && !config.auto);
        let config = store.set_auto(true).unwrap();
        assert!(config.auto && config.source == SourceUrl::default());
        // Only the one file is there, besides the folders and the staging
        // folder the writer makes.
        let names: Vec<String> = fs::read_dir(root.join("etc/hyprnux/droplets"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"catalog.toml".to_string()), "{names:?}");
        assert!(names
            .iter()
            .all(|name| name == "catalog.toml" || name == "staging"));
    }

    #[test]
    fn test_a_verb_never_replaces_a_file_it_cannot_read() {
        let tmp = crate::test_dirs::scratch("catalog-config-");
        let root = tmp.path();
        let store = config_store(root);
        write(root, "source = \"https://u@example.test/v1/\"\n", 0o644);
        assert!(store.set_auto(true).is_err());
        assert!(store
            .set_source(SourceUrl::parse(SOURCE).unwrap(), DeveloperMode::Off)
            .is_err());
        assert_eq!(
            fs::read_to_string(config_path(root)).unwrap(),
            "source = \"https://u@example.test/v1/\"\n"
        );
    }

    // The file is one of the engine's own: a droplet cannot name it as a
    // target, and the engine's list of files holds it with the others.
    #[test]
    fn test_the_file_is_an_engine_file() {
        assert_eq!(EngineFile::CatalogConfig.path(), CONFIG_FILE);
        assert_eq!(EngineFile::CatalogConfig.mode().as_u32(), 0o644);
        assert_eq!(CONFIG_FILE, "/etc/hyprnux/droplets/catalog.toml");
    }
}

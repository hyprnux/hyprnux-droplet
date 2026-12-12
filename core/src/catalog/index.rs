//! The signed index of the catalogue and the manifest of one version.
//!
//! Both are canonical JSON (one line, sorted keys, no final newline). They
//! are read in a fixed order, and each step refuses before the next one
//! runs on bytes it could not trust: the size bound first, then the
//! canonical parse, then the `type`, then the typed fields with
//! `deny_unknown_fields` at every level, then the rules the types cannot say
//! (order, uniqueness, counts, dates, sizes).
//!
//! The index is signed; its bytes are only parsed here after the caller
//! checked that signature (see [`super::verify`]). The manifest is not
//! signed on its own: the index carries its SHA-256, which the caller checks
//! on the bytes before they come here.

use hyprnux_settings_attest::ids::DAY_SECONDS;
use hyprnux_settings_attest::{parse_canonical, CanonicalError, Digest, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::core::discovery::{DROPLET_FILE_NAME, MAX_DROPLET_FILE_BYTES};
use crate::core::droplet::{MAX_FILES, MAX_PATCHES};
use crate::core::edition::Edition;
use crate::core::payload::MAX_PAYLOAD_BYTES;
use crate::core::types::{DropletName, RelPath};

/// The `type` an index carries.
pub const INDEX_TYPE: &str = "org.hyprnux.droplet.catalog/1";
/// The `type` a manifest carries.
pub const MANIFEST_TYPE: &str = "org.hyprnux.droplet.manifest/1";
/// An index larger than this is refused unparsed.
pub const MAX_INDEX_BYTES: usize = 1 << 20;
/// A manifest larger than this is refused unparsed.
pub const MAX_MANIFEST_BYTES: usize = 16 << 10;
/// Most droplets one index lists.
pub const MAX_DROPLETS: usize = 256;
/// Most versions one droplet lists.
pub const MAX_VERSIONS: usize = 4;
/// Most withdrawals one index lists.
pub const MAX_WITHDRAWN: usize = 256;
/// Longest `note` of a withdrawal, in characters.
pub const MAX_NOTE_CHARS: usize = 200;
/// How long an index may live, in days: past it, nobody can rely on it.
pub const MAX_LIFETIME_DAYS: i64 = 45;
/// The same, in seconds.
pub const MAX_LIFETIME_SECONDS: i64 = MAX_LIFETIME_DAYS * DAY_SECONDS;
/// Most files a manifest lists: the `droplet.yaml`, the file of the patch
/// and the payload files of `files:`.
pub const MAX_MANIFEST_FILES: usize = 1 + MAX_PATCHES + MAX_FILES;
/// How many characters of a wrong `type` an error repeats.
const MAX_TYPE_SHOWN: usize = 64;

/// Why bytes are not an index or a manifest. The reason words are the ones
/// the states of the catalogue show.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IndexError {
    /// Over the size bound; nothing was parsed.
    #[error("the {what} is larger than {max} bytes")]
    TooLarge { what: &'static str, max: usize },
    /// JSON that is not the canonical form of what it holds.
    #[error("the document is not in canonical JSON form")]
    NotCanonical,
    /// Not JSON of the canonical profile, a field that is unknown, missing
    /// or of the wrong grammar, or a rule of the format that is broken.
    #[error("malformed: {0}")]
    Malformed(String),
    /// The `type` is not the one expected here.
    #[error("type {found:?} where {expected:?} is expected")]
    Type {
        expected: &'static str,
        found: Option<String>,
    },
}

impl IndexError {
    /// The reason word: `too-large`, `not-canonical`, `malformed` or `type`.
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::TooLarge { .. } => "too-large",
            Self::NotCanonical => "not-canonical",
            Self::Malformed(_) => "malformed",
            Self::Type { .. } => "type",
        }
    }
}

fn rule(why: impl Into<String>) -> IndexError {
    IndexError::Malformed(why.into())
}

/// The marks that set the direction of the text around them, outside the
/// two ranges of [`is_direction_mark`].
const DIRECTION_MARKS: [char; 3] = ['\u{61c}', '\u{200e}', '\u{200f}'];

/// Whether `c` is a mark that sets the direction of the text around it: the
/// Arabic letter mark, the left-to-right and right-to-left marks, the
/// embeddings and overrides (U+202A to U+202E) and the isolates (U+2066 to
/// U+2069). They are not control characters, yet one of them can make a
/// terminal show a line backwards.
fn is_direction_mark(c: char) -> bool {
    DIRECTION_MARKS.contains(&c)
        || ('\u{202a}'..='\u{202e}').contains(&c)
        || ('\u{2066}'..='\u{2069}').contains(&c)
}

/// Whether `c` may not be in a note: a control character, a direction mark,
/// or the line and paragraph separators, which are not control characters but
/// break a line on a terminal all the same.
fn is_unsafe_char(c: char) -> bool {
    c.is_control() || is_direction_mark(c) || matches!(c, '\u{2028}' | '\u{2029}')
}

/// Whether `note` is a text a withdrawal may carry: 1 to [`MAX_NOTE_CHARS`]
/// characters, none of them a control character or a direction mark. A note
/// is shown on a terminal, where an escape sequence or a line break in it
/// would move the cursor or hide what the lines around it say, and a
/// direction mark would turn the text around.
pub(crate) fn note_is_valid(note: &str) -> bool {
    (1..=MAX_NOTE_CHARS).contains(&note.chars().count()) && !note.chars().any(is_unsafe_char)
}

/// Why a version was withdrawn: the closed list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WithdrawalReason {
    Malicious,
    Vulnerable,
    Superseded,
    Broken,
    Other,
}

impl WithdrawalReason {
    /// The word as the index writes it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Malicious => "malicious",
            Self::Vulnerable => "vulnerable",
            Self::Superseded => "superseded",
            Self::Broken => "broken",
            Self::Other => "other",
        }
    }
}

/// One withdrawal: every version of `name`, or the ones under `below`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Withdrawal {
    pub name: DropletName,
    /// Without it, every version of the droplet is withdrawn; with it, the
    /// versions strictly under it.
    pub below: Option<u32>,
    pub reason: WithdrawalReason,
    /// An English text of 1 to 200 characters.
    pub note: Option<String>,
    /// A droplet of the same index that takes its place.
    pub replaced_by: Option<DropletName>,
}

impl Withdrawal {
    /// Whether this withdrawal hits `version` of the droplet `name`.
    pub fn hits(&self, name: &DropletName, version: u32) -> bool {
        self.name == *name && self.below.is_none_or(|below| version < below)
    }

    fn check(&self, index: &Index) -> Result<(), IndexError> {
        if let Some(note) = &self.note {
            if !note_is_valid(note) {
                return Err(rule(format!(
                    "the note of the withdrawal of {} must be 1 to {MAX_NOTE_CHARS} characters, \
                     none of them a control character",
                    self.name
                )));
            }
        }
        if let Some(better) = &self.replaced_by {
            if index.droplet(better).is_none() {
                return Err(rule(format!(
                    "the withdrawal of {} is replaced by {better}, which the index does not list",
                    self.name
                )));
            }
        }
        Ok(())
    }
}

/// One published version of a droplet.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionEntry {
    pub version: u32,
    /// The format of `droplet.yaml` this version needs.
    pub format: u32,
    /// The editions it is offered to, in the order community, pro,
    /// enterprise.
    pub editions: Vec<Edition>,
    /// When it was first published: for display, never a rule.
    pub published: Timestamp,
    /// The SHA-256 of its manifest.
    pub manifest: Digest,
}

/// The position of an edition in the closed list the index sorts by.
pub(crate) const fn edition_rank(edition: Edition) -> usize {
    match edition {
        Edition::Community => 0,
        Edition::Pro => 1,
        Edition::Enterprise => 2,
    }
}

impl VersionEntry {
    fn check(&self, droplet: &DropletName) -> Result<(), IndexError> {
        if self.editions.is_empty()
            || !strictly_ascending(self.editions.iter().map(|e| edition_rank(*e)))
        {
            return Err(rule(format!(
                "the editions of {droplet} {} must be a non-empty sorted list without repeats",
                self.version
            )));
        }
        Ok(())
    }
}

/// One droplet and its versions.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexDroplet {
    pub name: DropletName,
    pub versions: Vec<VersionEntry>,
}

impl IndexDroplet {
    fn check(&self) -> Result<(), IndexError> {
        if self.versions.len() > MAX_VERSIONS {
            return Err(rule(format!(
                "{} lists more than {MAX_VERSIONS} versions",
                self.name
            )));
        }
        if !strictly_ascending(self.versions.iter().map(|v| v.version)) {
            return Err(rule(format!(
                "the versions of {} must be sorted, without repeats",
                self.name
            )));
        }
        self.versions.iter().try_for_each(|v| v.check(&self.name))
    }
}

/// The signed index.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Index {
    #[serde(rename = "type")]
    pub kind: String,
    /// Always the UNIX time of `issued`: a series that follows the clock.
    pub serial: u64,
    pub issued: Timestamp,
    pub expires: Timestamp,
    pub droplets: Vec<IndexDroplet>,
    pub withdrawn: Vec<Withdrawal>,
}

impl Index {
    /// The entry of the droplet `name`, when the index lists it.
    pub fn droplet(&self, name: &DropletName) -> Option<&IndexDroplet> {
        self.droplets
            .binary_search_by(|entry| entry.name.as_str().cmp(name.as_str()))
            .ok()
            .map(|at| &self.droplets[at])
    }

    fn check(&self) -> Result<(), IndexError> {
        if i64::try_from(self.serial).ok() != Some(self.issued.seconds()) {
            return Err(rule("serial must equal the UNIX time of issued"));
        }
        let life = self.expires.seconds() - self.issued.seconds();
        if life <= 0 || life > MAX_LIFETIME_SECONDS {
            return Err(rule(format!(
                "expires must be after issued, and at most {MAX_LIFETIME_DAYS} days after"
            )));
        }
        if self.droplets.len() > MAX_DROPLETS {
            return Err(rule(format!("more than {MAX_DROPLETS} droplets")));
        }
        if !strictly_ascending(self.droplets.iter().map(|d| d.name.as_str())) {
            return Err(rule("droplets must be sorted by name, without repeats"));
        }
        self.droplets.iter().try_for_each(IndexDroplet::check)?;
        if self.withdrawn.len() > MAX_WITHDRAWN {
            return Err(rule(format!("more than {MAX_WITHDRAWN} withdrawals")));
        }
        if !strictly_ascending(self.withdrawn.iter().map(|w| w.name.as_str())) {
            return Err(rule("withdrawn must be sorted by name, without repeats"));
        }
        self.withdrawn.iter().try_for_each(|w| w.check(self))
    }
}

/// One file of a version, as its manifest lists it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestFile {
    pub path: RelPath,
    pub size: u64,
    pub sha256: Digest,
}

/// The manifest of one version: its files, each with a size and a digest.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: DropletName,
    pub version: u32,
    pub files: Vec<ManifestFile>,
}

impl Manifest {
    fn check(&self) -> Result<(), IndexError> {
        if self.files.len() > MAX_MANIFEST_FILES {
            return Err(rule(format!("more than {MAX_MANIFEST_FILES} files")));
        }
        if !strictly_ascending(self.files.iter().map(|f| f.path.as_str())) {
            return Err(rule("files must be sorted by path, without repeats"));
        }
        if !self
            .files
            .iter()
            .any(|f| f.path.as_str() == DROPLET_FILE_NAME)
        {
            return Err(rule(format!("{DROPLET_FILE_NAME} is not listed")));
        }
        for file in &self.files {
            let cap = if file.path.as_str() == DROPLET_FILE_NAME {
                MAX_DROPLET_FILE_BYTES
            } else {
                MAX_PAYLOAD_BYTES
            };
            if file.size > cap {
                return Err(rule(format!("{} is larger than {cap} bytes", file.path)));
            }
        }
        Ok(())
    }
}

/// Whether the keys go up strictly: sorted, and no key twice.
fn strictly_ascending<K: PartialOrd>(keys: impl IntoIterator<Item = K>) -> bool {
    let mut previous: Option<K> = None;
    for key in keys {
        if previous.as_ref().is_some_and(|before| *before >= key) {
            return false;
        }
        previous = Some(key);
    }
    true
}

/// The canonical value of `bytes`, within `max` bytes.
fn read_canonical(bytes: &[u8], max: usize, what: &'static str) -> Result<Value, IndexError> {
    if bytes.len() > max {
        return Err(IndexError::TooLarge { what, max });
    }
    parse_canonical(bytes).map_err(|error| match error {
        CanonicalError::NotCanonical => IndexError::NotCanonical,
        other => IndexError::Malformed(other.to_string()),
    })
}

/// Refuses a value whose `type` is not exactly `expected`.
fn check_type(value: &Value, expected: &'static str) -> Result<(), IndexError> {
    match value.get("type").and_then(Value::as_str) {
        Some(found) if found == expected => Ok(()),
        found => Err(IndexError::Type {
            expected,
            found: found.map(|text| text.chars().take(MAX_TYPE_SHOWN).collect()),
        }),
    }
}

/// Reads an index: the size bound, the canonical parse, the `type`, the
/// typed fields, then every rule of the format.
pub fn parse_index(bytes: &[u8]) -> Result<Index, IndexError> {
    let value = read_canonical(bytes, MAX_INDEX_BYTES, "index")?;
    check_type(&value, INDEX_TYPE)?;
    let index: Index = serde_json::from_value(value).map_err(|e| rule(e.to_string()))?;
    index.check()?;
    Ok(index)
}

/// Reads a manifest, in the same order as [`parse_index`].
pub fn parse_manifest(bytes: &[u8]) -> Result<Manifest, IndexError> {
    let value = read_canonical(bytes, MAX_MANIFEST_BYTES, "manifest")?;
    check_type(&value, MANIFEST_TYPE)?;
    let manifest: Manifest = serde_json::from_value(value).map_err(|e| rule(e.to_string()))?;
    manifest.check()?;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyprnux_settings_attest::to_canonical;
    use serde_json::json;

    const ISSUED: i64 = 1_700_000_000;

    fn at(seconds: i64) -> String {
        Timestamp::from_unix_seconds(seconds).unwrap().to_string()
    }

    fn sha(seed: &str) -> String {
        Digest::of(seed.as_bytes()).to_string()
    }

    fn version(number: u32) -> Value {
        json!({
            "version": number,
            "format": 1,
            "editions": ["community", "pro", "enterprise"],
            "published": at(ISSUED - 86_400),
            "manifest": sha(&format!("manifest-{number}")),
        })
    }

    fn good_index() -> Value {
        json!({
            "type": INDEX_TYPE,
            "serial": ISSUED,
            "issued": at(ISSUED),
            "expires": at(ISSUED + 30 * DAY_SECONDS),
            "droplets": [
                {"name": "camera-ipu6", "versions": [version(1), version(2)]},
                {"name": "wifi-fix", "versions": [version(7)]},
            ],
            "withdrawn": [
                {
                    "name": "camera-ipu6",
                    "below": 2,
                    "reason": "superseded",
                    "note": "Version 1 corrupts the tuning file.",
                    "replacedBy": "wifi-fix",
                },
                {"name": "old-thing", "reason": "malicious"},
            ],
        })
    }

    fn encode(value: &Value) -> Vec<u8> {
        to_canonical(value).unwrap()
    }

    fn parse(value: &Value) -> Result<Index, IndexError> {
        parse_index(&encode(value))
    }

    /// `value` with the node at `pointer` replaced.
    fn with(mut value: Value, pointer: &str, new: Value) -> Value {
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        let node = if parent.is_empty() {
            &mut value
        } else {
            value.pointer_mut(parent).unwrap()
        };
        match node {
            Value::Array(items) => items[key.parse::<usize>().unwrap()] = new,
            Value::Object(map) => {
                map.insert(key.to_string(), new);
            }
            other => panic!("no member {key} in {other}"),
        }
        value
    }

    fn assert_malformed(value: &Value) {
        let result = parse(value);
        assert!(
            matches!(result, Err(IndexError::Malformed(_))),
            "{result:?} for {value}"
        );
    }

    /// The good index with other droplets and no withdrawal, so that no
    /// `replacedBy` points at a droplet that is gone.
    fn without_withdrawals(droplets: Value) -> Value {
        let value = with(good_index(), "/droplets", droplets);
        with(value, "/withdrawn", json!([]))
    }

    fn name(text: &str) -> DropletName {
        DropletName::new(text.to_string()).unwrap()
    }

    #[test]
    fn test_good_index_parses() {
        let index = parse(&good_index()).unwrap();
        assert_eq!(index.kind, INDEX_TYPE);
        assert_eq!(index.serial, ISSUED as u64);
        assert_eq!(index.droplets.len(), 2);
        let camera = index.droplet(&name("camera-ipu6")).unwrap();
        assert_eq!(camera.versions.len(), 2);
        assert_eq!(camera.versions[1].version, 2);
        assert_eq!(camera.versions[0].editions, Edition::ALL.to_vec());
        assert!(index.droplet(&name("absent")).is_none());
        let first = &index.withdrawn[0];
        assert_eq!(first.below, Some(2));
        assert_eq!(first.reason, WithdrawalReason::Superseded);
        assert_eq!(first.replaced_by, Some(name("wifi-fix")));
        assert_eq!(index.withdrawn[1].below, None);
        assert_eq!(index.withdrawn[1].note, None);
    }

    #[test]
    fn test_empty_lists_are_a_good_index() {
        let value = with(good_index(), "/droplets", json!([]));
        let value = with(value, "/withdrawn", json!([]));
        assert!(parse(&value).is_ok());
    }

    #[test]
    fn test_reason_words_are_the_closed_list() {
        let words = [
            IndexError::TooLarge {
                what: "index",
                max: 1,
            },
            IndexError::NotCanonical,
            IndexError::Malformed(String::new()),
            IndexError::Type {
                expected: INDEX_TYPE,
                found: None,
            },
        ]
        .map(|error| error.reason());
        assert_eq!(words, ["too-large", "not-canonical", "malformed", "type"]);
    }

    #[test]
    fn test_index_over_the_size_bound_is_refused_unparsed() {
        let bytes = vec![b'{'; MAX_INDEX_BYTES + 1];
        let error = parse_index(&bytes).unwrap_err();
        assert_eq!(error.reason(), "too-large");
        assert!(matches!(
            parse_manifest(&vec![b'{'; MAX_MANIFEST_BYTES + 1]),
            Err(IndexError::TooLarge {
                max: MAX_MANIFEST_BYTES,
                ..
            })
        ));
    }

    #[test]
    fn test_index_must_be_canonical() {
        let pretty = serde_json::to_vec_pretty(&good_index()).unwrap();
        assert_eq!(parse_index(&pretty), Err(IndexError::NotCanonical));
        let mut newline = encode(&good_index());
        newline.push(b'\n');
        assert_eq!(parse_index(&newline), Err(IndexError::NotCanonical));
        let repeated = br#"{"a":1,"a":2}"#;
        assert_eq!(parse_index(repeated), Err(IndexError::NotCanonical));
    }

    #[test]
    fn test_index_that_is_not_json_is_malformed() {
        for bytes in [
            &b"not json"[..],
            b"",
            b"{\"type\":null}",
            b"{\"serial\":-1}",
        ] {
            let error = parse_index(bytes).unwrap_err();
            assert_eq!(error.reason(), "malformed", "{bytes:?}");
        }
    }

    #[test]
    fn test_index_type_must_be_exact() {
        for wrong in [
            json!("org.hyprnux.droplet.catalog/2"),
            json!("org.hyprnux.droplet.manifest/1"),
            json!("org.hyprnux.settings.catalog/1"),
            json!(1),
        ] {
            let error = parse(&with(good_index(), "/type", wrong)).unwrap_err();
            assert_eq!(error.reason(), "type");
        }
        let mut value = good_index();
        value.as_object_mut().unwrap().remove("type");
        assert_eq!(
            parse(&value),
            Err(IndexError::Type {
                expected: INDEX_TYPE,
                found: None
            })
        );
        let long = "x".repeat(500);
        let Err(IndexError::Type { found, .. }) = parse(&with(good_index(), "/type", json!(long)))
        else {
            panic!("a long type is refused");
        };
        assert_eq!(found.unwrap().len(), MAX_TYPE_SHOWN);
    }

    #[test]
    fn test_index_refuses_an_unknown_field_at_every_level() {
        for pointer in ["", "/droplets/0", "/droplets/0/versions/0", "/withdrawn/0"] {
            let mut value = good_index();
            let node = if pointer.is_empty() {
                &mut value
            } else {
                value.pointer_mut(pointer).unwrap()
            };
            node.as_object_mut()
                .unwrap()
                .insert("extra".to_string(), json!(1));
            assert_malformed(&value);
        }
    }

    #[test]
    fn test_index_refuses_a_missing_field() {
        for key in ["serial", "issued", "expires", "droplets", "withdrawn"] {
            let mut value = good_index();
            value.as_object_mut().unwrap().remove(key);
            assert_malformed(&value);
        }
        let mut value = good_index();
        value["droplets"][0]["versions"][0]
            .as_object_mut()
            .unwrap()
            .remove("manifest");
        assert_malformed(&value);
    }

    #[test]
    fn test_serial_is_the_unix_time_of_issued() {
        assert_malformed(&with(good_index(), "/serial", json!(ISSUED + 1)));
        assert_malformed(&with(good_index(), "/serial", json!(0)));
    }

    #[test]
    fn test_dates_are_utc_to_the_second_with_z() {
        for bad in [
            "2023-11-14T22:13:20+00:00",
            "2023-11-14T22:13:20.000Z",
            "2023-11-14 22:13:20Z",
            "2023-11-14T22:13:20",
            "2023-02-30T22:13:20Z",
            "2023-11-14T22:13:60Z",
        ] {
            assert_malformed(&with(good_index(), "/issued", json!(bad)));
            assert_malformed(&with(good_index(), "/expires", json!(bad)));
        }
    }

    #[test]
    fn test_expires_is_at_most_forty_five_days_after_issued() {
        let limit = ISSUED + MAX_LIFETIME_SECONDS;
        assert!(parse(&with(good_index(), "/expires", json!(at(limit)))).is_ok());
        assert_malformed(&with(good_index(), "/expires", json!(at(limit + 1))));
        assert_malformed(&with(good_index(), "/expires", json!(at(ISSUED))));
        assert_malformed(&with(good_index(), "/expires", json!(at(ISSUED - 1))));
    }

    #[test]
    fn test_droplets_are_sorted_unique_and_at_most_256() {
        let a = json!({"name": "aaa", "versions": []});
        let b = json!({"name": "bbb", "versions": []});
        assert!(parse(&without_withdrawals(json!([a, b]))).is_ok());
        assert_malformed(&without_withdrawals(json!([b, a])));
        assert_malformed(&without_withdrawals(json!([a, a])));
        let many = |count: usize| -> Value {
            (0..count)
                .map(|n| json!({"name": format!("d{n:03}"), "versions": [version(1)]}))
                .collect()
        };
        assert!(parse(&without_withdrawals(many(256))).is_ok());
        assert_malformed(&without_withdrawals(many(257)));
    }

    #[test]
    fn test_droplet_names_follow_the_engine_grammar() {
        for bad in ["Upper", "-lead", "has space", "", "a/b"] {
            let value = with(good_index(), "/droplets/0/name", json!(bad));
            assert_malformed(&value);
        }
    }

    #[test]
    fn test_versions_are_sorted_unique_and_at_most_four() {
        let at_path = "/droplets/0/versions";
        let four = json!([version(1), version(2), version(3), version(4)]);
        assert!(parse(&with(good_index(), at_path, four)).is_ok());
        let five = json!([version(1), version(2), version(3), version(4), version(5)]);
        assert_malformed(&with(good_index(), at_path, five));
        let unsorted = json!([version(2), version(1)]);
        assert_malformed(&with(good_index(), at_path, unsorted));
        let repeated = json!([version(2), version(2)]);
        assert_malformed(&with(good_index(), at_path, repeated));
    }

    #[test]
    fn test_version_numbers_are_unsigned_32_bit() {
        let path = "/droplets/0/versions/1/version";
        assert!(parse(&with(good_index(), path, json!(u32::MAX))).is_ok());
        assert_malformed(&with(good_index(), path, json!(u64::from(u32::MAX) + 1)));
        assert_malformed(&with(good_index(), path, json!("2")));
        let format = "/droplets/0/versions/0/format";
        assert_malformed(&with(good_index(), format, json!(u64::from(u32::MAX) + 1)));
    }

    #[test]
    fn test_editions_are_a_non_empty_sorted_subset() {
        let path = "/droplets/0/versions/0/editions";
        for good in [
            json!(["community"]),
            json!(["pro"]),
            json!(["enterprise"]),
            json!(["community", "enterprise"]),
            json!(["pro", "enterprise"]),
        ] {
            assert!(parse(&with(good_index(), path, good)).is_ok());
        }
        for bad in [
            json!([]),
            json!(["pro", "community"]),
            json!(["pro", "pro"]),
            json!(["free"]),
            json!(["Pro"]),
            json!(["community", "pro", "enterprise", "pro"]),
        ] {
            assert_malformed(&with(good_index(), path, bad));
        }
    }

    #[test]
    fn test_manifest_digest_is_lowercase_hex_sha256() {
        let path = "/droplets/0/versions/0/manifest";
        let good = sha("x");
        assert!(parse(&with(good_index(), path, json!(good))).is_ok());
        for bad in [
            good.to_uppercase(),
            good[..63].to_string(),
            format!("{good}0"),
            format!("{}g", &good[..63]),
            String::new(),
        ] {
            assert_malformed(&with(good_index(), path, json!(bad)));
        }
    }

    #[test]
    fn test_withdrawn_are_sorted_unique_and_at_most_256() {
        let one = |name: &str| json!({"name": name, "reason": "broken"});
        let pair = json!([one("aaa"), one("bbb")]);
        assert!(parse(&with(good_index(), "/withdrawn", pair)).is_ok());
        let unsorted = json!([one("bbb"), one("aaa")]);
        assert_malformed(&with(good_index(), "/withdrawn", unsorted));
        let repeated = json!([one("aaa"), one("aaa")]);
        assert_malformed(&with(good_index(), "/withdrawn", repeated));
        let many =
            |count: usize| -> Value { (0..count).map(|n| one(&format!("d{n:03}"))).collect() };
        assert!(parse(&with(good_index(), "/withdrawn", many(256))).is_ok());
        assert_malformed(&with(good_index(), "/withdrawn", many(257)));
    }

    #[test]
    fn test_withdrawal_reason_is_one_of_the_closed_list() {
        for (word, reason) in [
            ("malicious", WithdrawalReason::Malicious),
            ("vulnerable", WithdrawalReason::Vulnerable),
            ("superseded", WithdrawalReason::Superseded),
            ("broken", WithdrawalReason::Broken),
            ("other", WithdrawalReason::Other),
        ] {
            let index = parse(&with(good_index(), "/withdrawn/1/reason", json!(word))).unwrap();
            assert_eq!(index.withdrawn[1].reason, reason);
            assert_eq!(reason.as_str(), word);
        }
        for bad in ["Malicious", "unsafe", "", "insecure"] {
            assert_malformed(&with(good_index(), "/withdrawn/1/reason", json!(bad)));
        }
    }

    #[test]
    fn test_withdrawal_note_is_one_to_two_hundred_characters() {
        let path = "/withdrawn/1/note";
        let good = |text: String| parse(&with(good_index(), path, json!(text))).is_ok();
        assert!(good("x".to_string()));
        assert!(good("x".repeat(MAX_NOTE_CHARS)));
        assert!(good("é".repeat(MAX_NOTE_CHARS)));
        assert!(!good(String::new()));
        assert!(!good("x".repeat(MAX_NOTE_CHARS + 1)));
        assert!(!good("é".repeat(MAX_NOTE_CHARS + 1)));
    }

    // A note is printed on a terminal: no control character may be in it,
    // whether the escape of a sequence, a line break, a tab or a C1 code.
    #[test]
    fn test_withdrawal_note_holds_no_control_character() {
        let path = "/withdrawn/1/note";
        let good = |text: &str| parse(&with(good_index(), path, json!(text))).is_ok();
        assert!(good("It corrupts the file."));
        let bad = [
            "\u{1b}[2J",
            "two\nlines",
            "tab\there",
            "nul\u{0}",
            "c1\u{85}",
            "del\u{7f}",
        ];
        for text in bad {
            assert!(!good(text), "{text:?}");
        }
    }

    // The direction marks are no control characters, yet each one is
    // refused, the two ends of every range included; the characters next to
    // them and text that is written right to left are not.
    #[test]
    fn test_withdrawal_note_holds_no_direction_mark() {
        let path = "/withdrawn/1/note";
        let good = |text: &str| parse(&with(good_index(), path, json!(text))).is_ok();
        let marks = ('\u{202a}'..='\u{202e}')
            .chain('\u{2066}'..='\u{2069}')
            .chain(['\u{61c}', '\u{200e}', '\u{200f}']);
        for mark in marks {
            assert!(!good(&format!("before{mark}after")), "{mark:?}");
            assert!(!good(&mark.to_string()), "{mark:?}");
            assert!(note_is_valid("fine") && !note_is_valid(&format!("fine{mark}")));
        }
        for next in ['\u{202f}', '\u{2065}', '\u{200d}', '\u{61b}'] {
            assert!(good(&format!("before{next}after")), "{next:?}");
        }
        for separator in ['\u{2028}', '\u{2029}'] {
            assert!(!good(&format!("before{separator}after")), "{separator:?}");
        }
        assert!(good("שלום and مرحبا"));
    }

    #[test]
    fn test_replaced_by_names_a_droplet_of_the_same_index() {
        let path = "/withdrawn/1/replacedBy";
        assert!(parse(&with(good_index(), path, json!("camera-ipu6"))).is_ok());
        assert_malformed(&with(good_index(), path, json!("not-in-the-index")));
        assert_malformed(&with(good_index(), path, json!("Bad Name")));
    }

    #[test]
    fn test_below_is_an_unsigned_32_bit_number() {
        let path = "/withdrawn/1/below";
        assert!(parse(&with(good_index(), path, json!(0))).is_ok());
        assert_malformed(&with(good_index(), path, json!("2")));
        assert_malformed(&with(good_index(), path, json!(u64::from(u32::MAX) + 1)));
    }

    #[test]
    fn test_withdrawal_hits_every_version_or_the_ones_under_below() {
        let index = parse(&good_index()).unwrap();
        let camera = name("camera-ipu6");
        let all = &index.withdrawn[1];
        let under = &index.withdrawn[0];
        assert!(under.hits(&camera, 1));
        assert!(!under.hits(&camera, 2));
        assert!(!under.hits(&camera, 3));
        assert!(!under.hits(&name("wifi-fix"), 1));
        let old = name("old-thing");
        assert!(all.hits(&old, 0));
        assert!(all.hits(&old, u32::MAX));
        assert!(!all.hits(&camera, 1));
    }

    fn manifest_file(path: &str, size: u64) -> Value {
        json!({"path": path, "size": size, "sha256": sha(path)})
    }

    fn good_manifest() -> Value {
        json!({
            "type": MANIFEST_TYPE,
            "name": "camera-ipu6",
            "version": 2,
            "files": [
                manifest_file("droplet.yaml", 1200),
                manifest_file("files/ov02c10.yaml", 800),
            ],
        })
    }

    fn parse_m(value: &Value) -> Result<Manifest, IndexError> {
        parse_manifest(&encode(value))
    }

    fn assert_manifest_malformed(value: &Value) {
        let result = parse_m(value);
        assert!(
            matches!(result, Err(IndexError::Malformed(_))),
            "{result:?} for {value}"
        );
    }

    #[test]
    fn test_good_manifest_parses() {
        let manifest = parse_m(&good_manifest()).unwrap();
        assert_eq!(manifest.name, name("camera-ipu6"));
        assert_eq!(manifest.version, 2);
        assert_eq!(manifest.files.len(), 2);
        assert_eq!(manifest.files[1].path.as_str(), "files/ov02c10.yaml");
        assert_eq!(manifest.files[1].size, 800);
    }

    #[test]
    fn test_manifest_type_and_form_are_checked_in_order() {
        let wrong = with(good_manifest(), "/type", json!(INDEX_TYPE));
        assert_eq!(parse_m(&wrong).unwrap_err().reason(), "type");
        let pretty = serde_json::to_vec_pretty(&good_manifest()).unwrap();
        assert_eq!(parse_manifest(&pretty), Err(IndexError::NotCanonical));
        assert_eq!(parse_manifest(b"[").unwrap_err().reason(), "malformed");
        let mut extra = good_manifest();
        extra["extra"] = json!(true);
        assert_manifest_malformed(&extra);
        let mut inner = good_manifest();
        inner["files"][0]["mode"] = json!("0644");
        assert_manifest_malformed(&inner);
    }

    #[test]
    fn test_manifest_needs_the_droplet_yaml() {
        let files = json!([manifest_file("files/a.yaml", 1)]);
        assert_manifest_malformed(&with(good_manifest(), "/files", files));
        assert_manifest_malformed(&with(good_manifest(), "/files", json!([])));
        let nested = json!([manifest_file("files/droplet.yaml", 1)]);
        assert_manifest_malformed(&with(good_manifest(), "/files", nested));
    }

    #[test]
    fn test_manifest_files_are_sorted_and_unique() {
        let unsorted = json!([
            manifest_file("files/a.yaml", 1),
            manifest_file("droplet.yaml", 1)
        ]);
        assert_manifest_malformed(&with(good_manifest(), "/files", unsorted));
        let repeated = json!([
            manifest_file("droplet.yaml", 1),
            manifest_file("droplet.yaml", 1)
        ]);
        assert_manifest_malformed(&with(good_manifest(), "/files", repeated));
    }

    #[test]
    fn test_manifest_lists_at_most_eighteen_files() {
        let files = |count: usize| -> Value {
            let mut list = vec![manifest_file("droplet.yaml", 1)];
            list.extend((1..count).map(|n| manifest_file(&format!("f{n:02}"), 1)));
            Value::Array(list)
        };
        assert_eq!(MAX_MANIFEST_FILES, 18);
        assert!(parse_m(&with(good_manifest(), "/files", files(18))).is_ok());
        assert_manifest_malformed(&with(good_manifest(), "/files", files(19)));
    }

    #[test]
    fn test_manifest_paths_follow_the_engine_grammar() {
        for bad in [
            "../x",
            "/abs",
            "a//b",
            "files/.hidden",
            "a/b/c/d/e",
            "a/",
            "sp ace",
            "",
        ] {
            let files = json!([
                manifest_file("droplet.yaml", 1),
                json!({"path": bad, "size": 1, "sha256": sha("x")}),
            ]);
            assert_manifest_malformed(&with(good_manifest(), "/files", files));
        }
    }

    #[test]
    fn test_manifest_sizes_stay_within_the_engine_caps() {
        let sized = |yaml: u64, payload: u64| {
            let files = json!([
                manifest_file("droplet.yaml", yaml),
                manifest_file("files/a.yaml", payload)
            ]);
            with(good_manifest(), "/files", files)
        };
        assert!(parse_m(&sized(MAX_DROPLET_FILE_BYTES, MAX_PAYLOAD_BYTES)).is_ok());
        assert!(parse_m(&sized(0, 0)).is_ok());
        assert_manifest_malformed(&sized(MAX_DROPLET_FILE_BYTES + 1, 1));
        assert_manifest_malformed(&sized(1, MAX_PAYLOAD_BYTES + 1));
        // The payload cap is not the yaml cap.
        assert_manifest_malformed(&sized(1, MAX_DROPLET_FILE_BYTES));
    }

    #[test]
    fn test_manifest_digest_and_name_are_checked() {
        let mut bad_digest = good_manifest();
        bad_digest["files"][0]["sha256"] = json!(sha("x").to_uppercase());
        assert_manifest_malformed(&bad_digest);
        assert_manifest_malformed(&with(good_manifest(), "/name", json!("Bad Name")));
        let too_big = json!(u64::from(u32::MAX) + 1);
        assert_manifest_malformed(&with(good_manifest(), "/version", too_big));
    }
}

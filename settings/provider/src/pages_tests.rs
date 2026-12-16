//! The provider against the pages and the catalogs it ships with
//! (`settings/settings.d`): every key it says or the pages cite is in both
//! languages, every key the pages bind is one the provider answers, and
//! the pages ask for exactly what the provider is built for.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::inventory::parse;
use crate::text::{self, Say};
use crate::view;

fn settings_d() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../settings.d")
}

fn load(path: &Path) -> Value {
    let bytes = std::fs::read(path).unwrap_or_else(|why| panic!("{}: {why}", path.display()));
    serde_json::from_slice(&bytes).unwrap_or_else(|why| panic!("{}: {why}", path.display()))
}

fn page(name: &str) -> Value {
    load(&settings_d().join(format!("{name}.json")))
}

/// The catalog as `{"a.b.c": "text"}`, the way keys are cited.
fn catalog(language: &str) -> BTreeMap<String, String> {
    fn walk(prefix: &str, value: &Value, out: &mut BTreeMap<String, String>) {
        match value {
            Value::Object(map) => {
                for (name, inner) in map {
                    let key = if prefix.is_empty() {
                        name.clone()
                    } else {
                        format!("{prefix}.{name}")
                    };
                    walk(&key, inner, out);
                }
            }
            Value::String(text) => {
                out.insert(prefix.to_string(), text.clone());
            }
            other => panic!("{prefix}: a catalog holds only texts, not {other}"),
        }
    }
    let mut out = BTreeMap::new();
    walk(
        "",
        &load(&settings_d().join(format!("locales/{language}.json"))),
        &mut out,
    );
    out
}

/// Every `$key` a page cites, without the `$`.
fn cited(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::String(text) => {
            if let Some(key) = text.strip_prefix('$') {
                out.insert(key.to_string());
            }
        }
        Value::Array(items) => items.iter().for_each(|item| cited(item, out)),
        Value::Object(map) => map.values().for_each(|item| cited(item, out)),
        _ => {}
    }
}

fn page_keys(pages: &[Value]) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for page in pages {
        cited(page, &mut keys);
    }
    // `$schema` is the schema's address, not a text.
    keys.remove("schema");
    keys
}

/// The `{{name}}`s of a text.
fn placeholders(text: &str) -> BTreeSet<String> {
    text.split("{{")
        .skip(1)
        .filter_map(|rest| rest.split_once("}}"))
        .map(|(name, _)| name.to_string())
        .collect()
}

/// Every `Say` the provider can use, with its key.
const SAYS: &[Say] = &[
    text::UNREADABLE,
    text::BUSY,
    text::OTHER_EDITION,
    text::BLOCKED_KERNEL,
    text::BLOCKED_PACKAGE,
    text::BLOCKED_OTHER,
    text::CONFLICT,
    text::UPDATE_NEEDED,
    text::COMPAT_NOT_BUILT,
    text::COMPAT_NOT_COVERED,
    text::COMPAT_TOO_OLD,
    text::COMPAT_OTHER,
    text::UNDO_NONE,
    text::UNDO_NOTHING,
    text::UNDO_AFTER_REMOVE,
];

/// The texts with arguments: key and English.
const SAYS_WITH: &[(&str, &str)] = &[
    (text::COPIED_KEY, text::COPIED_EN),
    (text::REQUIRED_BY_KEY, text::REQUIRED_BY_EN),
    (text::LAST_RUN_KEY, text::LAST_RUN_EN),
];

const FAMILIES: &[&str] = &[
    "camera",
    "infrared",
    "fingerprint",
    "graphics",
    "wifi",
    "audio",
];

/// The folders of the droplets this package ships.
fn shipped_droplets() -> BTreeSet<String> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../droplets");
    std::fs::read_dir(&dir)
        .unwrap_or_else(|why| panic!("{}: {why}", dir.display()))
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.path().join("droplet.yaml").is_file())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn both_catalogs_have_the_same_keys_and_the_same_arguments() {
    let en = catalog("en");
    let fr = catalog("fr");
    let en_keys: BTreeSet<_> = en.keys().collect();
    let fr_keys: BTreeSet<_> = fr.keys().collect();
    assert_eq!(en_keys, fr_keys);
    for (key, english) in &en {
        assert_eq!(placeholders(english), placeholders(&fr[key]), "{key}");
        assert!(
            !english.trim().is_empty() && !fr[key].trim().is_empty(),
            "{key}"
        );
    }
}

#[test]
fn no_catalog_text_names_a_command_or_a_terminal() {
    for language in ["en", "fr"] {
        for (key, value) in catalog(language) {
            let lower = value.to_lowercase();
            for word in [
                "terminal",
                "sudo",
                "pacman",
                "pkexec",
                "systemctl",
                "hyprnux-droplet",
            ] {
                assert!(!lower.contains(word), "{language} {key}: {word}");
            }
        }
    }
}

#[test]
fn every_key_the_pages_cite_is_in_both_catalogs() {
    let pages = [page("droplets-detected"), page("droplets-compatible")];
    let en = catalog("en");
    let fr = catalog("fr");
    for key in page_keys(&pages) {
        assert!(en.contains_key(&key), "en: {key}");
        assert!(fr.contains_key(&key), "fr: {key}");
    }
}

#[test]
fn every_key_the_provider_says_is_in_both_catalogs_with_its_english_fallback() {
    let en = catalog("en");
    let fr = catalog("fr");
    for (key, english) in SAYS.iter().chain(SAYS_WITH) {
        assert_eq!(
            en.get(*key).map(String::as_str),
            Some(*english),
            "en: {key}"
        );
        assert!(fr.contains_key(*key), "fr: {key}");
    }
    // The families the devices are named by.
    for word in FAMILIES {
        let key = format!("droplet.family.{word}");
        assert!(en.contains_key(&key) && fr.contains_key(&key), "{key}");
    }
    assert!(en.contains_key("droplet.error.unreadable"));
}

#[test]
fn the_family_texts_the_provider_gives_are_the_catalogs_english() {
    let en = catalog("en");
    let devices: Vec<Value> = FAMILIES
        .iter()
        .map(|word| json!({"id": format!("d-{word}"), "family": word, "state": "applied"}))
        .collect();
    let inventory = parse(
        json!({"schema": 1, "devices": devices})
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    let mut snapshot = hyprnux_settings_provider::Snapshot::default();
    view::fill(&mut snapshot, view::PAGE_DETECTED, Some(&inventory), None);
    let rows = &snapshot.lists["devices"];
    assert_eq!(rows.len(), FAMILIES.len());
    for (row, word) in rows.iter().zip(FAMILIES) {
        let value = row.subtitle.as_ref().unwrap().to_value().unwrap();
        let key = format!("droplet.family.{word}");
        assert_eq!(value["key"], json!(key));
        assert_eq!(value["fallback"], json!(en[&key]));
    }
}

#[test]
fn every_shipped_droplet_has_its_sentence_and_no_other_does() {
    let en = catalog("en");
    let fr = catalog("fr");
    let shipped = shipped_droplets();
    assert!(!shipped.is_empty());
    for name in &shipped {
        let key = format!("{}{name}", text::ABOUT_PREFIX);
        assert!(en.contains_key(&key), "en: {key}");
        assert!(fr.contains_key(&key), "fr: {key}");
    }
    for key in en.keys().filter(|key| key.starts_with(text::ABOUT_PREFIX)) {
        let name = &key[text::ABOUT_PREFIX.len()..];
        assert!(shipped.contains(name), "{key} describes no shipped droplet");
    }
}

#[test]
fn no_key_of_the_catalogs_is_left_unused() {
    let mut used = page_keys(&[page("droplets-detected"), page("droplets-compatible")]);
    for (key, _) in SAYS.iter().chain(SAYS_WITH) {
        used.insert((*key).to_string());
    }
    for word in FAMILIES {
        used.insert(format!("droplet.family.{word}"));
    }
    for name in shipped_droplets() {
        used.insert(format!("{}{name}", text::ABOUT_PREFIX));
    }
    for language in ["en", "fr"] {
        for key in catalog(language).keys() {
            assert!(used.contains(key), "{language}: {key} is cited nowhere");
        }
    }
}

#[test]
fn each_page_has_its_id_order_and_the_one_provider() {
    for (file, id, order, requires) in [
        (
            "droplets-detected",
            "droplets-detected",
            140,
            json!(["live-source@1", "providers@1"]),
        ),
        (
            "droplets-compatible",
            "droplets-compatible",
            141,
            json!(["actions@1", "live-source@1", "providers@1"]),
        ),
    ] {
        let manifest = page(file);
        assert_eq!(manifest["app"], json!("org.hyprnux.droplet"), "{file}");
        assert_eq!(manifest["id"], json!(id));
        assert_eq!(manifest["order"], json!(order));
        assert_eq!(manifest["category"], json!("Hardware"));
        assert_eq!(manifest["schemaVersion"], json!(1));
        assert_eq!(manifest["requires"], requires, "{file}");
        let providers = manifest["providers"].as_object().unwrap();
        assert_eq!(providers.len(), 1, "{file}");
        let provider = &providers["droplets"];
        assert_eq!(
            provider["exec"],
            json!("/usr/lib/hyprnux-droplet/settings-provider")
        );
        assert_eq!(provider["protocol"], json!(1));
        // The package fills the digest when it installs the binary.
        assert_eq!(provider["sha256"], json!("0".repeat(64)), "{file}");
        // The one folder the provider may read, and nothing it may write.
        assert_eq!(
            provider["live"]["access"],
            json!({"read": [crate::read::DIR]})
        );
    }
}

#[test]
fn the_detected_page_grants_only_the_copy_and_the_other_page_none() {
    let detected = page("droplets-detected");
    assert_eq!(
        detected["providers"]["droplets"]["live"]["actions"],
        json!({"copy-report": "readOnly"})
    );
    let footer = &detected["sections"][1]["controls"][0]["footer"];
    assert_eq!(footer[0]["action"], json!(crate::ACTION_COPY_REPORT));
    let compatible = page("droplets-compatible");
    assert!(compatible["providers"]["droplets"]["live"]
        .get("actions")
        .is_none());
}

#[test]
fn the_actions_are_pkexec_of_the_helper_with_the_name_checked() {
    let compatible = page("droplets-compatible");
    let actions = compatible["actions"].as_object().unwrap();
    let names: BTreeSet<&str> = actions.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        BTreeSet::from(["install", "remove", "retry", "undo"])
    );
    for (id, action) in actions {
        let run = &action["run"];
        assert_eq!(run["kind"], json!("program"), "{id}");
        assert_eq!(run["exec"], json!("/usr/bin/pkexec"), "{id}");
        let argv: Vec<&str> = run["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|word| word.as_str().unwrap())
            .collect();
        assert_eq!(
            argv[..3],
            [
                "--disable-internal-agent",
                "/usr/lib/hyprnux-droplet/settings-helper",
                "droplets-v1"
            ],
            "{id}"
        );
        assert!(action.get("confirm").is_some(), "{id}: no confirmation");
        match id.as_str() {
            "undo" => {
                assert_eq!(argv[3..], ["undo"]);
                assert!(action.get("inputs").is_none());
            }
            verb => {
                let helper_verb = if verb == "retry" { "install" } else { verb };
                assert_eq!(argv[3..], [helper_verb, "{name}"], "{id}");
                let input = &action["inputs"]["name"];
                assert_eq!(input["from"], json!({"item": "name"}), "{id}");
                assert_eq!(input["pattern"], json!("[a-z0-9][a-z0-9_-]{0,63}"));
                assert_eq!(input["maxLength"], json!(64));
            }
        }
        // 0 to 125 only: 126 and 127 are Settings' own.
        for code in action["results"].as_object().unwrap().keys() {
            assert!(code.parse::<u8>().unwrap() <= 125);
        }
    }
    // Each row action the lists name is a declared action.
    let mut named = BTreeSet::new();
    fn actions_named(value: &Value, out: &mut BTreeSet<String>) {
        match value {
            Value::Object(map) => {
                if let Some(Value::Array(items)) = map.get("itemActions") {
                    for item in items {
                        out.insert(item["id"].as_str().unwrap().to_string());
                    }
                }
                map.values().for_each(|inner| actions_named(inner, out));
            }
            Value::Array(items) => items.iter().for_each(|inner| actions_named(inner, out)),
            _ => {}
        }
    }
    actions_named(&compatible, &mut named);
    let rows_name: BTreeSet<String> = ["@install", "@remove", "@retry", "@undo"]
        .map(String::from)
        .into();
    assert_eq!(named, rows_name);
    for action in &named {
        assert!(actions.contains_key(&action[1..]), "{action}");
        assert!([
            view::ACTION_INSTALL,
            view::ACTION_RETRY,
            view::ACTION_REMOVE,
            view::ACTION_UNDO
        ]
        .contains(&action.as_str()));
    }
}

/// Every key a control reads from `provider:droplets`.
fn bound_keys(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            if map.get("source") == Some(&json!("provider:droplets")) {
                for field in ["key", "doneKey", "totalKey", "toneKey", "messageKey"] {
                    if let Some(Value::String(key)) = map.get(field) {
                        out.insert(key.clone());
                    }
                }
            }
            map.values().for_each(|inner| bound_keys(inner, out));
        }
        Value::Array(items) => items.iter().for_each(|inner| bound_keys(inner, out)),
        _ => {}
    }
}

#[test]
fn every_key_the_pages_bind_is_one_the_snapshot_gives() {
    let inventory = parse(
        json!({
            "schema": 1, "machine": {"model": "21KC"},
            "devices": [{"id": "a", "name": "A", "state": "applied"}],
            "droplets": [{"name": "a", "state": "available"}],
            "last_run": null
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let mut given = BTreeSet::new();
    for page_id in [view::PAGE_DETECTED, view::PAGE_COMPATIBLE] {
        let mut snapshot = hyprnux_settings_provider::Snapshot::default();
        view::fill(&mut snapshot, page_id, Some(&inventory), None);
        given.extend(snapshot.values.keys().cloned());
        given.extend(snapshot.lists.keys().cloned());
    }
    for file in ["droplets-detected", "droplets-compatible"] {
        let mut bound = BTreeSet::new();
        bound_keys(&page(file), &mut bound);
        assert!(!bound.is_empty(), "{file}");
        for key in bound {
            assert!(given.contains(&key), "{file} binds {key}, never given");
        }
    }
}

#[test]
fn the_sentence_codes_of_the_progress_are_the_codes_the_provider_gives() {
    let compatible = page("droplets-compatible");
    let controls = compatible["sections"][0]["controls"].as_array().unwrap();
    let codes = |control: &Value| -> BTreeSet<String> {
        control["messages"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    };
    let progress: Vec<&Value> = controls
        .iter()
        .filter(|control| control["type"] == json!("progress"))
        .collect();
    assert_eq!(progress.len(), 2);
    let steps: BTreeSet<String> = ["queued", "planning", "applying", "removing", "finishing"]
        .map(String::from)
        .into();
    assert_eq!(codes(progress[0]), steps);
    let results: BTreeSet<String> = ["partial", "interrupted", "refused", "failed", "busy"]
        .map(String::from)
        .into();
    assert_eq!(codes(progress[1]), results);
    // Each step code is the one the provider gives for that step.
    for code in &steps {
        let op = crate::operation::parse(
            json!({"schema": 1, "verb": "install", "step": code, "result": null})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
        let mut snapshot = hyprnux_settings_provider::Snapshot::default();
        view::fill(&mut snapshot, view::PAGE_COMPATIBLE, None, Some(&op));
        assert_eq!(snapshot.values["operation.step"], json!(code));
    }
}

#[test]
fn the_groups_and_tags_of_the_lists_are_the_ones_the_rows_carry() {
    let compatible = page("droplets-compatible");
    let list = &compatible["sections"][0]["controls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|control| control["key"] == json!("droplets"))
        .unwrap()
        .clone();
    let groups: Vec<&str> = list["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| group["id"].as_str().unwrap())
        .collect();
    assert_eq!(groups, ["repair", "applied", "available", "unavailable"]);
    let tags: BTreeSet<&str> = list["itemTag"]["tags"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(tags, BTreeSet::from(["broken", "partial"]));
    let detected = page("droplets-detected");
    let tags: BTreeSet<&str> = detected["sections"][1]["controls"][0]["itemTag"]["tags"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        tags,
        BTreeSet::from(["applied", "available", "kernel_driver", "unsupported"])
    );
}

#[test]
fn every_droplet_sentence_is_at_most_sixty_characters() {
    for language in ["en", "fr"] {
        let sentences: Vec<(String, String)> = catalog(language)
            .into_iter()
            .filter(|(key, _)| key.starts_with(text::ABOUT_PREFIX))
            .collect();
        assert!(!sentences.is_empty(), "{language}");
        for (key, sentence) in sentences {
            // Characters, not bytes.
            let length = sentence.chars().count();
            assert!(length <= 60, "{language} {key}: {length} characters");
        }
    }
}

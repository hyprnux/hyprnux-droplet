//! The provider as Settings drives it: whole batches over a scratch
//! folder that stands for `/run/org.hyprnux.droplet`, with the data written
//! in the tests. Nothing real is read.

use std::path::Path;

use hyprnux_settings_provider::serve_live;
use serde_json::{json, Value};

use super::*;

const HELLO: &str = r#"{"hyprnuxProvider":1,"id":0,"op":"hello","params":{"capabilities":["live@1"],"engine":"hyprnux-settings/0.9.0","protocols":[1]}}"#;

fn snapshot_line(page: &str) -> String {
    json!({"hyprnuxProvider": 1, "id": 1, "op": "snapshot",
           "params": {"language": "en", "page": page}})
    .to_string()
}

fn invoke_line(action: &str) -> String {
    json!({"hyprnuxProvider": 1, "id": 2, "op": "invoke",
           "params": {"action": action, "args": {}, "language": "en"}})
    .to_string()
}

/// One batch against the folder `dir`: the answer to each line.
fn batch(dir: &Path, lines: &[&str]) -> Vec<Value> {
    let mut input = lines.join("\n");
    input.push('\n');
    let mut out = Vec::new();
    let mut provider = Provider {
        dir: dir.to_path_buf(),
    };
    serve_live(
        input.as_bytes(),
        &mut out,
        "hyprnux-droplet",
        "1.0.0",
        &mut provider,
    )
    .expect("served");
    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn write(dir: &Path, name: &str, value: &Value) {
    std::fs::write(dir.join(name), format!("{value}\n")).unwrap();
}

/// The snapshot of `page` over `dir`.
fn snapshot(dir: &Path, page: &str) -> Value {
    let line = snapshot_line(page);
    let answers = batch(dir, &[HELLO, &line]);
    assert_eq!(answers.len(), 2);
    answers[1]["result"].clone()
}

/// The ids of the rows of `list`, in order.
fn ids(result: &Value, list: &str) -> Vec<String> {
    result["lists"][list]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_string())
        .collect()
}

fn fingerprint_inventory(state: &str, device: &str) -> Value {
    json!({
        "schema": 1, "edition": "community", "resolution_error": false,
        "machine": {"vendor": "Example Vendor", "model": "21XX0000", "version": null, "family": null},
        "devices": [{
            "id": "usb:3-4", "family": "fingerprint", "name": "Example Reader",
            "bus": "usb", "hw_id": "27c6:5110", "driver": "libfprint",
            "state": device, "droplet": "fingerprint-reader", "droplet_state": state
        }],
        "droplets": [{
            "name": "fingerprint-reader", "state": state, "family": "fingerprint",
            "source": "system", "shipped": true, "withdrawn": null,
            "catalog_unavailable": false,
            "description": "Fingerprint reader: fprintd", "blocked": [],
            "editions": ["community", "pro", "enterprise"],
            "targets": [], "device_ids": ["usb:3-4"], "requires": [], "required_by": [],
            "changes": {"packages": ["fprintd"], "files": [], "patches": []}
        }],
        "last_run": null
    })
}

#[test]
fn hello_names_live_one_and_no_format() {
    let dir = tempfile::tempdir().unwrap();
    let answers = batch(dir.path(), &[HELLO]);
    let result = &answers[0]["result"];
    assert_eq!(result["protocol"], json!(1));
    assert_eq!(result["capabilities"], json!(["live@1"]));
    assert_eq!(result["ops"], json!(["snapshot", "invoke"]));
    assert_eq!(result["formats"], json!([]));
}

#[test]
fn a_snapshot_follows_its_folder_and_shows_the_hardware() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "inventory.json",
        &fingerprint_inventory("available", "available"),
    );
    let detected = snapshot(dir.path(), "droplets-detected");
    assert_eq!(detected["watch"], json!([dir.path().to_string_lossy()]));
    assert_eq!(detected["values"]["available"], json!(true));
    assert_eq!(detected["values"]["machine.known"], json!(true));
    assert_eq!(detected["values"]["machine.model"], json!("21XX0000"));
    assert_eq!(ids(&detected, "devices"), ["usb:3-4"]);
    let row = &detected["lists"]["devices"]["rows"][0];
    assert_eq!(row["title"], json!("Example Reader"));
    assert_eq!(row["fields"]["state"], json!("available"));
    assert_eq!(row["subtitle"]["key"], json!("droplet.family.fingerprint"));
    let compatible = snapshot(dir.path(), "droplets-compatible");
    assert_eq!(ids(&compatible, "droplets"), ["fingerprint-reader"]);
    assert_eq!(compatible["lists"]["lastRun"]["rows"], json!([]));
}

#[test]
fn the_fingerprint_reader_is_available_then_applied() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "inventory.json",
        &fingerprint_inventory("available", "available"),
    );
    let before = snapshot(dir.path(), "droplets-compatible");
    let row = &before["lists"]["droplets"]["rows"][0];
    assert_eq!(row["group"], json!("available"));
    assert_eq!(row["actions"], json!({"@install": true}));
    let device = snapshot(dir.path(), "droplets-detected");
    assert_eq!(
        device["lists"]["devices"]["rows"][0]["fields"]["state"],
        json!("available")
    );

    // Root wrote the inventory again once the install was done.
    write(
        dir.path(),
        "inventory.json",
        &fingerprint_inventory("applied", "applied"),
    );
    let after = snapshot(dir.path(), "droplets-compatible");
    let row = &after["lists"]["droplets"]["rows"][0];
    assert_eq!(row["group"], json!("applied"));
    assert_eq!(row["actions"], json!({"@remove": true}));
    let device = snapshot(dir.path(), "droplets-detected");
    assert_eq!(
        device["lists"]["devices"]["rows"][0]["fields"]["state"],
        json!("applied")
    );
}

#[test]
fn a_missing_inventory_is_unreadable_and_never_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    for page in ["droplets-detected", "droplets-compatible", "unknown-page"] {
        let result = snapshot(dir.path(), page);
        assert_eq!(result["values"]["available"], json!(false), "{page}");
        assert_eq!(result["lists"], json!({}), "{page}");
        // The folder is still followed: root may write the file any moment.
        assert_eq!(result["watch"], json!([dir.path().to_string_lossy()]));
    }
    // Nor is a missing folder a crash.
    let gone = dir.path().join("gone");
    let result = snapshot(&gone, "droplets-detected");
    assert_eq!(result["values"]["available"], json!(false));
}

#[test]
fn an_inventory_that_is_too_large_a_link_or_not_schema_one_is_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let ok = fingerprint_inventory("available", "available");

    // Over the 1 MiB of the contract.
    let mut padded = ok.clone();
    padded["pad"] = json!("x".repeat(1024 * 1024));
    write(dir.path(), "inventory.json", &padded);
    let result = snapshot(dir.path(), "droplets-detected");
    assert_eq!(result["values"]["available"], json!(false));

    // A link, even to a good file.
    std::fs::remove_file(dir.path().join("inventory.json")).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    write(elsewhere.path(), "real.json", &ok);
    std::os::unix::fs::symlink(
        elsewhere.path().join("real.json"),
        dir.path().join("inventory.json"),
    )
    .unwrap();
    let result = snapshot(dir.path(), "droplets-detected");
    assert_eq!(result["values"]["available"], json!(false));
    std::fs::remove_file(dir.path().join("inventory.json")).unwrap();

    // Schema 2, whatever else it holds.
    let mut two = ok.clone();
    two["schema"] = json!(2);
    write(dir.path(), "inventory.json", &two);
    let result = snapshot(dir.path(), "droplets-compatible");
    assert_eq!(result["values"]["available"], json!(false));
    assert_eq!(result["lists"], json!({}));

    // Not JSON at all.
    std::fs::write(dir.path().join("inventory.json"), b"\xff\xfe not json").unwrap();
    let result = snapshot(dir.path(), "droplets-compatible");
    assert_eq!(result["values"]["available"], json!(false));

    // And the good one reads again.
    write(dir.path(), "inventory.json", &ok);
    let result = snapshot(dir.path(), "droplets-compatible");
    assert_eq!(result["values"]["available"], json!(true));
}

#[test]
fn an_operation_in_progress_shows_its_ring_and_a_finished_one_its_result() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "inventory.json",
        &fingerprint_inventory("available", "available"),
    );
    write(
        dir.path(),
        "operation.json",
        &json!({
            "schema": 1, "id": "3f0c9a5e7b1d4c2e8a6f0b9d1c3e5a77", "verb": "install",
            "name": "fingerprint-reader", "state": "running", "step": "applying",
            "progress": {"done": 0, "total": 1}, "droplets": ["fingerprint-reader"],
            "pid": 4242, "started_at": "2026-12-07T09:30:00Z", "finished_at": null,
            "result": null
        }),
    );
    let result = snapshot(dir.path(), "droplets-compatible");
    let values = &result["values"];
    assert_eq!(values["operation.running"], json!(true));
    assert_eq!(values["operation.step"], json!("applying"));
    assert_eq!(values["operation.total"], json!(1));
    let row = &result["lists"]["droplets"]["rows"][0];
    assert_eq!(row["state"], json!("busy"));
    assert!(row.get("actions").is_none());

    // The engine closes it as partial: `state` says failed, `result` rules.
    write(
        dir.path(),
        "operation.json",
        &json!({
            "schema": 1, "id": "3f0c9a5e7b1d4c2e8a6f0b9d1c3e5a77", "verb": "install",
            "name": "fingerprint-reader", "state": "failed", "step": null,
            "progress": {"done": 1, "total": 1}, "droplets": ["fingerprint-reader"],
            "pid": 4242, "started_at": "2026-12-07T09:30:00Z",
            "finished_at": "2026-12-07T09:31:00Z", "result": "partial"
        }),
    );
    let result = snapshot(dir.path(), "droplets-compatible");
    let values = &result["values"];
    assert_eq!(values["operation.running"], json!(false));
    assert_eq!(values["operation.finished"], json!(true));
    assert_eq!(values["operation.result"], json!("partial"));
    assert_eq!(values["operation.tone"], json!("retry"));
    let row = &result["lists"]["droplets"]["rows"][0];
    assert!(row.get("state").is_none());
    assert_eq!(row["actions"], json!({"@install": true}));

    // The operation of a process that died and that the engine closed.
    write(
        dir.path(),
        "operation.json",
        &json!({
            "schema": 1, "verb": "install", "state": "failed", "step": null,
            "droplets": ["fingerprint-reader"], "pid": 4242,
            "finished_at": "2026-12-07T09:31:00Z", "result": "interrupted"
        }),
    );
    let result = snapshot(dir.path(), "droplets-compatible");
    assert_eq!(result["values"]["operation.result"], json!("interrupted"));
    assert_eq!(result["values"]["operation.tone"], json!("error"));
}

#[test]
fn an_operation_file_that_cannot_be_read_shows_no_operation() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "inventory.json",
        &fingerprint_inventory("available", "available"),
    );
    for bad in [
        json!({"schema": 2, "verb": "install", "result": null}),
        json!({"schema": 1}),
        json!([1, 2]),
    ] {
        write(dir.path(), "operation.json", &bad);
        let result = snapshot(dir.path(), "droplets-compatible");
        assert_eq!(result["values"]["operation.running"], json!(false), "{bad}");
        assert_eq!(result["values"]["available"], json!(true), "{bad}");
    }
    std::fs::write(dir.path().join("operation.json"), vec![b' '; 70 * 1024]).unwrap();
    let result = snapshot(dir.path(), "droplets-compatible");
    assert_eq!(result["values"]["operation.running"], json!(false));
}

#[test]
fn the_report_is_copied_with_a_notice_that_shows_it() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "inventory.json",
        &fingerprint_inventory("available", "available"),
    );
    let line = invoke_line("copy-report");
    let answers = batch(dir.path(), &[HELLO, &line]);
    let result = &answers[1]["result"];
    assert_eq!(result["ok"], json!(true));
    let copied = result["effects"][0]["copy"]["text"].as_str().unwrap();
    assert_eq!(
        copied,
        "Hardware: Example Vendor 21XX0000 community, 27c6:5110 fingerprint available"
    );
    assert!(copied.chars().count() <= 256 && !copied.contains('\n'));
    assert_eq!(result["notice"]["key"], json!("droplet.copied"));
    assert_eq!(result["notice"]["args"]["report"], json!(copied));
    assert_eq!(
        result["notice"]["fallback"],
        json!(format!("Report copied: {copied}"))
    );
}

#[test]
fn the_report_cannot_be_made_without_the_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let line = invoke_line("copy-report");
    let answers = batch(dir.path(), &[HELLO, &line]);
    let error = &answers[1]["error"];
    // Never `unavailable`: Settings reads that as "no sandbox" and keeps it
    // for the whole session.
    assert_eq!(error["code"], json!("internal"));
    assert_eq!(error["key"], json!("droplet.error.unreadable"));
    assert!(answers[1].get("result").is_none());
}

#[test]
fn any_other_action_is_unknown() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "inventory.json",
        &fingerprint_inventory("available", "available"),
    );
    for action in ["install", "@install", "remove", "undo", "copy-id", ""] {
        let line = invoke_line(action);
        let answers = batch(dir.path(), &[HELLO, &line]);
        assert_eq!(
            answers[1]["error"]["code"],
            json!("action.unknown"),
            "{action}"
        );
    }
}

#[test]
fn the_provider_runs_nothing_it_only_reads_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "inventory.json",
        &fingerprint_inventory("available", "available"),
    );
    let before: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    let line = invoke_line("copy-report");
    batch(
        dir.path(),
        &[HELLO, &snapshot_line("droplets-detected"), &line],
    );
    let after: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(before, after);
}

#[test]
fn the_real_folder_is_the_one_the_pages_grant() {
    // The pages' `live.access.read`: a `/run` folder named after their app.
    assert_eq!(read::DIR, "/run/org.hyprnux.droplet");
    assert_eq!(ACTION_COPY_REPORT, "copy-report");
}
